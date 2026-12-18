//! Load a matched pair of HarfBuzz DLLs beside the application. The GPU
//! library supplies both the compact glyphs and the HLSL that decodes them.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::OnceLock;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{HSTRING, Owned, PCSTR};

use super::{Glyph, SCALE};

type Handle = *mut c_void;
type ShaderSource = unsafe extern "C" fn(c_int, c_int) -> *const c_char;

#[repr(C)]
struct Variation {
    tag: u32,
    value: f32,
}

// Draw and paint have identical signatures under different symbol prefixes.
// Keep the ABI declaration next to the symbol name for each function.
macro_rules! functions {
    ($table:ident { $($name:ident: $signature:ty,)+ }) => {
        struct $table {
            $($name: $signature,)+
        }

        impl $table {
            unsafe fn load(module: HMODULE, prefix: &str) -> Option<Self> {
                Some(Self {
                    $($name: {
                        let symbol = CString::new(format!("{prefix}{}", stringify!($name))).ok()?;
                        // SAFETY: The caller supplies a live DLL with the HarfBuzz
                        // C ABI below and keeps it loaded for the table's lifetime.
                        unsafe {
                            let address = GetProcAddress(module, PCSTR(symbol.as_ptr().cast()))?;
                            std::mem::transmute::<unsafe extern "system" fn() -> isize, $signature>(address)
                        }
                    },)+
                })
            }
        }
    };
}

functions!(Core {
    version_atleast: unsafe extern "C" fn(u32, u32, u32) -> c_int,
    blob_create_or_fail: unsafe extern "C" fn(
        *const u8,
        u32,
        c_int,
        Handle,
        Option<unsafe extern "C" fn(Handle)>,
    ) -> Handle,
    blob_get_data: unsafe extern "C" fn(Handle, *mut u32) -> *const u8,
    blob_destroy: unsafe extern "C" fn(Handle),
    face_create: unsafe extern "C" fn(Handle, u32) -> Handle,
    face_destroy: unsafe extern "C" fn(Handle),
    font_create: unsafe extern "C" fn(Handle) -> Handle,
    font_set_scale: unsafe extern "C" fn(Handle, i32, i32),
    font_set_variations: unsafe extern "C" fn(Handle, *const Variation, u32),
    font_destroy: unsafe extern "C" fn(Handle),
});

functions!(Gpu {
    shader_source: ShaderSource,
});

functions!(Codec {
    create_or_fail: unsafe extern "C" fn() -> Handle,
    destroy: unsafe extern "C" fn(Handle),
    clear: unsafe extern "C" fn(Handle),
    glyph_or_fail: unsafe extern "C" fn(Handle, Handle, u32) -> c_int,
    encode: unsafe extern "C" fn(Handle, *mut [i32; 4]) -> Handle,
    recycle_blob: unsafe extern "C" fn(Handle, Handle),
    shader_source: ShaderSource,
});

struct Api {
    core: Core,
    gpu: Gpu,
    draw: Codec,
    paint: Codec,
}

fn library(path: &Path) -> Option<Owned<HMODULE>> {
    // SAFETY: Only load absolute paths under the executable's directory.
    // Restrict dependencies to that directory and System32 as well.
    let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32;
    unsafe {
        Some(Owned::new(
            LoadLibraryExW(&HSTRING::from(path), None, flags).ok()?,
        ))
    }
}

fn load_pair(dir: &Path, core_name: &str, gpu_name: &str) -> Option<Api> {
    let core = library(&dir.join(core_name))?;
    // SAFETY: Resolve the matching DLLs' C exports as declared in hb.h and
    // hb-gpu.h. Retain both module references for the static table on success.
    unsafe {
        let hb = Core::load(*core, "hb_")?;
        if (hb.version_atleast)(15, 2, 0) == 0 {
            return None;
        }
        let gpu = library(&dir.join(gpu_name))?;
        let api = Api {
            core: hb,
            gpu: Gpu::load(*gpu, "hb_gpu_")?,
            draw: Codec::load(*gpu, "hb_gpu_draw_")?,
            paint: Codec::load(*gpu, "hb_gpu_paint_")?,
        };
        std::mem::forget((gpu, core));
        Some(api)
    }
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent().filter(|dir| dir.is_absolute())?;
        load_pair(dir, "harfbuzz.dll", "harfbuzz-gpu.dll")
            .or_else(|| load_pair(dir, "harfbuzz-0.dll", "harfbuzz-gpu-0.dll"))
            .or_else(|| load_pair(dir, "libharfbuzz-0.dll", "libharfbuzz-gpu-0.dll"))
    })
    .as_ref()
}

pub(super) struct Encoder {
    api: &'static Api,
    font: NonNull<c_void>,
    draw: Option<NonNull<c_void>>,
    paint: Option<NonNull<c_void>>,
}

// SAFETY: The store serializes access to each exclusively owned handle.
// HarfBuzz OpenType fonts and the CPU encoders have no thread affinity.
unsafe impl Send for Encoder {}

