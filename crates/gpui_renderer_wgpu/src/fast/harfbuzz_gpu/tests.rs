//! Exercise the real atlas handoff and frame recorder without a window or system fonts.

use std::borrow::Cow;

use anyhow::{Context as _, Result};
use gpui::{
    AtlasKey, AtlasTextureKind, AtlasTile, Bounds, ContentMask, DevicePixels, Font, FontFallbacks,
    FontRun, FontWeight, MonochromeSprite, PlatformAtlas, PlatformHeadlessRenderer as _,
    PlatformTextSystem, PolychromeSprite, RenderGlyphParams, RenderSvgParams, ScaledPixels, Scene,
    TransformationMatrix, font, point, px, size, white,
};

use super::TEXTURE_INDEX;
use crate::{CosmicTextSystem, WgpuContext, WgpuHeadlessRenderer};

fn renderer() -> Result<Option<WgpuHeadlessRenderer>> {
    let (context, _) = match WgpuContext::new_headless() {
        Ok(gpu) => gpu,
        Err(error) => {
            eprintln!("skipped: no headless wgpu adapter ({error:#})");
            return Ok(None);
        }
    };
    if context.uses_texture_instance_data() {
        eprintln!("skipped: direct glyphs require storage buffers");
        return Ok(None);
    }
    Ok(Some(WgpuHeadlessRenderer::new()?))
}

fn shape(system: &CosmicTextSystem, face: Font, ch: char) -> Result<RenderGlyphParams> {
    let font_id = system.font_id(&face)?;
    let text = ch.to_string();
    let run = FontRun {
        font_id,
        len: text.len(),
    };
    let font_size = px(48.);
    let line = system.layout_line(&text, font_size, &[run]);
    let run = line.runs.first().context("missing shaped run")?;
    let glyph = run.glyphs.first().context("missing shaped glyph")?;
    assert_eq!(Some(glyph.id), system.glyph_for_char(run.font_id, ch));
    Ok(RenderGlyphParams {
        font_id: run.font_id,
        glyph_id: glyph.id,
        font_size,
        subpixel_variant: point(0, 0),
        scale_factor: 1.,
        is_emoji: glyph.is_emoji,
        subpixel_rendering: false,
        dilation: 0,
    })
}

fn glyph(
    atlas: &dyn PlatformAtlas,
    system: &CosmicTextSystem,
    params: &RenderGlyphParams,
    x: f32,
) -> Result<(AtlasTile, Bounds<ScaledPixels>)> {
    let raster = system.glyph_raster_bounds(params)?;
    let tile = atlas
        .get_or_insert_with(params.clone().into(), &mut || {
            let (size, pixels) = system.rasterize_glyph(params, raster)?;
            Ok(Some((size, Cow::Owned(pixels))))
        })?
        .context("missing glyph tile")?;
    let bounds = Bounds::new(
        point(ScaledPixels(x + 8.), ScaledPixels(48.)) + raster.origin.map(ScaledPixels::from),
        tile.bounds.size.map(ScaledPixels::from),
    );
    Ok((tile, bounds))
}

fn mask(right: f32) -> ContentMask<ScaledPixels> {
    ContentMask {
        bounds: Bounds::new(
            Default::default(),
            size(ScaledPixels(right), ScaledPixels(64.)),
        ),
    }
}

fn outline(
    atlas: &dyn PlatformAtlas,
    system: &CosmicTextSystem,
    params: &RenderGlyphParams,
    x: f32,
) -> Result<MonochromeSprite> {
    let (tile, bounds) = glyph(atlas, system, params, x)?;
    assert_eq!(tile.texture_id.kind, AtlasTextureKind::Monochrome);
    assert_eq!(tile.texture_id.index, TEXTURE_INDEX, "{params:?}");
    Ok(MonochromeSprite {
        order: 0,
        animation: Default::default(),
        tile,
        bounds,
        content_mask: mask(256.),
        color: white(),
        transformation: TransformationMatrix::unit(),
    })
}

