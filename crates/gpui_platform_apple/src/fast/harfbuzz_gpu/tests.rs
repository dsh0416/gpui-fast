use std::borrow::Cow;

use anyhow::{Context as _, Result};
use gpui::{
    AtlasKey, AtlasTextureKind, AtlasTile, Bounds, ContentMask, DevicePixels, Font, FontRun,
    MonochromeSprite, PlatformAtlas, PlatformTextSystem, PolychromeSprite, RenderGlyphParams,
    RenderSvgParams, ScaledPixels, Scene, TransformationMatrix, font, point, px, size, white,
};

use super::TEXTURE_INDEX;
use crate::{AppleTextSystem, metal_renderer::MetalRenderer};

fn glyph(system: &AppleTextSystem) -> Result<RenderGlyphParams> {
    glyph_for(system, font("Helvetica"), 'F', false)
}

fn glyph_for(
    system: &AppleTextSystem,
    face: Font,
    ch: char,
    is_emoji: bool,
) -> Result<RenderGlyphParams> {
    let font_id = system.font_id(&face)?;
    Ok(RenderGlyphParams {
        font_id,
        glyph_id: system
            .glyph_for_char(font_id, ch)
            .with_context(|| format!("missing {ch:?} in {face:?}"))?,
        font_size: px(40.),
        subpixel_variant: point(0, 0),
        scale_factor: 1.,
        is_emoji,
        subpixel_rendering: false,
        dilation: 0,
    })
}

fn tile(
    atlas: &dyn PlatformAtlas,
    system: &AppleTextSystem,
    params: &RenderGlyphParams,
) -> Result<AtlasTile> {
    let bounds = system.glyph_raster_bounds(params)?;
    atlas
        .get_or_insert_with(params.clone().into(), &mut || {
            let (size, bytes) = system.rasterize_glyph(params, bounds)?;
            Ok(Some((size, Cow::Owned(bytes))))
        })?
        .context("missing glyph tile")
}

fn sprite(tile: AtlasTile, bounds: Bounds<DevicePixels>, x: f32) -> MonochromeSprite {
    MonochromeSprite {
        order: 0,
        animation: Default::default(),
        tile,
        bounds: Bounds::new(
            point(ScaledPixels(x + 8.), ScaledPixels(48.)) + bounds.origin.map(ScaledPixels::from),
            tile.bounds.size.map(ScaledPixels::from),
        ),
        content_mask: ContentMask {
            bounds: Bounds::new(
                Default::default(),
                size(ScaledPixels(256.), ScaledPixels(64.)),
            ),
        },
        color: white(),
        transformation: TransformationMatrix::unit(),
    }
}

/// Place four copies of an asymmetric glyph side by side. The original and
/// the rotated copy share a baseline, so the comparison catches a flipped Y
/// axis, a wrong bearing, or clipping in the glyph's local coordinates.
#[test]
fn outline_matches_native_placement_and_clips_after_rotation() -> Result<()> {
    let mut renderer = MetalRenderer::new_headless(Default::default())?;
    let atlas = renderer.sprite_atlas().as_ref();
    let system = AppleTextSystem::new();
    let large = glyph(&system)?;
    let small = RenderGlyphParams {
        font_size: px(20.),
        subpixel_variant: point(2, 0),
        ..large
    };
    let outline = tile(atlas, &system, &large)?;
    let smaller = tile(atlas, &system, &small)?;
    assert_eq!(outline.texture_id.index, TEXTURE_INDEX);
    assert_eq!(outline.texture_id, smaller.texture_id);
    assert_eq!(outline.tile_id, smaller.tile_id);
    let retina = RenderGlyphParams {
        scale_factor: 2.,
        ..small
    };
    assert_eq!(outline.tile_id, tile(atlas, &system, &retina)?.tile_id);

    // Outside the atlas builder the text system must still return a bitmap.
    // Use the SVG slot to draw it through Metal's ordinary A8 sprite pipeline.
    let bounds = system.glyph_raster_bounds(&large)?;
    let (dimensions, mask) = system.rasterize_glyph(&large, bounds)?;
    let key = AtlasKey::Svg(RenderSvgParams {
        path: "reference".into(),
        size: dimensions,
    });
    let bitmap = atlas
        .get_or_insert_with(key, &mut || {
            Ok(Some((dimensions, Cow::Borrowed(mask.as_slice()))))
        })?
        .context("missing reference tile")?;
    assert_ne!(bitmap.texture_id.index, TEXTURE_INDEX);

    let direct = sprite(outline, bounds, 0.);
    let mut rotated = direct;
    rotated.transformation = TransformationMatrix {
        rotation_scale: [[0., -1.], [1., 0.]],
        translation: [256., 0.],
    };
    rotated.content_mask.bounds.size.width = ScaledPixels(224.);
    let mut scene = Scene::default();
    scene.insert_primitive(direct);
    scene.insert_primitive(sprite(bitmap, bounds, 64.));
    scene.insert_primitive(sprite(smaller, system.glyph_raster_bounds(&small)?, 128.));
    scene.insert_primitive(rotated);
    scene.finish();
    let image =
        renderer.render_scene_to_image(&scene, size(DevicePixels(256), DevicePixels(64)))?;
    let ink = |x, y| u32::from(image.get_pixel(x, y)[0]);
    let (mut full, mut half, mut native_error, mut rotated_error) = (0, 0, 0, 0);
    for y in 0..64 {
        for x in 0..64 {
            let value = ink(x, y);
            full += value;
            half += ink(128 + x, y);
            native_error += value.abs_diff(ink(64 + x, y));
            let turned = ink(255 - y, x);
            if y < 32 {
                assert_eq!(turned, 0, "ink outside the clip at ({}, {x})", 255 - y);
            } else {
                rotated_error += value.abs_diff(turned);
            }
        }
    }
    // Allow the native rasterizer's different stem darkening and edge coverage.
    assert!(
        full > 0 && native_error < full / 2,
        "{native_error} of {full}"
    );
    assert!(half * 3 < full && half * 5 > full, "{half} vs {full}");
    assert!(rotated_error < full / 20, "{rotated_error} of {full}");
    Ok(())
}

