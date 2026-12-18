//! Use in-memory fonts and D3D11's offscreen target, with WARP on machines
//! without hardware acceleration. Only direct drawing needs the HarfBuzz DLL.

use std::borrow::Cow;

use anyhow::{Context as _, Result};
use gpui::{
    AtlasTextureKind, AtlasTile, Bounds, ContentMask, DevicePixels, Font, FontRun,
    MonochromeSprite, PlatformAtlas, PlatformHeadlessRenderer as _, PlatformTextSystem,
    PolychromeSprite, RenderGlyphParams, ScaledPixels, Scene, TextRenderingMode,
    TransformationMatrix, font, point, px, size, white,
};
use gpui_renderer_d3d11::D3D11HeadlessRenderer;
use windows::{
    Win32::Graphics::DirectWrite::{
        DWRITE_FONT_AXIS_TAG_WEIGHT, DWRITE_FONT_AXIS_VALUE, DWRITE_FONT_SIMULATIONS_BOLD,
        DWRITE_FONT_SIMULATIONS_NONE, IDWriteFontFace5,
    },
    core::Interface as _,
};

use super::{harfbuzz_bridge, shear, with_bytes};
use crate::direct_write::DirectWriteTextSystem;

const PLEX: &[u8] =
    include_bytes!("../../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");
const VARIABLE: &[u8] = include_bytes!("../../../../gpui/test_fonts/GpuiTestVariable.ttf");
const COLOR: &[u8] = include_bytes!("../../../../gpui/test_fonts/GpuiTestColor.ttf");
const PAINT: &[u8] = include_bytes!("../../../../gpui/test_fonts/GpuiTestColorV1.ttf");
const DIRECT: u32 = 0xd000_0000;

#[test]
fn directwrite_returns_original_file_and_distinguishes_simulations() -> Result<()> {
    let system = DirectWriteTextSystem::new()?;
    system.add_fonts(vec![Cow::Borrowed(PLEX)])?;
    let regular = system.font_id(&font("IBM Plex Sans"))?;
    let italic = system.font_id(&font("IBM Plex Sans").italic())?;
    let state = system.state.read();
    let face = &state.fonts[regular.0].font_face;
    assert_eq!(shear(face), Some(0.));
    assert!(shear(&state.fonts[italic.0].font_face).is_some_and(|s| s > 0.));
    let bold = unsafe {
        face.GetFontFaceReference()?
            .CreateFontFaceWithSimulations(DWRITE_FONT_SIMULATIONS_BOLD)?
    };
    assert_eq!(shear(&bold), None);
    with_bytes(face, |bytes, index, axes| {
        assert!(bytes == PLEX);
        assert_eq!(index, 0);
        assert!(axes.is_empty());
        Some(())
    })
    .context("missing DirectWrite font file")
}

#[test]
fn directwrite_axis_tags_and_values_use_harfbuzz_conventions() -> Result<()> {
    let system = DirectWriteTextSystem::new()?;
    system.add_fonts(vec![Cow::Borrowed(VARIABLE)])?;
    let id = system.font_id(&font("GpuiTestVariable"))?;
    let state = system.state.read();
    let Ok(face) = state.fonts[id.0].font_face.cast::<IDWriteFontFace5>() else {
        eprintln!("skipped variable coordinates: IDWriteFontFace5 is unavailable");
        return Ok(());
    };
    let instance = unsafe {
        face.GetFontResource()?.CreateFontFace(
            DWRITE_FONT_SIMULATIONS_NONE,
            &[DWRITE_FONT_AXIS_VALUE {
                axisTag: DWRITE_FONT_AXIS_TAG_WEIGHT,
                value: 550.,
            }],
        )?
    };
    with_bytes(&instance, |bytes, _, axes| {
        assert!(bytes == VARIABLE);
        assert!(
            axes.contains(&(u32::from_be_bytes(*b"wght"), 550.)),
            "{axes:?}"
        );
        Some(())
    })
    .context("missing variable font bytes")
}