impl Encoder {
    pub(super) fn new(data: &[u8], index: u32, variations: &[(u32, f32)]) -> Option<Self> {
        let api = api()?;
        let hb = &api.core;
        let axes: Vec<_> = variations
            .iter()
            .map(|&(tag, value)| Variation { tag, value })
            .collect();
        let count = axes.len().try_into().ok()?;
        // SAFETY: HB_MEMORY_MODE_DUPLICATE copies the bytes during this call.
        // Each new handle retains its input before we release our reference.
        unsafe {
            let blob = NonNull::new((hb.blob_create_or_fail)(
                data.as_ptr(),
                data.len().try_into().ok()?,
                0,
                std::ptr::null_mut(),
                None,
            ))?;
            let face = (hb.face_create)(blob.as_ptr(), index);
            (hb.blob_destroy)(blob.as_ptr());
            let face = NonNull::new(face)?;
            let font = (hb.font_create)(face.as_ptr());
            (hb.face_destroy)(face.as_ptr());
            let font = NonNull::new(font)?;
            (hb.font_set_scale)(font.as_ptr(), SCALE, SCALE);
            if count > 0 {
                (hb.font_set_variations)(font.as_ptr(), axes.as_ptr(), count);
            }
            Some(Self {
                api,
                font,
                draw: None,
                paint: None,
            })
        }
    }

    pub(super) fn encode(&mut self, glyph: u32, paint: bool) -> Option<Glyph> {
        let (codec, slot) = if paint {
            (&self.api.paint, &mut self.paint)
        } else {
            (&self.api.draw, &mut self.draw)
        };
        // SAFETY: Each slot is only used with the functions that created it.
        // hb_glyph_extents_t holds four consecutive i32s. Copy the short4s
        // before giving the buffer back to the encoder.
        unsafe {
            if slot.is_none() {
                *slot = NonNull::new((codec.create_or_fail)());
            }
            let handle = (*slot)?.as_ptr();
            (codec.clear)(handle);
            if (codec.glyph_or_fail)(handle, self.font.as_ptr(), glyph) == 0 {
                return None;
            }
            let mut extents = [0; 4];
            let blob = NonNull::new((codec.encode)(handle, &mut extents))?;
            let mut len = 0;
            let data = (self.api.core.blob_get_data)(blob.as_ptr(), &mut len);
            let len = len as usize;
            let valid =
                !data.is_null() && len > 0 && len <= isize::MAX as usize && len.is_multiple_of(8);
            let result = valid.then(|| Glyph {
                bytes: std::slice::from_raw_parts(data, len).to_vec(),
                extents,
            });
            (codec.recycle_blob)(handle, blob.as_ptr());
            result
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: Each owned handle is released exactly once by its creator.
        unsafe {
            if let Some(paint) = self.paint {
                (self.api.paint.destroy)(paint.as_ptr());
            }
            if let Some(draw) = self.draw {
                (self.api.draw.destroy)(draw.as_ptr());
            }
            (self.api.core.font_destroy)(self.font.as_ptr());
        }
    }
}

pub(super) fn shader_source() -> Option<String> {
    const FRAGMENT: c_int = 1;
    const HLSL: c_int = 4;
    let api = api()?;
    let mut source = String::new();
    for shader in [
        api.gpu.shader_source,
        api.draw.shader_source,
        api.paint.shader_source,
    ] {
        // SAFETY: Each non-null return is a static, NUL-terminated string.
        let part = unsafe {
            let ptr = shader(FRAGMENT, HLSL);
            if ptr.is_null() {
                return None;
            }
            CStr::from_ptr(ptr).to_str().ok()?
        };
        if part.is_empty() {
            return None;
        }
        source.push_str(part);
        source.push('\n');
    }
    Some(source)
}

#[cfg(test)]
mod tests {
    use super::{Encoder, SCALE, api, shader_source};

    #[test]
    fn optional_dlls_supply_both_encoders_and_their_hlsl() {
        let fonts: [&[u8]; 2] = [
            include_bytes!("../../../../gpui/test_fonts/GpuiTestColor.ttf"),
            include_bytes!("../../../../gpui/test_fonts/GpuiTestColorV1.ttf"),
        ];
        if api().is_none() {
            assert!(shader_source().is_none());
            assert!(Encoder::new(fonts[0], 0, &[]).is_none());
            return;
        }
        let source = shader_source().unwrap();
        assert!(source.contains("float hb_gpu_draw"));
        assert!(source.contains("float4 hb_gpu_paint"));
        for data in fonts {
            // Each fixture paints glyph 1 with the outline of glyph 2.
            let mut encoder = Encoder::new(data, 0, &[]).unwrap();
            let outline = encoder.encode(2, false).unwrap();
            let paint = encoder.encode(1, true).unwrap();
            assert_eq!(outline.extents, paint.extents);
            assert!((paint.extents[2] - SCALE * 6 / 10).abs() <= 1);
            assert!(encoder.encode(2, true).is_none());
            assert_eq!(paint.bytes, encoder.encode(1, true).unwrap().bytes);
            assert_eq!(outline.bytes, encoder.encode(2, false).unwrap().bytes);
        }
    }
}