#[test]
fn old_scene_survives_buffer_growth_and_glyph_invalidation() -> Result<()> {
    let mut renderer = MetalRenderer::new_headless(Default::default())?;
    let atlas = renderer.sprite_atlas().clone();
    let system = AppleTextSystem::new();
    let params = glyph(&system)?;
    let first = tile(atlas.as_ref(), &system, &params)?;
    assert_eq!(first.texture_id.index, TEXTURE_INDEX);
    let mut scene = Scene::default();
    let viewport = size(DevicePixels(64), DevicePixels(64));
    scene.insert_primitive(MonochromeSprite {
        order: 0,
        animation: Default::default(),
        tile: first,
        bounds: Bounds::new(
            Default::default(),
            first.bounds.size.map(ScaledPixels::from),
        ),
        content_mask: ContentMask {
            bounds: Bounds::new(Default::default(), viewport.map(ScaledPixels::from)),
        },
        color: white(),
        transformation: TransformationMatrix::unit(),
    });
    scene.finish();
    let before = renderer.render_scene_to_image(&scene, viewport)?;
    assert!(before.pixels().any(|pixel| pixel[0] > 0));

    let store = atlas.fast_outlines.0.as_ref().context("outline store")?;
    let initial_capacity = store.lock().gpu.capacity();
    let font_id = system.font_id(&font("PingFang SC"))?;
    for ch in '一'..='俿' {
        if let Some(glyph_id) = system.glyph_for_char(font_id, ch) {
            let other = RenderGlyphParams {
                font_id,
                glyph_id,
                ..params
            };
            tile(atlas.as_ref(), &system, &other)?;
            if store.lock().gpu.capacity() > initial_capacity {
                break;
            }
        }
    }
    assert!(store.lock().gpu.capacity() > initial_capacity);
    atlas.remove_where(&mut |key| matches!(key, AtlasKey::Glyph(_)));
    assert!(atlas.take_glyphs_invalidated());
    let after = renderer.render_scene_to_image(&scene, viewport)?;
    assert_eq!(before, after);
    let fresh = tile(atlas.as_ref(), &system, &params)?;
    assert_eq!(first.texture_id, fresh.texture_id);
    assert_eq!(first.tile_id, fresh.tile_id);
    Ok(())
}

#[test]
fn emoji_uses_the_color_atlas_even_for_a_cached_outline() -> Result<()> {
    let renderer = MetalRenderer::new_headless(Default::default())?;
    let atlas = renderer.sprite_atlas().as_ref();
    let system = AppleTextSystem::new();
    let mut params = glyph(&system)?;
    assert_eq!(
        tile(atlas, &system, &params)?.texture_id.index,
        TEXTURE_INDEX
    );
    params.is_emoji = true;
    let color = tile(atlas, &system, &params)?;
    assert_eq!(color.texture_id.kind, AtlasTextureKind::Polychrome);
    assert_ne!(color.texture_id.index, TEXTURE_INDEX);
    assert!(atlas.metal_texture(color.texture_id).is_some());
    Ok(())
}

