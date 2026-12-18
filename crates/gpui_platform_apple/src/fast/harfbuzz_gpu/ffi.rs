//! The part of hb-coretext.h and hb-gpu.h used for outlines and color layers.
//! The encoder and the Metal helpers come from the same HarfBuzz installation.

use core_foundation::base::TCFType;
use core_text::font::{CTFont, CTFontRef};
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr::NonNull;

// The blob stores quarter-unit coordinates in signed 16-bit integers. This
// leaves almost four em in each direction, independently of the display size.
pub(super) const SCALE: i32 = 2048;

pub(super) struct Glyph {
    /// Packed Metal short4 values.
    pub(super) bytes: Vec<u8>,
    /// x bearing, y bearing, width, height in font units, with y increasing up.
    pub(super) extents: [i32; 4],
}

impl Glyph {
    /// The caller owns a live HarfBuzz blob and recycles it after this copy.
    unsafe fn copy_from(
        blob: NonNull<c_void>,
        extents: [i32; 4],
        header_bytes: u32,
    ) -> Option<Self> {
        let mut len = 0;
        // SAFETY: The caller keeps the blob alive and HarfBuzz supplies the
        // size of the contiguous data. Both Metal decoders address short4s.
        let data = unsafe { hb_blob_get_data(blob.as_ptr(), &mut len) };
        if data.is_null()
            || len < header_bytes
            || !len.is_multiple_of(8)
            || extents[2] <= 0
            || extents[3] >= 0
        {
            return None;
        }
        Some(Self {
            bytes: unsafe { std::slice::from_raw_parts(data.cast(), len as usize) }.to_vec(),
            extents,
        })
    }
}

pub(super) struct Encoder {
    font: NonNull<c_void>,
    draw: NonNull<c_void>,
    paint: Option<NonNull<c_void>>,
}

/// Core Text reports the base outline's box for some COLR fonts. HarfBuzz
/// also measures the layers, including when the base outline is empty.
pub(super) fn color_extents(font: &CTFont, glyph_id: u32) -> Option<[i32; 4]> {
    font.get_font_table(u32::from_be_bytes(*b"COLR"))?;
    let mut extents = [0; 4];
    // SAFETY: The CTFont is live and the four contiguous int32_t fields
    // match hb_glyph_extents_t. The temporary font is released on both paths.
    unsafe {
        let font = NonNull::new(hb_coretext_font_create(font.as_concrete_TypeRef()))?;
        hb_font_set_scale(font.as_ptr(), SCALE, SCALE);
        let ok = hb_font_get_glyph_extents(font.as_ptr(), glyph_id, &mut extents);
        hb_font_destroy(font.as_ptr());
        (ok != 0 && extents[2] > 0 && extents[3] < 0).then_some(extents)
    }
}

// SAFETY: All handles are owned exclusively. Encoding and destruction require
// exclusive access, and neither HarfBuzz nor CTFont requires thread affinity.
unsafe impl Send for Encoder {}

impl Encoder {
    pub(super) fn new(font: &CTFont) -> Option<Self> {
        // SAFETY: CTFont is live for the call. HarfBuzz takes its own reference
        // to the font data and returns an owned hb_font_t.
        unsafe {
            let font = NonNull::new(hb_coretext_font_create(font.as_concrete_TypeRef()))?;
            let Some(draw) = NonNull::new(hb_gpu_draw_create_or_fail()) else {
                hb_font_destroy(font.as_ptr());
                return None;
            };
            hb_font_set_scale(font.as_ptr(), SCALE, SCALE);
            Some(Self {
                font,
                draw,
                paint: None,
            })
        }
    }

    pub(super) fn encode(&mut self, glyph_id: u32) -> Option<Glyph> {
        let draw = self.draw.as_ptr();
        let mut extents = [0; 4];
        // SAFETY: The encoder owns both objects throughout. hb_glyph_extents_t
        // is four consecutive int32_t fields. The blob's bytes remain valid
        // until recycled, and only an owned copy escapes this call.
        unsafe {
            hb_gpu_draw_clear(draw);
            if hb_gpu_draw_glyph_or_fail(draw, self.font.as_ptr(), glyph_id) == 0 {
                return None;
            }
            let blob = NonNull::new(hb_gpu_draw_encode(draw, &mut extents))?;
            let glyph = Glyph::copy_from(blob, extents, 16);
            hb_gpu_draw_recycle_blob(draw, blob.as_ptr());
            glyph
        }
    }

