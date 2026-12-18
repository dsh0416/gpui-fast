//! DirectWrite still selects, shapes and measures every face. Only a matching
//! D3D11 atlas lookup may consume the HarfBuzz encoding instead of a bitmap.

use std::{ffi::c_void, ptr, sync::OnceLock};

use gpui::{
    Bounds, ColorBitmapSupport, ColorGlyphSupport, ColrSupport, DevicePixels, FontFaceInfo,
    RenderGlyphParams, Size, TextRenderingMode, point,
};
use windows::{
    Win32::Graphics::DirectWrite::{
        DWRITE_FONT_AXIS_VALUE, DWRITE_FONT_FACE_TYPE_CFF,
        DWRITE_FONT_FACE_TYPE_OPENTYPE_COLLECTION, DWRITE_FONT_FACE_TYPE_TRUETYPE,
        DWRITE_FONT_METRICS1, DWRITE_FONT_SIMULATIONS_NONE, DWRITE_FONT_SIMULATIONS_OBLIQUE,
        DWRITE_LOCALITY_LOCAL, IDWriteFontFace3, IDWriteFontFace5, IDWriteFontFileStream,
    },
    core::Interface as _,
};

use super::harfbuzz_bridge;
use crate::direct_write::{FontInfo, font_table};

#[cfg(test)]
mod tests;

/// The native list only covers COLRv0. Keep it intact in case the renderer
/// changes or a standalone request later needs DirectWrite's bitmap.
#[derive(Debug, Default)]
pub(crate) struct Paint(OnceLock<Option<FontFaceInfo>>);

pub(crate) fn face_info<'a>(font: &'a FontInfo, native: &'a FontFaceInfo) -> &'a FontFaceInfo {
    font.fast_paint
        .0
        .get_or_init(|| {
            let colr = font_table(&font.font_face, *b"COLR")?;
            if !colr.starts_with(&1u16.to_be_bytes()) {
                return None;
            }
            let mut colr = Some(colr);
            Some(FontFaceInfo::from_tables(
                |tag| {
                    if tag == *b"COLR" {
                        colr.take()
                    } else {
                        font_table(&font.font_face, tag)
                    }
                },
                ColorGlyphSupport {
                    colr: ColrSupport::LayersAndPaintGraphs,
                    bitmaps: ColorBitmapSupport::NotDrawn,
                },
            ))
        })
        .as_ref()
        .filter(|_| harfbuzz_bridge::paint_available())
        .unwrap_or(native)
}

/// GPUI consults this preference for PlatformDefault. Explicit ClearType
/// requests still use DirectWrite's three-channel coverage.
pub(crate) fn mode() -> Option<TextRenderingMode> {
    harfbuzz_bridge::available().then_some(TextRenderingMode::Grayscale)
}

/// Grid fitting can move a stem inward. Keep room for the unhinted edges.
/// DirectWrite's CreateAlphaTexture accepts the same expanded rectangle, so
/// an atlas miss or a standalone readback keeps the pen and the bitmap aligned.
pub(crate) fn bounds(
    font: &FontInfo,
    params: &RenderGlyphParams,
    measured: Option<Bounds<DevicePixels>>,
) -> Option<Bounds<DevicePixels>> {
    if params.subpixel_rendering
        || !harfbuzz_bridge::available()
        || (params.is_emoji && !harfbuzz_bridge::paint_available())
    {
        return measured;
    }
    let mut b = measured;
    if params.is_emoji
        && face_info(font, &font.face_info).is_color_glyph(params.glyph_id)
        && let Some(paint) = paint_bounds(&font.font_face, params)
    {
        b = Some(measured.map_or(paint, |ink| ink.union(&paint)));
    }
    let b = b?;
    if !b.is_empty()
        && b.origin.x.0 > i32::MIN
        && b.origin.y.0 > i32::MIN
        && b.size.width.0 <= i32::MAX - 2
        && b.size.height.0 <= i32::MAX - 2
        && b.right().0 < i32::MAX
        && b.bottom().0 < i32::MAX
    {
        return Some(b.dilate(DevicePixels(1)));
    }
    Some(b)
}

/// COLR can place layers outside the base glyph, or on a glyph without an
/// outline. Cover the em and the face's design bounds.
/// The encoder checks the actual paint extents before accepting this box.
fn paint_bounds(
    face: &IDWriteFontFace3,
    params: &RenderGlyphParams,
) -> Option<Bounds<DevicePixels>> {
    let mut m = DWRITE_FONT_METRICS1::default();
    // SAFETY: the output points to an initialized metrics structure.
    unsafe { face.GetMetrics(&mut m) };
    let em = f32::from(m.Base.designUnitsPerEm);
    let scale = f32::from(params.font_size) * params.scale_factor / em;
    let left = (f32::from(m.glyphBoxLeft).min(0.) * scale).floor();
    let top = (-f32::from(m.glyphBoxTop).max(f32::from(m.Base.ascent)) * scale).floor();
    let right = (f32::from(m.glyphBoxRight).max(em) * scale).ceil();
    let bottom = ((-f32::from(m.glyphBoxBottom)).max(f32::from(m.Base.descent)) * scale).ceil();
    // Malformed global metrics must not create oversized fallback bitmaps.
    if !(1.0..=4096.).contains(&(right - left)) || !(1.0..=4096.).contains(&(bottom - top)) {
        return None;
    }
    Some(Bounds::from_corners(
        point(DevicePixels(left as i32), DevicePixels(top as i32)),
        point(DevicePixels(right as i32), DevicePixels(bottom as i32)),
    ))
}

