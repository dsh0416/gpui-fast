//! Only the atlas builder can consume an encoded glyph. Bounds are requested
//! earlier and cached independently, so calculate Swash's own placement even
//! when the eventual consumer might need its bitmap.

use anyhow::{Context as _, Result, ensure};
use gpui::{
    Bounds, DevicePixels, RenderGlyphParams, SUBPIXEL_VARIANTS_X, SUBPIXEL_VARIANTS_Y, Size,
    TextRenderingMode, point, size,
};
use skrifa::MetadataProvider as _;
use swash::{
    scale::image::{Content, Image},
    zeno::{Origin, Placement, Vector},
};

use super::Source;
use crate::{
    cosmic_text_system::CosmicTextSystemState,
    fast::{colr_v1, synthetic_italic},
};

/// GPUI consults this only for PlatformDefault. An explicit LCD request keeps
/// using the subpixel atlas and Swash's per-channel coverage.
pub(crate) fn mode() -> TextRenderingMode {
    if super::available() {
        TextRenderingMode::Grayscale
    } else {
        TextRenderingMode::Subpixel
    }
}

/// Swash and the COLRv1 painter use a y-up offset in scaled glyph coordinates.
fn phase(params: &RenderGlyphParams) -> Vector {
    Vector::new(
        params.subpixel_variant.x as f32 / SUBPIXEL_VARIANTS_X as f32 / params.scale_factor,
        params.subpixel_variant.y as f32 / SUBPIXEL_VARIANTS_Y as f32 / params.scale_factor,
    )
}

/// The sprite's top left relative to the fractional pen, in y-down pixels.
pub(crate) fn origin(params: &RenderGlyphParams, bounds: Bounds<DevicePixels>) -> [f32; 2] {
    let offset = phase(params);
    [
        bounds.origin.x.0 as f32 - offset.x,
        bounds.origin.y.0 as f32 + offset.y,
    ]
}

pub(crate) fn bounds(
    state: &mut CosmicTextSystemState,
    params: &RenderGlyphParams,
) -> Option<Bounds<DevicePixels>> {
    if params.subpixel_rendering || !super::available() {
        return None;
    }
    padded(placement(state, params)?)
}

/// A hinted outline can snap inward by a fraction of a pixel. Leave room
/// for the unhinted curve and its antialiasing before GPUI caches the pen.
/// Empty glyphs (notably spaces) must never start producing a sprite.
fn padded(p: Placement) -> Option<Bounds<DevicePixels>> {
    if p.width == 0 || p.height == 0 {
        return Some(Bounds::default());
    }
    let width = i32::try_from(p.width).ok()?.checked_add(2)?;
    let height = i32::try_from(p.height).ok()?.checked_add(2)?;
    Some(Bounds::new(
        point(
            DevicePixels(p.left.checked_sub(1)?),
            DevicePixels(p.top.checked_add(1)?.checked_neg()?),
        ),
        size(DevicePixels(width), DevicePixels(height)),
    ))
}

/// Bounds can outlive the GPU store. A standalone or fallback bitmap must
/// put the same pixels at the same position inside the box the caller got.
pub(crate) fn pad(image: &mut Image, bounds: Bounds<DevicePixels>) -> Result<()> {
    let placement = image.placement;
    if bounds.size.width.0 as u32 == placement.width
        && bounds.size.height.0 as u32 == placement.height
    {
        return Ok(());
    }
    ensure!(
        placement.width > 0 && placement.height > 0 && padded(placement) == Some(bounds),
        "unexpected glyph placement"
    );
    let stride = match image.content {
        Content::Mask => 1,
        Content::SubpixelMask | Content::Color => 4,
    };
    let width = bounds.size.width.0 as usize;
    let height = bounds.size.height.0 as usize;
    let pitch = width.checked_mul(stride).context("glyph row too wide")?;
    let len = pitch.checked_mul(height).context("glyph image too large")?;
    let row = pitch - 2 * stride;
    ensure!(image.data.len() == row * (height - 2), "invalid glyph data");
    let mut bytes = vec![0; len];
    for (src, dst) in image
        .data
        .chunks_exact(row)
        .zip(bytes[pitch..].chunks_exact_mut(pitch))
    {
        dst[stride..stride + row].copy_from_slice(src);
    }
    image.data = bytes;
    image.placement = Placement {
        left: bounds.origin.x.0,
        top: -bounds.origin.y.0,
        width: width as u32,
        height: height as u32,
    };
    Ok(())
}

fn exact_bitmap(face: swash::FontRef<'_>, glyph_id: u16, ppem: f32) -> bool {
    face.alpha_strikes()
        .find_by_exact_ppem(ppem as u16, glyph_id)
        .is_some()
}

fn placement(state: &mut CosmicTextSystemState, params: &RenderGlyphParams) -> Option<Placement> {
    let loaded = state.loaded_fonts.get(params.font_id.0)?;
    let glyph_id = u16::try_from(params.glyph_id.0).ok()?;
    let ppem = f32::from(params.font_size) * params.scale_factor;
    if !ppem.is_finite() || ppem <= 0. {
        return None;
    }
    let offset = phase(params);
    let face = loaded.font.as_swash();
    let synthetic = state.synthetic_italic.is_twin(params.font_id);
    if params.is_emoji {
        let index = state.font_system.db().face(loaded.font.id())?.index;
        let font = skrifa::FontRef::from_index(loaded.font.data(), index).ok()?;
        if let Some((_, placement, _)) =
            colr_v1::prepare(&font, glyph_id, ppem, (offset.x, offset.y))
        {
            return Some(placement);
        }
    } else if !synthetic && exact_bitmap(face, glyph_id, ppem) {
        // An exact-size bitmap strike takes precedence over the outline.
        return None;
    }

    let mut scaler = state
        .swash_scale_context
        .builder(face)
        .size(ppem)
        .hint(true)
        .normalized_coords(&loaded.coords)
        .build();
    if params.is_emoji {
        // Swash places COLRv0 from the joint bounds of all its layers.
        // Unsupported color glyphs (including bitmap emoji) stay on Swash.
        let bounds = scaler.scale_color_outline(glyph_id)?.bounds();
        let height = bounds.height().ceil() as u32;
        return Some(Placement {
            left: (bounds.min.x + offset.x).floor() as i32,
            top: i32::try_from(height)
                .ok()?
                .checked_add((bounds.min.y + offset.y).ceil() as i32)?,
            width: bounds.width().ceil() as u32,
            height,
        });
    }
    let mut outline = scaler.scale_outline(glyph_id)?;
    if synthetic {
        outline.transform(&synthetic_italic::transform());
    }
    Some(Placement::compute(Origin::BottomLeft, offset, &outline.bounds()).1)
}