#[test]
fn outline_reuses_geometry_across_size_and_shear_and_matches_swash() -> Result<()> {
    let Some(mut renderer) = renderer()? else {
        return Ok(());
    };
    let atlas = renderer.sprite_atlas();
    let system = CosmicTextSystem::new_without_system_fonts("Lilex");
    system.add_fonts(vec![Cow::Borrowed(include_bytes!(
        "../../../../../assets/fonts/lilex/Lilex-Regular.ttf"
    ))])?;
    let regular = shape(&system, font("Lilex"), 'F')?;
    let italic = shape(&system, font("Lilex").italic(), 'F')?;
    assert_ne!(regular.font_id, italic.font_id);
    assert_eq!(regular.glyph_id, italic.glyph_id);
    let small = RenderGlyphParams {
        font_size: px(24.),
        subpixel_variant: point(2, 0),
        ..regular
    };
    let direct = outline(atlas.as_ref(), &system, &regular, 0.)?;
    let slanted = outline(atlas.as_ref(), &system, &italic, 64.)?;
    let reduced = outline(atlas.as_ref(), &system, &small, 128.)?;
    assert_eq!(direct.tile.tile_id, slanted.tile.tile_id);
    assert_eq!(direct.tile.tile_id, reduced.tile.tile_id);

    // Explicit LCD coverage must not reuse the cached grayscale outline.
    let lcd = RenderGlyphParams {
        subpixel_rendering: true,
        ..regular
    };
    let (lcd, _) = glyph(atlas.as_ref(), &system, &lcd, 0.)?;
    assert_eq!(lcd.texture_id.kind, AtlasTextureKind::Subpixel);
    assert_ne!(lcd.texture_id.index, TEXTURE_INDEX);

    // Outside the atlas builder Swash still supplies pixels. Put the italic
    // reference in a regular A8 tile so both pipelines draw in one frame.
    let bounds = system.glyph_raster_bounds(&italic)?;
    let (dimensions, bytes) = system.rasterize_glyph(&italic, bounds)?;
    assert_eq!(
        bytes.len(),
        (dimensions.width.0 * dimensions.height.0) as usize
    );
    let key = AtlasKey::Svg(RenderSvgParams {
        path: "swash".into(),
        size: dimensions,
    });
    let bitmap = atlas
        .get_or_insert_with(key, &mut || {
            Ok(Some((dimensions, Cow::Borrowed(bytes.as_slice()))))
        })?
        .context("missing Swash reference")?;
    assert_ne!(bitmap.texture_id.index, TEXTURE_INDEX);
    let mut reference = slanted;
    reference.tile = bitmap;
    reference.bounds.origin.x += ScaledPixels(128.);
    reference.bounds.size = dimensions.map(ScaledPixels::from);

    let mut scene = Scene::default();
    for sprite in [direct, slanted, reduced, reference] {
        scene.insert_primitive(sprite);
    }
    scene.finish();
    let viewport = size(DevicePixels(256), DevicePixels(64));
    let image = renderer.render_scene_to_image(&scene, viewport)?;
    let (mut full, mut half, mut upright_error, mut italic_error) = (0, 0, 0, 0);
    for y in 0..64 {
        for x in 0u32..64 {
            let ink = |offset: u32| u32::from(image.get_pixel(x + offset, y)[0]);
            full += ink(0);
            half += ink(128);
            upright_error += ink(0).abs_diff(ink(192));
            italic_error += ink(64).abs_diff(ink(192));
        }
    }
    assert!(
        full > 0 && half * 3 < full && full < half * 5,
        "{full} vs {half}"
    );
    assert!(italic_error < full / 2, "{italic_error} of {full}");
    assert!(
        italic_error < upright_error / 2,
        "{italic_error} vs {upright_error}"
    );
    Ok(())
}

#[test]
fn quote_glyphs_reuse_outlines_at_small_sizes_and_fractional_origins() -> Result<()> {
    let Some(renderer) = renderer()? else {
        return Ok(());
    };
    let atlas = renderer.sprite_atlas();
    let system = CosmicTextSystem::new_without_system_fonts("IBM Plex Sans");
    system.add_fonts(vec![Cow::Borrowed(include_bytes!(
        "../../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
    ))])?;
    for ch in "$0123456789,.".chars() {
        let mut params = shape(&system, font("IBM Plex Sans"), ch)?;
        params.font_size = px(13.);
        let mut id = None;
        for scale in [1., 2.] {
            params.scale_factor = scale;
            for phase in 0..gpui::SUBPIXEL_VARIANTS_X {
                params.subpixel_variant.x = phase;
                let sprite = outline(atlas.as_ref(), &system, &params, 0.)?;
                assert_eq!(*id.get_or_insert(sprite.tile.tile_id), sprite.tile.tile_id);
            }
        }
    }
    Ok(())
}

