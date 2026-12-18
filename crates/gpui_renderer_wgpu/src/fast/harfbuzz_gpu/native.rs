//! The portable HarfBuzz ABI. Use the same library for the encoder and its
//! WGSL decoder. Each encoder owns its font data independently of fontdb.
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::NonNull;

use super::{Glyph, SCALE};

type Handle = *mut c_void;
#[repr(C)]
struct Variation {
    tag: u32,
    value: f32,
}

unsafe extern "C" {
    fn hb_blob_create_or_fail(
        data: *const u8,
        len: u32,
        mode: c_int,
        user: Handle,
        destroy: Option<unsafe extern "C" fn(Handle)>,
    ) -> Handle;
    fn hb_blob_get_data(blob: Handle, length: *mut u32) -> *const u8;
    fn hb_blob_destroy(blob: Handle);
    fn hb_face_create(blob: Handle, index: u32) -> Handle;
    fn hb_face_destroy(face: Handle);
    fn hb_font_create(face: Handle) -> Handle;
    fn hb_font_set_scale(font: Handle, x: i32, y: i32);
    fn hb_font_set_variations(font: Handle, variations: *const Variation, count: u32);
    fn hb_font_destroy(font: Handle);
    fn hb_gpu_draw_create_or_fail() -> Handle;
    fn hb_gpu_draw_destroy(draw: Handle);
    fn hb_gpu_draw_glyph_or_fail(draw: Handle, font: Handle, id: u32) -> c_int;
    fn hb_gpu_draw_clear(draw: Handle);
    fn hb_gpu_draw_encode(draw: Handle, extents: *mut [i32; 4]) -> Handle;
    fn hb_gpu_draw_recycle_blob(draw: Handle, blob: Handle);
    fn hb_gpu_paint_create_or_fail() -> Handle;
    fn hb_gpu_paint_destroy(paint: Handle);
    fn hb_gpu_paint_glyph_or_fail(paint: Handle, font: Handle, id: u32) -> c_int;
    fn hb_gpu_paint_clear(paint: Handle);
    fn hb_gpu_paint_encode(paint: Handle, extents: *mut [i32; 4]) -> Handle;
    fn hb_gpu_paint_recycle_blob(paint: Handle, blob: Handle);
    fn hb_gpu_shader_source(stage: c_int, lang: c_int) -> *const c_char;
    fn hb_gpu_draw_shader_source(stage: c_int, lang: c_int) -> *const c_char;
    fn hb_gpu_paint_shader_source(stage: c_int, lang: c_int) -> *const c_char;
}

pub(super) struct Encoder {
    font: NonNull<c_void>,
    draw: Option<NonNull<c_void>>,
    paint: Option<NonNull<c_void>>,
}

// SAFETY: The store serializes access to each exclusively owned handle.
// These OpenType font functions have no thread affinity.
unsafe impl Send for Encoder {}

impl Encoder {
    pub(super) fn new(data: &[u8], index: u32, variations: &[(u32, f32)]) -> Option<Self> {
        let axes: Vec<_> = variations
            .iter()
            .map(|&(tag, value)| Variation { tag, value })
            .collect();
        let count = axes.len().try_into().ok()?;
        // SAFETY: HB_MEMORY_MODE_DUPLICATE copies the slice during the call.
        // The face retains the blob and the font retains the face.
        unsafe {
            let blob = NonNull::new(hb_blob_create_or_fail(
                data.as_ptr(),
                data.len().try_into().ok()?,
                0,
                std::ptr::null_mut(),
                None,
            ))?;
            let face = hb_face_create(blob.as_ptr(), index);
            hb_blob_destroy(blob.as_ptr());
            let font = hb_font_create(face);
            hb_face_destroy(face);
            let font = NonNull::new(font)?;
            hb_font_set_scale(font.as_ptr(), SCALE, SCALE);
            if count > 0 {
                hb_font_set_variations(font.as_ptr(), axes.as_ptr(), count);
            }
            Some(Self {
                font,
                draw: None,
                paint: None,
            })
        }
    }

    pub(super) fn encode(&mut self, glyph: u32, paint: bool) -> Option<Glyph> {
        let mut extents = [0; 4];
        // SAFETY: Each draw/paint handle stays paired with its matching
        // encoder functions. hb_glyph_extents_t is four consecutive i32s.
        // The returned bytes are copied before the blob is recycled.
        unsafe {
            let blob = if paint {
                if self.paint.is_none() {
                    self.paint = NonNull::new(hb_gpu_paint_create_or_fail());
                }
                let p = self.paint?.as_ptr();
                hb_gpu_paint_clear(p);
                if hb_gpu_paint_glyph_or_fail(p, self.font.as_ptr(), glyph) == 0 {
                    return None;
                }
                hb_gpu_paint_encode(p, &mut extents)
            } else {
                if self.draw.is_none() {
                    self.draw = NonNull::new(hb_gpu_draw_create_or_fail());
                }
                let d = self.draw?.as_ptr();
                hb_gpu_draw_clear(d);
                if hb_gpu_draw_glyph_or_fail(d, self.font.as_ptr(), glyph) == 0 {
                    return None;
                }
                hb_gpu_draw_encode(d, &mut extents)
            };
            if blob.is_null() {
                return None;
            }
            let mut len = 0;
            let data = hb_blob_get_data(blob, &mut len);
            let result = (!data.is_null() && len > 0).then(|| Glyph {
                bytes: std::slice::from_raw_parts(data, len as usize).to_vec(),
                extents,
            });
            if paint {
                hb_gpu_paint_recycle_blob(self.paint?.as_ptr(), blob);
            } else {
                hb_gpu_draw_recycle_blob(self.draw?.as_ptr(), blob);
            }
            result
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: Release the owned handles exactly once.
        unsafe {
            if let Some(p) = self.paint {
                hb_gpu_paint_destroy(p.as_ptr());
            }
            if let Some(d) = self.draw {
                hb_gpu_draw_destroy(d.as_ptr());
            }
            hb_font_destroy(self.font.as_ptr());
        }
    }
}

pub(super) fn shader_source() -> Option<String> {
    const FRAGMENT: c_int = 1;
    const WGSL: c_int = 2;
    let mut source = String::new();
    // SAFETY: Each non-null result is a static C string owned by HarfBuzz.
    unsafe {
        for f in [
            hb_gpu_shader_source,
            hb_gpu_draw_shader_source,
            hb_gpu_paint_shader_source,
        ] {
            let p = f(FRAGMENT, WGSL);
            if p.is_null() {
                return None;
            }
            let part = CStr::from_ptr(p).to_str().ok()?;
            if part.is_empty() {
                return None;
            }
            source.push_str(part);
            source.push('\n');
        }
    }
    Some(source)
}
