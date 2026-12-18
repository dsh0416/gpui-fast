//! Headless cost of repainting a price grid with warm glyph caches.
//!
//! cargo run --release -p gpui_perf --example financial_digits --features financial-bench
//! cargo run --release -p gpui_perf --example financial_digits --features financial-bench,harfbuzz-gpu
//!
//! The native defaults are Metal on macOS and D3D11 on Windows. Append
//! `-- --wgpu` to select wgpu and Cosmic Text, the default on Linux.
//! Append `-- --frames 300 --warmup 50` to change the sample count. Formatting
//! quotes and collecting GPU statistics are outside the per-frame measurement.
//! Without usable timestamps the example prints N/A and zero GPU samples. The
//! separate wall clock columns include the cost of collecting statistics.

extern crate gpui_fast as gpui;
extern crate gpui_platform_fast as gpui_platform;

use anyhow::{Context as _, Result, ensure};
use gpui::{
    AppContext as _, Bounds, Context, DevicePixels, Font, FontId, FontMetrics, FontRun, GlyphId,
    HeadlessAppContext, Hsla, IntoElement, LineLayout, Pixels, PlatformAtlas,
    PlatformHeadlessRenderer, PlatformTextSystem, Render, RenderGlyphParams, Scene, SharedString,
    Size, Styled as _, TextAlign, TextRenderingMode, TextRun, Window, canvas, font, point, px, rgb,
    size,
};
use std::{
    borrow::Cow,
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const COLUMNS: usize = 10;
const ROWS: usize = 40;
const CELL_WIDTH: f32 = 104.;
const CELL_HEIGHT: f32 = 20.;
const FONT_SIZE: f32 = 13.;
const CHINESE: [&str; 4] = ["总市值", "今日开盘", "卖盘数量", "昨日收盘"];
// Reserved by all three renderers for sprites carrying an outline.
const OUTLINE_TEXTURE: u32 = 0xd000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Metal,
    D3D11,
    Wgpu,
}

impl Backend {
    fn renderer(self) -> Result<Box<dyn PlatformHeadlessRenderer>> {
        match self {
            Self::Metal | Self::D3D11 => {
                gpui_platform::current_headless_renderer()?.context("native renderer unavailable")
            }
            #[cfg(not(target_family = "wasm"))]
            Self::Wgpu => Ok(Box::new(gpui_renderer_wgpu::WgpuHeadlessRenderer::new()?)),
            #[cfg(target_family = "wasm")]
            Self::Wgpu => anyhow::bail!("the headless benchmark requires a native wgpu adapter"),
        }
    }