    /// Only real color paints are usable here. A synthesized monochrome layer
    /// would hide the native bitmap fallback for image-based emoji.
    pub(super) fn paint(&mut self, glyph_id: u32) -> Option<Glyph> {
        // SAFETY: The font and paint encoder are exclusively owned. As for
        // draw, the four extents fields are consecutive int32_t values and
        // only copied bytes outlive the blob.
        unsafe {
            if self.paint.is_none() {
                self.paint = NonNull::new(hb_gpu_paint_create_or_fail());
            }
            let paint = self.paint?.as_ptr();
            // A previous glyph may have stopped partway through a paint tree.
            hb_gpu_paint_clear(paint);
            if hb_gpu_paint_glyph_or_fail(paint, self.font.as_ptr(), glyph_id) == 0 {
                return None;
            }
            // Even a successful walk can exceed the GPU encoder's limits.
            let mut extents = [0; 4];
            let blob = NonNull::new(hb_gpu_paint_encode(paint, &mut extents))?;
            let glyph = Glyph::copy_from(blob, extents, 24);
            hb_gpu_paint_recycle_blob(paint, blob.as_ptr());
            glyph
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: Each handle is owned by this encoder and released exactly once.
        unsafe {
            if let Some(paint) = self.paint {
                hb_gpu_paint_destroy(paint.as_ptr());
            }
            hb_gpu_draw_destroy(self.draw.as_ptr());
            hb_font_destroy(self.font.as_ptr());
        }
    }
}

/// Shared fragment helpers followed by the monochrome draw entry point.
pub(super) fn shader_source() -> Option<String> {
    fragment_sources(&[hb_gpu_shader_source, hb_gpu_draw_shader_source])
}

/// The paint entry point expects the shared and draw helpers to precede it.
pub(super) fn paint_shader_source() -> Option<String> {
    fragment_sources(&[hb_gpu_paint_shader_source])
}

type ShaderSource = unsafe extern "C" fn(c_int, c_int) -> *const c_char;

fn fragment_sources(parts: &[ShaderSource]) -> Option<String> {
    const FRAGMENT: c_int = 1;
    const MSL: c_int = 3;
    let mut source = String::new();
    // SAFETY: HarfBuzz returns static, nul-terminated strings for supported
    // languages and stages. Reject missing and empty sources before use.
    unsafe {
        for get_source in parts {
            let part = get_source(FRAGMENT, MSL);
            if part.is_null() {
                return None;
            }
            let part = CStr::from_ptr(part).to_str().ok()?;
            if part.is_empty() {
                return None;
            }
            source.push_str(part);
            source.push('\n');
        }
    }
    Some(source)
}

unsafe extern "C" {
    fn hb_coretext_font_create(font: CTFontRef) -> *mut c_void;
    fn hb_font_set_scale(font: *mut c_void, x: c_int, y: c_int);
    fn hb_font_get_glyph_extents(font: *mut c_void, glyph: u32, extents: *mut [i32; 4]) -> c_int;
    fn hb_font_destroy(font: *mut c_void);
    fn hb_gpu_draw_create_or_fail() -> *mut c_void;
    fn hb_gpu_draw_clear(draw: *mut c_void);
    fn hb_gpu_draw_destroy(draw: *mut c_void);
    fn hb_gpu_draw_glyph_or_fail(draw: *mut c_void, font: *mut c_void, glyph: u32) -> c_int;
    fn hb_gpu_draw_encode(draw: *mut c_void, extents: *mut [i32; 4]) -> *mut c_void;
    fn hb_blob_get_data(blob: *mut c_void, length: *mut c_uint) -> *const c_char;
    fn hb_gpu_draw_recycle_blob(draw: *mut c_void, blob: *mut c_void);
    fn hb_gpu_paint_create_or_fail() -> *mut c_void;
    fn hb_gpu_paint_clear(paint: *mut c_void);
    fn hb_gpu_paint_destroy(paint: *mut c_void);
    fn hb_gpu_paint_glyph_or_fail(paint: *mut c_void, font: *mut c_void, glyph: u32) -> c_int;
    fn hb_gpu_paint_encode(paint: *mut c_void, extents: *mut [i32; 4]) -> *mut c_void;
    fn hb_gpu_paint_recycle_blob(paint: *mut c_void, blob: *mut c_void);
    fn hb_gpu_shader_source(stage: c_int, language: c_int) -> *const c_char;
    fn hb_gpu_draw_shader_source(stage: c_int, language: c_int) -> *const c_char;
    fn hb_gpu_paint_shader_source(stage: c_int, language: c_int) -> *const c_char;
}

#[cfg(test)]
mod tests {
    use super::{Encoder, SCALE, paint_shader_source, shader_source};