fn source<'a>(state: &'a CosmicTextSystemState, params: &RenderGlyphParams) -> Option<Source<'a>> {
    let base = state.synthetic_italic.base(params.font_id);
    let loaded = state.loaded_fonts.get(base.0)?;
    let face = state.font_system.db().face(loaded.font.id())?;
    // GPUI may reuse cached bounds after the first bitmap was consumed.
    // Rebuilding the atlas must still respect the original strike choice.
    if params.is_emoji {
        let font = skrifa::FontRef::from_index(loaded.font.data(), face.index).ok()?;
        let glyph = font
            .color_glyphs()
            .get(skrifa::GlyphId::new(params.glyph_id.0))?;
        if matches!(glyph.format(), skrifa::color::ColorGlyphFormat::ColrV1)
            && colr_v1::has_bitmap_strikes(&font)
        {
            return None;
        }
    } else if base == params.font_id
        && exact_bitmap(
            loaded.font.as_swash(),
            u16::try_from(params.glyph_id.0).ok()?,
            f32::from(params.font_size) * params.scale_factor,
        )
    {
        return None;
    }
    // Cosmic creates separate FontIds at each resolved weight. Swash gets
    // normalized coordinates, HarfBuzz gets the same weight in design units.
    let variations = if loaded.coords.is_empty() {
        Vec::new()
    } else {
        vec![(u32::from_be_bytes(*b"wght"), f32::from(loaded.weight.0))]
    };
    Some(Source {
        data: loaded.font.data(),
        index: face.index,
        variations,
        base,
        shear: if base == params.font_id {
            0.
        } else {
            synthetic_italic::SKEW
        },
    })
}

pub(crate) fn offer(
    state: &CosmicTextSystemState,
    params: &RenderGlyphParams,
    bounds: Bounds<DevicePixels>,
) -> Option<(Size<DevicePixels>, Vec<u8>)> {
    if params.subpixel_rendering || state.pending_glyph_images.contains_key(params) {
        return None;
    }
    super::offer(params, bounds, || source(state, params))
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use anyhow::{Context as _, Result};
    use gpui::{DevicePixels, PlatformTextSystem, RenderGlyphParams, font, point, px};

    use super::{origin, padded, placement};
    use crate::CosmicTextSystem;

    #[test]
    fn cached_outline_bounds_preserve_standalone_bitmap_pixels() -> Result<()> {
        let system = CosmicTextSystem::new_without_system_fonts("Lilex");
        system.add_fonts(vec![
            Cow::Borrowed(include_bytes!(
                "../../../../../assets/fonts/lilex/Lilex-Regular.ttf"
            )),
            Cow::Borrowed(include_bytes!(
                "../../../../gpui/test_fonts/GpuiTestColor.ttf"
            )),
            Cow::Borrowed(include_bytes!(
                "../../../../gpui/test_fonts/GpuiTestColorV1.ttf"
            )),
        ])?;
        for (face, ch, is_emoji) in [
            (font("Lilex"), 'F', false),
            (font("Lilex").italic(), 'g', false),
            (font("GpuiTestColor"), 'A', true),
            (font("GpuiTestColorV1"), 'A', true),
        ] {
            let font_id = system.font_id(&face)?;
            let params = RenderGlyphParams {
                font_id,
                glyph_id: system
                    .glyph_for_char(font_id, ch)
                    .context("missing glyph")?,
                font_size: px(13.),
                subpixel_variant: point(2, 0),
                scale_factor: 2.,
                is_emoji,
                subpixel_rendering: false,
                dilation: 0,
            };
            let p = placement(&mut system.0.write(), &params).context("missing outline")?;
            let bounds = padded(p).context("invalid placement")?;
            assert_eq!(
                origin(&params, bounds),
                [bounds.origin.x.0 as f32 - 0.25, bounds.origin.y.0 as f32]
            );
            // Neither call is in an atlas lookup. Compare the original tight
            // Swash bitmap with the result for previously cached GPU bounds.
            let tight = bounds.dilate(DevicePixels(-1));
            let (_, pixels) = system.rasterize_glyph(&params, tight)?;
            let (size, padded_pixels) = system.rasterize_glyph(&params, bounds)?;
            assert_eq!(size, bounds.size);
            assert!(pixels.iter().any(|&byte| byte != 0));
            let stride = if is_emoji { 4 } else { 1 };
            let pitch = stride * size.width.0 as usize;
            let mut expected = vec![0; pitch * size.height.0 as usize];
            for (i, row) in pixels.chunks_exact(stride * p.width as usize).enumerate() {
                let start = pitch * (i + 1) + stride;
                expected[start..start + row.len()].copy_from_slice(row);
            }
            assert_eq!(padded_pixels, expected, "{face:?}");
        }
        Ok(())
    }
}