fn shear(face: &IDWriteFontFace3) -> Option<f32> {
    // SAFETY: both queries read metrics from the live face.
    match unsafe { face.GetSimulations() } {
        DWRITE_FONT_SIMULATIONS_NONE => Some(0.),
        DWRITE_FONT_SIMULATIONS_OBLIQUE => {
            // DirectWrite adjusts the caret slope on simulated faces. A real
            // italic face already carries its own slant in the outlines.
            let caret = unsafe { face.GetCaretMetrics() };
            (caret.slopeRun > 0 && caret.slopeRun < caret.slopeRise)
                .then(|| f32::from(caret.slopeRun) / f32::from(caret.slopeRise))
        }
        // Synthetic bold changes contours and can't be represented by a shear.
        _ => None,
    }
}

pub(crate) fn offer(
    face: &IDWriteFontFace3,
    params: &RenderGlyphParams,
    bounds: Bounds<DevicePixels>,
) -> Option<(Size<DevicePixels>, Vec<u8>)> {
    if params.subpixel_rendering {
        return None;
    }
    harfbuzz_bridge::offer(face, params, bounds, shear(face)?).then(|| (bounds.size, Vec::new()))
}

fn variations(face: &IDWriteFontFace3) -> Option<Vec<(u32, f32)>> {
    let Ok(face) = face.cast::<IDWriteFontFace5>() else {
        // Older DirectWrite versions can still supply static fonts. Never
        // silently draw a variable face at its default coordinates.
        return font_table(face, *b"fvar").is_none().then(Vec::new);
    };
    // SAFETY: the immutable face supplies both the count and the axis values.
    unsafe {
        if !face.HasVariations().as_bool() {
            return Some(Vec::new());
        }
        let count = u16::try_from(face.GetFontAxisValueCount()).ok()?;
        if count == 0 {
            return None;
        }
        let mut axes = vec![DWRITE_FONT_AXIS_VALUE::default(); usize::from(count)];
        face.GetFontAxisValues(&mut axes).ok()?;
        axes.into_iter()
            .map(|axis| {
                // DWRITE_MAKE_FONT_AXIS_TAG is little endian, HB_TAG is big endian.
                axis.value
                    .is_finite()
                    .then_some((axis.axisTag.0.swap_bytes(), axis.value))
            })
            .collect()
    }
}

struct Fragment {
    stream: IDWriteFontFileStream,
    context: *mut c_void,
}

impl Drop for Fragment {
    fn drop(&mut self) {
        // SAFETY: every successful ReadFileFragment creates exactly one guard.
        unsafe { self.stream.ReleaseFileFragment(self.context) };
    }
}

/// Borrow the original SFNT, including all faces of a collection, only while
/// the encoder takes its copy. This also works for fonts loaded by add_fonts.
pub(crate) fn with_bytes<R>(
    face: &IDWriteFontFace3,
    f: impl FnOnce(&[u8], u32, &[(u32, f32)]) -> Option<R>,
) -> Option<R> {
    // SAFETY: the file and loader live through CreateStreamFromKey, and each
    // DirectWrite out parameter points at initialized storage of the right size.
    unsafe {
        if !matches!(
            face.GetType(),
            DWRITE_FONT_FACE_TYPE_TRUETYPE
                | DWRITE_FONT_FACE_TYPE_CFF
                | DWRITE_FONT_FACE_TYPE_OPENTYPE_COLLECTION
        ) || face.GetFontFaceReference().ok()?.GetLocality() != DWRITE_LOCALITY_LOCAL
        {
            return None;
        }
        let mut file_count = 0;
        face.GetFiles(&mut file_count, None).ok()?;
        if file_count != 1 {
            return None;
        }
        let mut file = None;
        face.GetFiles(&mut file_count, Some(&raw mut file)).ok()?;
        let file = file?;
        let loader = file.GetLoader().ok()?;
        let mut key = ptr::null_mut();
        let mut key_size = 0;
        file.GetReferenceKey(&mut key, &mut key_size).ok()?;
        if key.is_null() || key_size == 0 {
            return None;
        }
        let stream = loader.CreateStreamFromKey(key, key_size).ok()?;
        let len = u32::try_from(stream.GetFileSize().ok()?).ok()?;
        if len == 0 || len as usize > isize::MAX as usize {
            return None;
        }
        let axes = variations(face)?;
        let mut bytes = ptr::null_mut();
        let mut context = ptr::null_mut();
        stream
            .ReadFileFragment(&mut bytes, 0, u64::from(len), &mut context)
            .ok()?;
        let _fragment = Fragment { stream, context };
        if bytes.is_null() {
            return None;
        }
        // SAFETY: the whole fragment remains readable until the guard drops.
        // The closure cannot return a reference borrowing this temporary slice.
        let bytes = std::slice::from_raw_parts(bytes.cast::<u8>(), len as usize);
        f(bytes, face.GetIndex(), &axes)
    }
}