#[test]
fn collection_keeps_the_selected_face_index() -> Result<()> {
    // A TTC uses absolute table offsets, even in the second SFNT directory.
    let mut data = b"ttcf\x00\x01\x00\x00\x00\x00\x00\x02".to_vec();
    data.resize(20, 0);
    for (i, face) in [COLOR, PAINT].into_iter().enumerate() {
        let base = data.len().next_multiple_of(4);
        data.resize(base, 0);
        data[12 + 4 * i..16 + 4 * i].copy_from_slice(&(base as u32).to_be_bytes());
        data.extend_from_slice(face);
        let count = usize::from(u16::from_be_bytes(face[4..6].try_into()?));
        for record in (12..12 + count * 16).step_by(16) {
            let field = record + 8;
            let offset = u32::from_be_bytes(face[field..field + 4].try_into()?) + base as u32;
            data[base + field..base + field + 4].copy_from_slice(&offset.to_be_bytes());
            if &face[record..record + 4] == b"head" {
                data[offset as usize + 8..offset as usize + 12].fill(0);
            }
        }
    }
    let system = DirectWriteTextSystem::new()?;
    system.add_fonts(vec![Cow::Owned(data.clone())])?;
    let id = system.font_id(&font("GpuiTestColorV1"))?;
    let state = system.state.read();
    with_bytes(&state.fonts[id.0].font_face, |bytes, index, _| {
        assert_eq!(bytes, data);
        assert_eq!(index, 1);
        Some(())
    })
    .context("missing collection")
}

fn shape(system: &DirectWriteTextSystem, face: Font, text: &str) -> Result<RenderGlyphParams> {
    let font_id = system.font_id(&face)?;
    let line = system.layout_line(
        text,
        px(24.),
        &[FontRun {
            font_id,
            len: text.len(),
        }],
    );
    let run = line.runs.first().context("missing run")?;
    let glyph = run.glyphs.first().context("missing glyph")?;
    Ok(RenderGlyphParams {
        font_id: run.font_id,
        glyph_id: glyph.id,
        font_size: px(24.),
        subpixel_variant: point(0, 0),
        scale_factor: 2.,
        is_emoji: glyph.is_emoji,
        subpixel_rendering: false,
        dilation: 0,
    })
}

fn lookup(
    atlas: &dyn PlatformAtlas,
    system: &DirectWriteTextSystem,
    params: &RenderGlyphParams,
    x: f32,
) -> Result<(AtlasTile, Bounds<ScaledPixels>)> {
    let rect = system.glyph_raster_bounds(params)?;
    let tile = atlas
        .get_or_insert_with(params.clone().into(), &mut || {
            let (size, bytes) = system.rasterize_glyph(params, rect)?;
            Ok(Some((size, Cow::Owned(bytes))))
        })?
        .context("missing atlas tile")?;
    // The same request outside the atlas must always return real pixels.
    let (size, bytes) = system.rasterize_glyph(params, rect)?;
    let channels = if params.is_emoji || params.subpixel_rendering {
        4
    } else {
        1
    };
    assert_eq!(size, rect.size);
    assert_eq!(
        bytes.len(),
        (size.width.0 * size.height.0 * channels) as usize
    );
    assert!(bytes.iter().any(|&byte| byte != 0));
    let bounds = Bounds::new(
        point(ScaledPixels(x + 8.), ScaledPixels(48.)) + rect.origin.map(ScaledPixels::from),
        size.map(ScaledPixels::from),
    );
    Ok((tile, bounds))
}