    fn text_system(self, workload: Workload) -> Arc<dyn PlatformTextSystem> {
        use gpui_renderer_wgpu::CosmicTextSystem;
        match self {
            Self::Metal | Self::D3D11 => gpui_platform::current_text_system(),
            Self::Wgpu if workload == Workload::Chinese => {
                Arc::new(CosmicTextSystem::new("IBM Plex Sans"))
            }
            // Only load the bundled Plex face for prices and English labels.
            Self::Wgpu => Arc::new(CosmicTextSystem::new_without_system_fonts("IBM Plex Sans")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Workload {
    Ticking,
    Stable,
    English,
    Chinese,
}

impl Workload {
    fn cells(self, tick: usize) -> Vec<SharedString> {
        (0..ROWS * COLUMNS)
            .map(|index| match self {
                Self::Ticking | Self::Stable => {
                    // One cent per tick. Stagger the cents to exercise every
                    // digit in the fractional part of each frame.
                    let cents = 100_000 + index * 1_003 + tick;
                    format!(
                        "${},{:03}.{:02}",
                        cents / 100_000,
                        cents / 100 % 1_000,
                        cents % 100
                    )
                    .into()
                }
                Self::English => {
                    ["Market cap", "Open price", "Ask volume", "Last close"][index % 4].into()
                }
                Self::Chinese => CHINESE[index % CHINESE.len()].into(),
            })
            .collect()
    }
}

// Keep the control on a single real face. A missing CJK font should not
// turn this into a benchmark of the missing-glyph box.
fn chinese_face(system: &dyn PlatformTextSystem) -> Option<Font> {
    [
        "PingFang SC",
        "Noto Sans CJK SC",
        "Noto Sans SC",
        "Source Han Sans SC",
        "Microsoft YaHei",
        "Hiragino Sans GB",
        "Heiti SC",
        "WenQuanYi Zen Hei",
        "Noto Sans CJK JP",
    ]
    .into_iter()
    .map(font)
    .find(|face| {
        system.font_id(face).is_ok_and(|id| {
            CHINESE.iter().flat_map(|label| label.chars()).all(|ch| {
                system
                    .glyph_for_char(id, ch)
                    .is_some_and(|glyph| glyph.0 != 0)
            })
        })
    })
}

struct Grid {
    cells: Rc<RefCell<Vec<SharedString>>>,
    face: Font,
}

impl Render for Grid {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let cells = self.cells.clone();
        let mut run = TextRun {
            len: 0,
            font: self.face.clone(),
            color: rgb(0xe4efff).into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        canvas(
            |_, _, _| (),
            move |bounds, _, window, cx| {
                window.paint_quad(gpui::fill(bounds, rgb(0x101821)));
                for (i, text) in cells.borrow().iter().enumerate() {
                    run.len = text.len();
                    let line = window.text_system().shape_line(
                        text.clone(),
                        px(FONT_SIZE),
                        std::slice::from_ref(&run),
                        None,
                    );
                    let origin = bounds.origin
                        + point(
                            px((i % COLUMNS) as f32 * CELL_WIDTH + 4.),
                            px((i / COLUMNS) as f32 * CELL_HEIGHT),
                        );
                    line.paint(origin, px(CELL_HEIGHT), TextAlign::Left, None, window, cx)
                        .expect("paint cell");
                }
            },
        )
        .size_full()
    }
}

// Window::draw prepares the scene. Submit it explicitly to the same renderer
// that owns the window's atlas, so submission errors and GPU times are visible.
#[derive(Clone)]
struct Renderer(Rc<RefCell<Box<dyn PlatformHeadlessRenderer>>>);

impl PlatformHeadlessRenderer for Renderer {
    fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> Result<image::RgbaImage> {
        self.0.borrow_mut().render_scene_to_image(scene, size)
    }

    fn render_scene(&mut self, scene: &Scene, size: Size<DevicePixels>) -> Result<()> {
        self.0.borrow_mut().render_scene(scene, size)
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.0.borrow().sprite_atlas()
    }

    fn take_gpu_stats(&mut self) -> Result<gpui::GpuStats> {
        self.0.borrow_mut().take_gpu_stats()
    }
}

// Count whole-line platform calls separately to catch an unintended
// fallback from NumberShaping to Core Text or Cosmic Text.
struct TextSystem {
    inner: Arc<dyn PlatformTextSystem>,
    full_lines: AtomicUsize,
}

impl PlatformTextSystem for TextSystem {
    fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
        self.inner.add_fonts(fonts)
    }

    fn all_font_names(&self) -> Vec<String> {
        self.inner.all_font_names()
    }

    fn font_id(&self, descriptor: &Font) -> Result<FontId> {
        self.inner.font_id(descriptor)
    }

    fn font_metrics(&self, font_id: FontId) -> FontMetrics {
        self.inner.font_metrics(font_id)
    }

    fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Bounds<f32>> {
        self.inner.typographic_bounds(font_id, glyph_id)
    }

    fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
        self.inner.advance(font_id, glyph_id)
    }

    fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
        self.inner.glyph_for_char(font_id, ch)
    }

    fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
        self.inner.glyph_raster_bounds(params)
    }

    fn rasterize_glyph(
        &self,
        params: &RenderGlyphParams,
        bounds: Bounds<DevicePixels>,
    ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
        self.inner.rasterize_glyph(params, bounds)
    }

    fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
        if text.len() > 2 {
            self.full_lines.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.layout_line(text, font_size, runs)
    }