#[test]
fn variable_font_weights_have_distinct_stem_widths() -> Result<()> {
    let Some(mut renderer) = renderer()? else {
        return Ok(());
    };
    let atlas = renderer.sprite_atlas();
    let system = CosmicTextSystem::new_without_system_fonts("GpuiTestVariable");
    system.add_fonts(vec![Cow::Borrowed(include_bytes!(
        "../../../../gpui/test_fonts/GpuiTestVariable.ttf"
    ))])?;
    let mut scene = Scene::default();
    for (x, weight) in [(0., 400.), (64., 550.), (128., 700.)] {
        let face = Font {
            weight: FontWeight(weight),
            ..font("GpuiTestVariable")
        };
        let params = shape(&system, face, 'l')?;
        scene.insert_primitive(outline(atlas.as_ref(), &system, &params, x)?);
    }
    scene.finish();
    let image =
        renderer.render_scene_to_image(&scene, size(DevicePixels(192), DevicePixels(64)))?;
    // The font's only varying points are the right edge of a rectangular stem.
    let widths = [0, 64, 128].map(|offset| {
        (offset..offset + 64)
            .map(|x| u32::from(image.get_pixel(x, 32)[0]))
            .sum::<u32>()
    });
    assert!(
        widths[0] > 0 && widths[0] < widths[1] && widths[1] < widths[2],
        "{widths:?}"
    );
    Ok(())
}

#[test]
fn colr_and_sbix_share_a_color_only_frame_with_opacity_and_clipping() -> Result<()> {
    let Some(mut renderer) = renderer()? else {
        return Ok(());
    };
    let atlas = renderer.sprite_atlas();
    let system = CosmicTextSystem::new_without_system_fonts("GpuiTestColor");
    system.add_fonts(vec![
        Cow::Borrowed(include_bytes!(
            "../../../../gpui/test_fonts/GpuiTestColor.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../../../gpui/test_fonts/GpuiTestColorV1.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../../../../assets/fonts/sbix-test/SbixTest.ttf"
        )),
    ])?;
    let v0 = shape(&system, font("GpuiTestColor"), 'A')?;
    let v1 = shape(&system, font("GpuiTestColorV1"), 'A')?;
    // SbixTest has no "m", so Cosmic only uses it as a fallback face.
    let primary = Font {
        fallbacks: Some(FontFallbacks::from_fonts(vec!["GPUI Sbix Test".into()])),
        ..font("GpuiTestColor")
    };
    let mut bitmap = shape(&system, primary, '\u{e000}')?;
    bitmap.font_size = px(32.);

    let mut scene = Scene::default();
    for (params, x, direct) in [(&v0, 0., true), (&v1, 64., true), (&bitmap, 128., false)] {
        assert!(params.is_emoji, "{params:?}");
        let (tile, bounds) = glyph(atlas.as_ref(), &system, params, x)?;
        assert_eq!(tile.texture_id.kind, AtlasTextureKind::Polychrome);
        assert_eq!(tile.texture_id.index == TEXTURE_INDEX, direct, "{params:?}");
        scene.insert_primitive(PolychromeSprite {
            order: 0,
            pad: 0,
            tile,
            bounds,
            content_mask: mask(x + 28.),
            grayscale: false.into(),
            opacity: 0.5,
            corner_radii: Default::default(),
        });
    }
    scene.finish();
    let image =
        renderer.render_scene_to_image(&scene, size(DevicePixels(192), DevicePixels(64)))?;
    for x in [0, 64, 128] {
        let [r, g, b, a] = image.get_pixel(x + 24, 32).0;
        assert!(r.abs_diff(128) <= 1, "half-opacity red at {x} = {r}");
        assert_eq!([g, b, a], [0, 0, 255], "color at {x}");
        assert_eq!(image.get_pixel(x + 32, 32).0, [0, 0, 0, 255], "clip at {x}");
    }
    Ok(())
}