// Both COLR fixtures paint a solid red square measuring 0.6 em. Only the v1
// base glyph has an outline of its own. The sbix fixture has a red PNG strike.
fn check_red_square(
    data: &'static [u8],
    family: &'static str,
    ch: char,
    direct: bool,
) -> Result<()> {
    let mut renderer = MetalRenderer::new_headless(Default::default())?;
    let atlas = renderer.sprite_atlas().as_ref();
    let system = AppleTextSystem::new();
    system.add_fonts(vec![Cow::Borrowed(data)])?;
    let params = glyph_for(&system, font(family), ch, true)?;
    let tile = tile(atlas, &system, &params)?;
    assert_eq!(tile.texture_id.kind, AtlasTextureKind::Polychrome);
    assert_eq!(tile.texture_id.index == TEXTURE_INDEX, direct, "{family}");
    if !direct {
        assert!(atlas.metal_texture(tile.texture_id).is_some());
    }

    // Draw only color sprites so this also exercises a frame with no
    // monochrome batches to set up the outline buffers.
    let origin = system
        .glyph_raster_bounds(&params)?
        .origin
        .map(ScaledPixels::from);
    let mut scene = Scene::default();
    for (x, opacity, clip) in [(0., 1., 64.), (64., 0.5, 24.)] {
        scene.insert_primitive(PolychromeSprite {
            order: 0,
            pad: 0,
            tile,
            grayscale: false.into(),
            opacity,
            bounds: Bounds::new(
                point(ScaledPixels(x + 8.), ScaledPixels(40.)) + origin,
                tile.bounds.size.map(ScaledPixels::from),
            ),
            content_mask: ContentMask {
                bounds: Bounds::new(
                    Default::default(),
                    size(ScaledPixels(x + clip), ScaledPixels(64.)),
                ),
            },
            corner_radii: Default::default(),
        });
    }
    scene.finish();
    let image =
        renderer.render_scene_to_image(&scene, size(DevicePixels(128), DevicePixels(64)))?;
    for x in [20, 28] {
        assert_eq!(image.get_pixel(x, 24).0, [255, 0, 0, 255], "{family}");
    }
    let [r, g, b, a] = image.get_pixel(64 + 20, 24).0;
    assert!(r.abs_diff(128) <= 1, "{family} half opacity red = {r}");
    assert_eq!([g, b, a], [0, 0, 255], "{family}");
    assert_eq!(image.get_pixel(64 + 28, 24).0, [0, 0, 0, 255], "{family}");
    Ok(())
}

#[test]
fn colr_layers_and_paints_render_directly_with_opacity_and_clip() -> Result<()> {
    check_red_square(
        include_bytes!("../../../../gpui/test_fonts/GpuiTestColor.ttf"),
        "GpuiTestColor",
        'A',
        true,
    )?;
    check_red_square(
        include_bytes!("../../../../gpui/test_fonts/GpuiTestColorV1.ttf"),
        "GpuiTestColorV1",
        'A',
        true,
    )
}

#[test]
fn sbix_strike_uses_the_bitmap_atlas() -> Result<()> {
    check_red_square(
        include_bytes!("../../../../../assets/fonts/sbix-test/SbixTest.ttf"),
        "GPUI Sbix Test",
        '\u{e000}',
        false,
    )
}

#[test]
fn a_mixed_frame_keeps_draw_paint_and_system_emoji_separate() -> Result<()> {
    let mut renderer = MetalRenderer::new_headless(Default::default())?;
    let atlas = renderer.sprite_atlas().as_ref();
    let system = AppleTextSystem::new();
    system.add_fonts(vec![Cow::Borrowed(include_bytes!(
        "../../../../gpui/test_fonts/GpuiTestColorV1.ttf"
    ))])?;
    let shaped = |family: &'static str, text: &str| -> Result<RenderGlyphParams> {
        let font_id = system.font_id(&font(family))?;
        let run = FontRun {
            font_id,
            len: text.len(),
        };
        let line = system.layout_line(text, px(40.), &[run]);
        let run = line.runs.first().context("missing color run")?;
        let glyph = run.glyphs.first().context("missing color glyph")?;
        assert!(glyph.is_emoji, "{text} should be classified as color");
        Ok(RenderGlyphParams {
            font_id: run.font_id,
            glyph_id: glyph.id,
            font_size: px(40.),
            subpixel_variant: point(0, 0),
            scale_factor: 1.,
            is_emoji: glyph.is_emoji,
            subpixel_rendering: false,
            dilation: 0,
        })
    };
    let color = shaped("GpuiTestColorV1", "A")?;
    let emoji = shaped("Helvetica", "😀")?;
    let mono = RenderGlyphParams {
        is_emoji: false,
        ..color
    };
    let draw = tile(atlas, &system, &mono)?;
    let paint = tile(atlas, &system, &color)?;
    let bitmap = tile(atlas, &system, &emoji)?;
    assert_eq!(draw.texture_id.index, TEXTURE_INDEX);
    assert_eq!(paint.texture_id.index, TEXTURE_INDEX);
    assert_ne!(draw.tile_id, paint.tile_id);
    assert_ne!(bitmap.texture_id.index, TEXTURE_INDEX);
    assert!(atlas.metal_texture(bitmap.texture_id).is_some());
    let mut scene = Scene::default();
    scene.insert_primitive(sprite(draw, system.glyph_raster_bounds(&mono)?, 0.));
    for (params, tile, x) in [(&color, paint, 64.), (&emoji, bitmap, 128.)] {
        let area = sprite(tile, system.glyph_raster_bounds(params)?, x);
        scene.insert_primitive(PolychromeSprite {
            order: 0,
            pad: 0,
            tile,
            grayscale: false.into(),
            opacity: 1.,
            bounds: area.bounds,
            content_mask: area.content_mask,
            corner_radii: Default::default(),
        });
    }
    scene.finish();
    let image =
        renderer.render_scene_to_image(&scene, size(DevicePixels(192), DevicePixels(64)))?;
    assert_eq!(image.get_pixel(20, 36).0, [255, 255, 255, 255]);
    assert_eq!(image.get_pixel(84, 36).0, [255, 0, 0, 255]);
    assert!(
        image
            .enumerate_pixels()
            .any(|(x, _, pixel)| x >= 128 && pixel[0] > pixel[2])
    );
    Ok(())
}