    fn recommended_rendering_mode(&self, font_id: FontId, font_size: Pixels) -> TextRenderingMode {
        self.inner.recommended_rendering_mode(font_id, font_size)
    }

    fn glyph_dilation_for_color(&self, color: Hsla) -> u8 {
        self.inner.glyph_dilation_for_color(color)
    }
}

#[cfg(unix)]
fn frame_clock() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts is a writable timespec.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    assert_eq!(result, 0, "thread CPU clock unavailable");
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

#[cfg(not(unix))]
fn frame_clock() -> Duration {
    use std::sync::OnceLock;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

fn percentiles_us(samples: &mut [Duration]) -> (f64, f64) {
    samples.sort_unstable();
    let at = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1].as_secs_f64() * 1e6;
    (at(50), at(95))
}

fn measure(
    backend: Backend,
    workload: Workload,
    scale: f32,
    warmup: usize,
    frames: usize,
) -> Result<()> {
    let mut renderer = Renderer(Rc::new(RefCell::new(backend.renderer()?)));
    let text = Arc::new(TextSystem {
        inner: backend.text_system(workload),
        full_lines: AtomicUsize::new(0),
    });
    let mut app = HeadlessAppContext::with_platform(text.clone(), Arc::new(()), {
        let renderer = renderer.clone();
        move || Ok(Some(Box::new(renderer.clone())))
    });
    app.update(|cx| {
        cx.set_text_rendering_mode(TextRenderingMode::Grayscale);
        cx.text_system()
            .add_fonts(vec![Cow::Borrowed(include_bytes!(
                "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
            ))])
    })?;
    let face = if workload == Workload::Chinese {
        let Some(face) = chinese_face(text.as_ref()) else {
            eprintln!("Skipping Chinese at {scale}x because no suitable CJK font was found");
            return Ok(());
        };
        eprintln!("Chinese control at {scale}x uses {}", face.family);
        face
    } else {
        font("IBM Plex Sans")
    };
    text.font_id(&face)?;
    let cells = Rc::new(RefCell::new(workload.cells(0)));
    let dimensions = size(
        px(CELL_WIDTH * COLUMNS as f32),
        px(CELL_HEIGHT * ROWS as f32),
    );
    let handle = app.open_window(dimensions, |_, cx| {
        cx.new(|_| Grid {
            cells: cells.clone(),
            face,
        })
    })?;

    app.update_window(handle.into(), |_, window, cx| -> Result<()> {
        window.set_scale_factor(scale);
        let target_size = dimensions.to_device_pixels(scale);
        let mut cpu = Vec::with_capacity(frames);
        let mut gpu = Vec::with_capacity(frames);
        let mut wall = Vec::with_capacity(frames);
        let mut previous_lines = 0;
        let quotes = matches!(workload, Workload::Ticking | Workload::Stable);
        let mut outlines = 0;
        for tick in 1..=warmup + frames {
            if workload == Workload::Ticking {
                *cells.borrow_mut() = workload.cells(tick);
            }
            let wall_start = Instant::now();
            let start = frame_clock();
            window.refresh();
            window.draw(cx).clear(cx);
            renderer.render_scene(window.rendered_scene(), target_size)?;
            let elapsed = frame_clock() - start;
            // Drain each frame separately to avoid overlapping timestamps.
            // wgpu may expose only pass statistics or no queries at all.
            let times = match renderer.take_gpu_stats() {
                Ok(stats) => stats.frame_times,
                Err(error) if error.is::<gpui::GpuStatsUnsupported>() => Vec::new(),
                Err(error) => return Err(error),
            };
            if tick == warmup {
                previous_lines = window.layout_stats().lines_shaped;
                text.full_lines.store(0, Ordering::Relaxed);
            } else if tick > warmup {
                wall.push(wall_start.elapsed());
                cpu.push(elapsed);
                gpu.extend(times);
                let sprites = &window.rendered_scene().monochrome_sprites;
                outlines = sprites
                    .iter()
                    .filter(|s| s.tile.texture_id.index == OUTLINE_TEXTURE)
                    .count();
                if quotes {
                    ensure!(sprites.len() == ROWS * COLUMNS * 9, "missing quote glyphs at tick {tick}");
                    ensure!(
                        outlines == if cfg!(feature = "harfbuzz-gpu") { sprites.len() } else { 0 },
                        "unexpected outline count {outlines} at tick {tick}, check HarfBuzz GPU support"
                    );
                }
            }
        }
        let sprites = &window.rendered_scene().monochrome_sprites;
        ensure!(!sprites.is_empty(), "no text sprites drawn");
        ensure!(window.rendered_scene().subpixel_sprites.is_empty(), "expected grayscale text");
        let shaped = window.layout_stats().lines_shaped - previous_lines;
        let platform_lines = text.full_lines.load(Ordering::Relaxed);
        if workload == Workload::Ticking {
            ensure!(
                shaped >= (frames * ROWS * COLUMNS) as u64,
                "missing quote updates"
            );
            ensure!(
                (platform_lines as u64) < shaped,
                "all quotes fell back to platform shaping"
            );
        }
        let (cpu50, cpu95) = percentiles_us(&mut cpu);
        let (wall50, wall95) = percentiles_us(&mut wall);
        // Some adapters advertise timestamp queries but intermittently return
        // identical timestamps. Dropping just those frames would bias the run.
        let gpu_times = if gpu.len() != frames || gpu.iter().any(Duration::is_zero) {
            eprintln!("No reliable {backend:?} timestamps for {workload:?} at {scale}x");
            gpu.clear();
            "N/A,N/A".to_owned()
        } else {
            let (gpu50, gpu95) = percentiles_us(&mut gpu);
            format!("{gpu50:.2},{gpu95:.2}")
        };
        println!(
            "{workload:?},{scale},{cpu50:.2},{cpu95:.2},{gpu_times},{},{wall50:.2},{wall95:.2},{shaped},{platform_lines},{outlines},{}",
            gpu.len(),
            sprites.len()
        );
        Ok(())
    })?
}