    #[test]
    fn encoder_reuses_a_face_across_visible_and_empty_glyphs() {
        let font = core_text::font::new_from_name("Helvetica", 13.).unwrap();
        let characters = [b'A' as u16, b' ' as u16, b'g' as u16];
        let mut ids = [0; 3];
        // SAFETY: Three UTF-16 code units and three writable glyph slots.
        assert!(unsafe {
            font.get_glyphs_for_characters(characters.as_ptr(), ids.as_mut_ptr(), 3)
        });
        let mut encoder = Encoder::new(&font).unwrap();
        drop(font);
        let first = encoder.encode(ids[0].into()).unwrap();
        assert_eq!(first.bytes.len() % 8, 0);
        assert!((SCALE / 2..SCALE).contains(&first.extents[2]));
        assert!(encoder.encode(ids[1].into()).is_none());
        let descender = encoder.encode(ids[2].into()).unwrap();
        assert!(descender.extents[1] + descender.extents[3] < 0);
        let repeated = encoder.encode(ids[0].into()).unwrap();
        assert_eq!(first.extents, repeated.extents);
        assert_eq!(first.bytes, repeated.bytes);
    }

    #[test]
    fn colr_paint_recovers_after_a_glyph_without_layers() {
        // Both fixtures give glyph 1 a red square covering 600 of 1000
        // design units. Glyph 2 is its ordinary, uncolored outline.
        let fonts: [&[u8]; 2] = [
            include_bytes!("../../../../gpui/test_fonts/GpuiTestColor.ttf"),
            include_bytes!("../../../../gpui/test_fonts/GpuiTestColorV1.ttf"),
        ];
        for data in fonts {
            let font = core_text::font::new_from_buffer(data).unwrap();
            let mut encoder = Encoder::new(&font).unwrap();
            assert!(encoder.encode(2).is_some());
            assert!(encoder.paint.is_none());
            let first = encoder.paint(1).unwrap();
            assert!((first.extents[2] - SCALE * 6 / 10).abs() <= 1);
            assert!(encoder.paint(2).is_none());
            let second = encoder.paint(1).unwrap();
            assert_eq!(first.extents, second.extents);
            assert_eq!(first.bytes, second.bytes);
            assert!(encoder.encode(2).is_some());
        }
    }

    #[test]
    fn sbix_image_needs_native_rasterization() {
        let data = include_bytes!("../../../../../assets/fonts/sbix-test/SbixTest.ttf");
        let font = core_text::font::new_from_buffer(data).unwrap();
        let mut encoder = Encoder::new(&font).unwrap();
        assert!(encoder.paint(1).is_none());
    }

    #[test]
    fn metal_source_includes_shared_and_draw_helpers_once() {
        let source = shader_source().unwrap();
        assert!(source.contains("hb_gpu_ppem"));
        assert!(source.contains("float hb_gpu_draw"));
        let paint = paint_shader_source().unwrap();
        assert!(paint.contains("float4 hb_gpu_paint"));
        assert!(!paint.contains("float hb_gpu_draw"));
        assert!(!paint.contains("float hb_gpu_ppem"));
    }
}