#[test]
fn synthetic_italic_reuses_the_upright_outline_and_matches_native_shear() -> Result<()> {
    let mut renderer = MetalRenderer::new_headless(Default::default())?;
    let atlas = renderer.sprite_atlas().as_ref();
    let system = AppleTextSystem::new();
    let upright = glyph_for(&system, font("PingFang SC"), '中', false)?;
    let italic = glyph_for(&system, font("PingFang SC").italic(), '中', false)?;
    assert_ne!(upright.font_id, italic.font_id);
    assert_eq!(upright.glyph_id, italic.glyph_id);
    let regular = tile(atlas, &system, &upright)?;
    let slanted = tile(atlas, &system, &italic)?;
    assert_eq!(regular.texture_id.index, TEXTURE_INDEX);
    assert_eq!(regular.texture_id, slanted.texture_id);
    assert_eq!(regular.tile_id, slanted.tile_id);

    let viewport = size(DevicePixels(128), DevicePixels(64));
    let mut scene = Scene::default();
    let bounds = system.glyph_raster_bounds(&italic)?;
    scene.insert_primitive(sprite(regular, system.glyph_raster_bounds(&upright)?, 0.));
    scene.insert_primitive(sprite(slanted, bounds, 64.));
    scene.finish();
    let image = renderer.render_scene_to_image(&scene, viewport)?;
    let (dimensions, native) = system.rasterize_glyph(&italic, bounds)?;
    let width = dimensions.width.0 as usize;
    let (mut ink, mut upright_error, mut italic_error) = (0u32, 0u32, 0u32);
    for (index, value) in native.into_iter().enumerate() {
        let x = (8 + bounds.origin.x.0 + (index % width) as i32) as u32;
        let y = (48 + bounds.origin.y.0 + (index / width) as i32) as u32;
        ink += u32::from(value);
        upright_error += u32::from(value.abs_diff(image.get_pixel(x, y)[0]));
        italic_error += u32::from(value.abs_diff(image.get_pixel(64 + x, y)[0]));
    }
    assert!(ink > 0 && italic_error < ink / 2, "{italic_error} of {ink}");
    assert!(
        italic_error < upright_error / 2,
        "{italic_error} vs {upright_error}"
    );
    Ok(())
}

#[test]
fn nested_bitmap_request_cannot_consume_another_atlas_outline() -> Result<()> {
    let outer = MetalRenderer::new_headless(Default::default())?;
    let inner = MetalRenderer::new_headless(Default::default())?;
    let system = AppleTextSystem::new();
    let params = glyph(&system)?;
    let bounds = system.glyph_raster_bounds(&params)?;
    let key = AtlasKey::Svg(RenderSvgParams {
        path: "nested".into(),
        size: bounds.size,
    });
    let tile = outer
        .sprite_atlas()
        .get_or_insert_with(params.clone().into(), &mut || {
            let bitmap = inner
                .sprite_atlas()
                .get_or_insert_with(key.clone(), &mut || {
                    let (size, bytes) = system.rasterize_glyph(&params, bounds)?;
                    assert!(!bytes.is_empty());
                    Ok(Some((size, Cow::Owned(bytes))))
                })?
                .context("inner bitmap")?;
            assert_ne!(bitmap.texture_id.index, TEXTURE_INDEX);
            let (size, bytes) = system.rasterize_glyph(&params, bounds)?;
            Ok(Some((size, Cow::Owned(bytes))))
        })?
        .context("outer outline")?;
    assert_eq!(tile.texture_id.index, TEXTURE_INDEX);
    Ok(())
}