fn main() -> Result<()> {
    let mut backend = if cfg!(target_os = "macos") {
        Backend::Metal
    } else if cfg!(target_os = "windows") {
        Backend::D3D11
    } else {
        Backend::Wgpu
    };
    let mut warmup = 40;
    let mut frames = 200;
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let count = match flag.as_str() {
            "--wgpu" => {
                backend = Backend::Wgpu;
                continue;
            }
            "--frames" => &mut frames,
            "--warmup" => &mut warmup,
            _ => anyhow::bail!("unknown option {flag}"),
        };
        *count = args
            .next()
            .with_context(|| format!("missing count after {flag}"))?
            .parse::<usize>()?;
    }
    ensure!(
        frames > 0 && warmup > 0 && warmup.checked_add(frames).is_some(),
        "invalid frame counts"
    );
    println!(
        "# harfbuzz-gpu={} grid={COLUMNS}x{ROWS} font_px={FONT_SIZE} warmup={warmup} frames={frames} backend={backend:?} text=grayscale timed=draw+submit explicit_gpu_wait=excluded",
        cfg!(feature = "harfbuzz-gpu")
    );
    let clock = if cfg!(unix) { "cpu" } else { "wall" };
    let shaper = match backend {
        Backend::Metal => "core_text",
        Backend::D3D11 => "direct_write",
        Backend::Wgpu => "cosmic",
    };
    println!(
        "workload,scale,{clock}_p50_us,{clock}_p95_us,gpu_p50_us,gpu_p95_us,gpu_samples,wall_with_stats_p50_us,wall_with_stats_p95_us,shaped_lines,{shaper}_lines,outline_sprites_last_frame,mono_sprites_last_frame"
    );
    for scale in [1., 2.] {
        for workload in [
            Workload::Ticking,
            Workload::Stable,
            Workload::English,
            Workload::Chinese,
        ] {
            measure(backend, workload, scale, warmup, frames)?;
        }
    }
    Ok(())
}