#[test]
fn d3d11_draws_upright_oblique_and_color_and_preserves_cleartype() -> Result<()> {
    let mut renderer = D3D11HeadlessRenderer::new()?;
    let atlas = renderer.sprite_atlas();
    if std::env::var_os("GPUI_TEST_REQUIRE_HARFBUZZ_GPU").is_some() {
        assert!(harfbuzz_bridge::available(), "D3D11 Draw unavailable");
        assert!(
            harfbuzz_bridge::paint_available(),
            "D3D11 Paint unavailable"
        );
    }
    let system = DirectWriteTextSystem::new()?;
    system.add_fonts(vec![
        Cow::Borrowed(PLEX),
        Cow::Borrowed(COLOR),
        Cow::Borrowed(PAINT),
    ])?;
    let regular = shape(&system, font("IBM Plex Sans"), "|")?;
    let lcd = RenderGlyphParams {
        subpixel_rendering: true,
        ..regular
    };
    let (tile, _) = lookup(atlas.as_ref(), &system, &lcd, 0.)?;
    assert_eq!(tile.texture_id.kind, AtlasTextureKind::Subpixel);
    assert_ne!(tile.texture_id.index, DIRECT);
    if !harfbuzz_bridge::available() {
        let (tile, _) = lookup(atlas.as_ref(), &system, &regular, 0.)?;
        assert_ne!(tile.texture_id.index, DIRECT);
        let color = shape(&system, font("GpuiTestColor"), "A")?;
        let v1 = shape(&system, font("GpuiTestColorV1"), "A")?;
        assert!(color.is_emoji && !v1.is_emoji);
        for params in [color, v1] {
            let (tile, _) = lookup(atlas.as_ref(), &system, &params, 0.)?;
            assert_ne!(tile.texture_id.index, DIRECT);
        }
        eprintln!("checked bitmap fallback, direct drawing is unavailable");
        return Ok(());
    }
    assert_eq!(
        system.recommended_rendering_mode(regular.font_id, regular.font_size),
        TextRenderingMode::Grayscale
    );
    // The quote shaper hands the renderer the same small glyph alphabet at
    // both scales. Verify that every phase uses the same cached geometry.
    for ch in "$0123456789,.".chars() {
        let mut params = shape(&system, font("IBM Plex Sans"), &ch.to_string())?;
        params.font_size = px(13.);
        let mut id = None;
        for scale in [1., 2.] {
            params.scale_factor = scale;
            for phase in 0..gpui::SUBPIXEL_VARIANTS_X {
                params.subpixel_variant.x = phase;
                let (tile, _) = lookup(atlas.as_ref(), &system, &params, 0.)?;
                assert_eq!(
                    tile.texture_id.index, DIRECT,
                    "{ch} at {scale}x phase {phase}"
                );
                assert_eq!(tile.tile_id, *id.get_or_insert(tile.tile_id));
            }
        }
    }
    let italic = shape(&system, font("IBM Plex Sans").italic(), "|")?;
    assert_ne!(regular.font_id, italic.font_id);
    let small = RenderGlyphParams {
        font_size: px(12.),
        subpixel_variant: point(2, 0),
        ..regular
    };
    let mask = |right| ContentMask {
        bounds: Bounds::new(
            Default::default(),
            size(ScaledPixels(right), ScaledPixels(64.)),
        ),
    };
    let mut scene = Scene::default();
    for (x, params) in [(0., &regular), (64., &italic), (128., &small)] {
        let (tile, bounds) = lookup(atlas.as_ref(), &system, params, x)?;
        assert_eq!(tile.texture_id.kind, AtlasTextureKind::Monochrome);
        assert_eq!(tile.texture_id.index, DIRECT, "{params:?}");
        scene.insert_primitive(MonochromeSprite {
            order: 0,
            animation: Default::default(),
            tile,
            bounds,
            content_mask: mask(320.),
            color: white(),
            transformation: TransformationMatrix::unit(),
        });
    }
    let paint = harfbuzz_bridge::paint_available();
    for (x, family) in [(192., "GpuiTestColor"), (256., "GpuiTestColorV1")] {
        let params = shape(&system, font(family), "A")?;
        assert_eq!(
            params.is_emoji,
            family == "GpuiTestColor" || paint,
            "{family}"
        );
        if paint && family == "GpuiTestColorV1" {
            // A pure paint graph with no base outline has no native ink box.
            let state = system.state.read();
            let font = &state.fonts[params.font_id.0];
            assert!(super::bounds(font, &params, None).is_some_and(|b| !b.is_empty()));
        }
        let (tile, bounds) = lookup(atlas.as_ref(), &system, &params, x)?;
        if !params.is_emoji {
            assert_eq!(tile.texture_id.kind, AtlasTextureKind::Monochrome);
            continue;
        }
        assert_eq!(tile.texture_id.kind, AtlasTextureKind::Polychrome);
        assert_eq!(tile.texture_id.index == DIRECT, paint, "{family}");
        scene.insert_primitive(PolychromeSprite {
            order: 0,
            pad: 0,
            tile,
            bounds,
            content_mask: mask(x + 28.),
            opacity: 0.5,
            grayscale: false.into(),
            corner_radii: Default::default(),
        });
    }
    scene.finish();
    let image =
        renderer.render_scene_to_image(&scene, size(DevicePixels(320), DevicePixels(64)))?;
    let center = |offset: u32, y| {
        let ink = |x| f32::from(image.get_pixel(offset + x, y)[0]);
        (0..64).map(|x| ink(x) * x as f32).sum::<f32>() / (0..64).map(ink).sum::<f32>()
    };
    assert!((center(0, 24) - center(0, 40)).abs() < 1.);
    assert!(center(64, 24) > center(64, 40) + 1.);
    assert!(center(128, 40).is_finite());
    for x in [192, 256].into_iter().take(if paint { 2 } else { 1 }) {
        let [r, g, b, a] = image.get_pixel(x + 24, 32).0;
        assert!(r.abs_diff(128) <= 1, "red at {x} = {r}");
        assert_eq!([g, b, a], [0, 0, 255]);
        assert_eq!(image.get_pixel(x + 32, 32).0, [0, 0, 0, 255]);
    }
    Ok(())
}
