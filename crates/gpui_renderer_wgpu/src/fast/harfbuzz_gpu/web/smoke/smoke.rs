//! Browser integration test. Read the canvas immediately after GPUI submits,
//! before the browser presents it and clears its drawing buffer.

use anyhow::{Context as _, Result, ensure};
use gpui::{
    AtlasTextureKind, Bounds, ContentMask, DevicePixels, Font, FontFallbacks, FontRun,
    MonochromeSprite, PlatformAtlas, PlatformTextSystem, PolychromeSprite, RenderGlyphParams,
    ScaledPixels, Scene, TransformationMatrix, font, point, px, size, white,
};
use gpui_renderer_wgpu::{
    CosmicTextSystem, WebBackendPreference, WgpuContext, WgpuRenderer, WgpuSurfaceConfig, wgpu,
};
use std::borrow::Cow;
use wasm_bindgen::prelude::{JsValue, wasm_bindgen};
use web_sys::HtmlCanvasElement;

#[wasm_bindgen]
extern "C" {
    fn capture(canvas: &HtmlCanvasElement);
}

fn scene(atlas: &dyn PlatformAtlas, direct: bool) -> Result<Scene> {
    let system = CosmicTextSystem::new_without_system_fonts("Lilex");
    system.add_fonts(vec![
        Cow::Borrowed(include_bytes!(
            "../../../../../../../assets/fonts/lilex/Lilex-Regular.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../../../../../gpui/test_fonts/GpuiTestColor.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../../../../../gpui/test_fonts/GpuiTestColorV1.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../../../../../../assets/fonts/sbix-test/SbixTest.ttf"
        )),
    ])?;
    let bitmap = Font {
        fallbacks: Some(FontFallbacks::from_fonts(vec!["GPUI Sbix Test".into()])),
        ..font("GpuiTestColor")
    };
    let mut scene = Scene::default();
    let faces = [
        (font("Lilex"), 'F'),
        (font("GpuiTestColor"), 'A'),
        (font("GpuiTestColorV1"), 'A'),
        (bitmap, '\u{e000}'),
    ];
    for (ix, (face, ch)) in faces.into_iter().enumerate() {
        let font_size = px(if ix == 3 { 32. } else { 48. });
        let font_id = system.font_id(&face)?;
        let text = ch.to_string();
        let line = system.layout_line(
            &text,
            font_size,
            &[FontRun {
                font_id,
                len: text.len(),
            }],
        );
        let run = line.runs.first().context("missing shaped run")?;
        let glyph = run.glyphs.first().context("missing glyph")?;
        let params = RenderGlyphParams {
            font_id: run.font_id,
            glyph_id: glyph.id,
            font_size,
            subpixel_variant: point(0, 0),
            scale_factor: 1.,
            is_emoji: glyph.is_emoji,
            subpixel_rendering: false,
            dilation: 0,
        };
        let raster = system.glyph_raster_bounds(&params)?;
        let tile = atlas
            .get_or_insert_with(params.clone().into(), &mut || {
                let (size, pixels) = system.rasterize_glyph(&params, raster)?;
                Ok(Some((size, Cow::Owned(pixels))))
            })?
            .context("empty glyph")?;
        ensure!(
            (tile.texture_id.index == 0xd000_0000) == (direct && ix < 3),
            "unexpected renderer for {params:?} at index {ix}"
        );
        let bounds = Bounds::new(
            point(ScaledPixels(8. + ix as f32 * 64.), ScaledPixels(48.))
                + raster.origin.map(ScaledPixels::from),
            tile.bounds.size.map(ScaledPixels::from),
        );
        let content_mask = ContentMask {
            bounds: Bounds::new(
                Default::default(),
                size(ScaledPixels(256.), ScaledPixels(64.)),
            ),
        };
        if ix == 0 {
            ensure!(tile.texture_id.kind == AtlasTextureKind::Monochrome);
            scene.insert_primitive(MonochromeSprite {
                order: 0,
                animation: Default::default(),
                tile,
                bounds,
                content_mask,
                color: white(),
                transformation: TransformationMatrix::unit(),
            });
        } else {
            ensure!(tile.texture_id.kind == AtlasTextureKind::Polychrome);
            scene.insert_primitive(PolychromeSprite {
                order: 0,
                pad: 0,
                tile,
                bounds,
                content_mask,
                grayscale: false.into(),
                opacity: 1.,
                corner_radii: Default::default(),
            });
        }
    }
    scene.finish();
    Ok(scene)
}

async fn run(canvas: HtmlCanvasElement, direct: bool, webgl: bool) -> Result<String> {
    let preference = if webgl {
        WebBackendPreference::WebGl
    } else {
        WebBackendPreference::WebGpu
    };
    let context = WgpuContext::new_web(&canvas, preference).await?.context;
    let scope = context
        .device
        .push_error_scope(wgpu::ErrorFilter::Validation);
    let config = WgpuSurfaceConfig {
        size: size(DevicePixels(256), DevicePixels(64)),
        transparent: false,
        preferred_present_mode: None,
    };
    let mut renderer = WgpuRenderer::new_from_canvas(&context, &canvas, config)?;
    let scene = scene(renderer.sprite_atlas().as_ref(), direct && !webgl)?;
    ensure!(renderer.draw(&scene), "draw failed");
    capture(&canvas);
    if let Some(error) = scope.pop().await {
        anyhow::bail!("validation failed: {error:?}");
    }
    Ok(format!("{:?}", context.adapter.get_info().backend))
}

#[wasm_bindgen]
pub async fn render(
    canvas: HtmlCanvasElement,
    direct: bool,
    webgl: bool,
) -> Result<String, JsValue> {
    run(canvas, direct, webgl)
        .await
        .map_err(|e| JsValue::from_str(&format!("{e:#}")))
}
