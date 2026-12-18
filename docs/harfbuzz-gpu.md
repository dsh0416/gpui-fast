# Experimental HarfBuzz GPU glyphs

Enable the optional `harfbuzz-gpu` feature on `gpui_platform` to draw
monochrome outlines, synthetic italics and supported COLRv0 and COLRv1
color glyphs directly into the destination, including retained scroll
layers. The feature is off by default. Layout and number shaping stay
with GPUI and its existing text systems.

| Renderer | Font source | Requirements |
| --- | --- | --- |
| macOS Metal | Core Text | Native HarfBuzz GPU with Core Text support |
| Windows D3D11 | DirectWrite | D3D feature level 11.0 and a pair of HarfBuzz DLLs |
| Linux and FreeBSD wgpu | Cosmic Text | Native HarfBuzz GPU and storage buffers |
| Browser WebGPU | Fonts registered with `add_fonts` | The matching WebAssembly encoder loaded before GPUI starts |

Applications using `gpui_renderer_wgpu` directly can opt in on that crate.
The iOS platform backend is unchanged.

## Building and testing

For Metal and native wgpu, check that `pkg-config --modversion harfbuzz-gpu`
reports at least 15.2.0. Only the Apple renderer needs the Core Text bridge.
On Linux and FreeBSD keep the application's usual `wayland` or `x11` feature
enabled. Without the development files the build warns and keeps native
rendering. A binary linked to dynamic HarfBuzz libraries also needs
those libraries at launch. This experiment
does not bundle them.

Run the tests for the corresponding native renderer. Run both versions of
the benchmark on the same machine.

```sh
cargo test --release -p gpui_platform_apple --features harfbuzz-gpu,runtime_shaders,bench-support
cargo test --release -p gpui_renderer_wgpu --lib --features harfbuzz-gpu,test-support -- --nocapture
cargo run --release -p gpui_perf --example financial_digits --features financial-bench
cargo run --release -p gpui_perf --example financial_digits --features financial-bench,harfbuzz-gpu
```

The example uses offscreen Metal on macOS, D3D11 on Windows and wgpu on
Linux. Append `-- --wgpu` to both commands to select wgpu explicitly.
The wgpu tests print a skip reason when a compatible adapter is unavailable.
Both benchmark variants select grayscale text and print CSV.
The default is 40 warmup frames and 200 measured frames per scenario.
Append `-- --warmup 10 --frames 50` for a shorter run.

If the package probe fails, the feature-specific tests are omitted. Look
for `fast::harfbuzz_gpu` in the test output. To exercise a
build without the system package, run
`HARFBUZZ_GPU_NO_PKG_CONFIG=1 cargo check -p gpui_platform_apple --features harfbuzz-gpu,runtime_shaders`.

## Windows D3D11

Enable `gpui_platform/harfbuzz-gpu` alongside the normal D3D11 backend.
Place matching HarfBuzz 15.2.0 or newer DLLs of the application's
architecture **beside the executable**. The loader accepts these pairs.

| Core | GPU |
| --- | --- |
| `harfbuzz.dll` | `harfbuzz-gpu.dll` |
| `harfbuzz-0.dll` | `harfbuzz-gpu-0.dll` |
| `libharfbuzz-0.dll` | `libharfbuzz-gpu-0.dll` |

The loader checks the executable directory and restricts dependency
resolution to the DLL directory and System32. No import library or
`pkg-config` entry is required for D3D11. Restart the process after
changing DLLs. Missing libraries, missing entry points or unavailable
Draw shaders leave the normal DirectWrite bitmap path active.

For the [official 15.2.0 Win64 build](https://github.com/harfbuzz/harfbuzz/releases/download/15.2.0/harfbuzz-win64-15.2.0.zip),
copy `libharfbuzz-0.dll`, `libharfbuzz-gpu-0.dll`, `libglib-2.0-0.dll`
and `libintl-8.dll` from the archive's `harfbuzz-win64` directory.
The last two are dependencies of this particular build.

Start in a clean target directory with no HarfBuzz DLLs and no strict
test variable. The first run should print `checked bitmap fallback`.
Use the two `Running unittests` paths to locate the test executables.
Copy the DLLs next to **each** executable before the second run, which
requires both Draw and Paint.

```powershell
$tests = @('test', '--release', '--locked', '-p', 'gpui_platform_windows',
           '-p', 'gpui_renderer_d3d11', '--lib', '--features',
           'harfbuzz-gpu,test-support', 'harfbuzz_gpu', '--', '--nocapture')
cargo @tests
# Copy the DLLs into both test executable directories here.
$env:GPUI_TEST_REQUIRE_HARFBUZZ_GPU = '1'
try { cargo @tests } finally { Remove-Item Env:GPUI_TEST_REQUIRE_HARFBUZZ_GPU }
```

For the price benchmark, place the libraries
beside `target/release/examples/financial_digits.exe`. The benchmark
requires all quote glyphs to use the selected path.

On Windows 11 with a GeForce RTX 4070 and Direct3D feature level 11.1,
all five tests passed both without DLLs and with the official 15.2.0
build in strict mode. The strict run exercised runtime HLSL compilation,
grayscale and simulated oblique text, COLRv0 and COLRv1 pixel readback,
and the explicit ClearType bitmap path. All 13 characters used in the
price grid took the direct path at both scales and all four x phases.

## Browser WebGPU

Build the application with `gpui_platform/harfbuzz-gpu`. The browser
needs the encoder as well as the shader. Build the assets once with
Zig 0.14.1 or `uv` and serve them together with the application.
The script verifies the HarfBuzz 15.2.0 release archive and copies its
license alongside the module. An optional second argument accepts a local
copy of `harfbuzz-15.2.0.tar.xz`. Cargo never downloads or builds this
extra module on its own.

```sh
web=crates/gpui_renderer_wgpu/src/fast/harfbuzz_gpu/web
sh "$web/build.sh" public/hb
```

In the JavaScript entry point, initialize the encoder before creating the
WebGPU atlas. Do this in the worker that renders GPUI if rendering runs
in a worker. For a site that should still start if the asset fails to
load, catch the loading error before starting the application.

```js
try {
    const { initHarfBuzzGpu } = await import("/hb/harfbuzz-gpu.mjs");
    await initHarfBuzzGpu();
} catch (error) {
    console.warn("Using bitmap text", error);
}
// Start the existing GPUI application here.
```

The loader publishes the encoder and its WGSL on the current JS global.
WebGL, browser Canvas fallback fonts, explicit LCD text and atlases
created without the encoder use bitmaps. The WASM module is separate
from the application's WASM and requires no WASI host.

### Browser pixel test

The standalone smoke test uses the GPUI wgpu renderer, a browser canvas
and the repository's test fonts. Install the `wasm32-unknown-unknown`
Rust target and `wasm-bindgen-cli` 0.2.129. From the repository root run

```sh
web=crates/gpui_renderer_wgpu/src/fast/harfbuzz_gpu/web
out=target/harfbuzz-web
sh "$web/build.sh" "$out"
cargo +nightly build --target wasm32-unknown-unknown --manifest-path "$web/smoke/Cargo.toml" --target-dir target/hb-test
wasm-bindgen --target web --out-dir "$out" target/hb-test/wasm32-unknown-unknown/debug/gpui_web_hb_test.wasm
cp "$web/smoke/index.html" "$out/"
python3 -m http.server 8000 --bind 127.0.0.1 --directory "$out"
```

Open `http://127.0.0.1:8000/` for direct rendering, `/?bitmap` for WebGPU
without the encoder and `/?webgl` for the WebGL fallback. The test checks
the selected atlas for each glyph and counts white and red pixels after
submission. Both checks matter because a second render pass could clear
the direct glyphs even after a successful submit.

On Chrome 159 on macOS, the WebGPU direct test counted 298, 841, 841
and 1,024 pixels in the four slots (white F, red COLRv0, red COLRv1,
red sbix). WebGPU with no encoder and WebGL with the encoder loaded also
passed. These are visibility and routing checks. Font hinting and
antialiasing can change the counts.

## What the price grid measures

The grid repaints 400 cells at 13 logical pixels, at both 1× and 2×.
Ticking quotes such as `$1,000.01` advance by one cent each frame. Stable
quotes repaint the same numbers. Fixed English and Chinese labels serve as
controls. Prices and English labels use IBM Plex Sans. The Chinese labels
use PingFang SC when available. The wgpu benchmark looks for a suitable
CJK font and skips that control if it cannot find one.

GPUI's [number shaper](../crates/gpui/src/fast/number_shaping.rs) still
assembles prices from measured glyphs and kerning pairs. Digits then use
the same renderer as other glyphs. The example counts uncached lines and
whole lines handed to Core Text, DirectWrite or Cosmic Text separately.
Periodic verification of number shaping accounts for some whole-line
calls even on the fast path.

On Unix, CPU time covers building and submitting the frame on the calling
thread. Windows uses elapsed wall time for this interval.
Formatting quotes, checking coverage and waiting for GPU completion are
outside that measurement. GPU time comes from Metal command buffers,
D3D11 queries or wgpu render pass timestamps. The example collects statistics
after each submission. If timestamps are missing or contain zero durations,
the GPU columns show `N/A`. The separate wall time includes statistics
collection and any associated wait. Without queries it does not guarantee
GPU completion.
These measurements describe steady repainting with warm caches. They
exclude window presentation, pipeline startup and the cost of opening a
new document.
The last two columns report outline and monochrome sprite counts in the last
frame. For both quote workloads, the benchmark checks all 3,600 sprites on
every measured frame and fails on unexpected bitmap fallback.

## Windows D3D11 measurements on GeForce RTX 4070

On 2026-12-19, four pairs of runs alternated which executable ran first
on Windows 11 with a Ryzen 9 7900X and a GeForce RTX 4070. Both used
Rust 1.100.0 MSVC, release builds with LTO and debug info disabled,
40 warmup frames and 200 measured frames per scenario. The direct build
used HarfBuzz 15.2.0. The benchmark used the NVIDIA driver and obtained
all 200 GPU timestamps in every quote run.

Each cell shows the median **p50 / p95** across runs in microseconds per
frame. Submit measures elapsed time for drawing and submitting the frame.
The final column includes the wait for GPU statistics.

| Grid | Scale | Path | Submit | GPU | Wall with stats |
| --- | --- | --- | ---: | ---: | ---: |
| Ticking | 1× | Bitmap | 513 / 831 | 40 / 42 | 562 / 891 |
| Ticking | 1× | Direct | 1170 / 1622 | 2495 / 4219 | 15414 / 16024 |
| Stable | 1× | Bitmap | 289 / 476 | 40 / 41 | 338 / 543 |
| Stable | 1× | Direct | 310 / 375 | 225 / 229 | 546 / 662 |
| Ticking | 2× | Bitmap | 570 / 794 | 60 / 63 | 640 / 871 |
| Ticking | 2× | Direct | 660 / 1073 | 142 / 143 | 809 / 1241 |
| Stable | 2× | Bitmap | 297 / 345 | 61 / 62 | 368 / 449 |
| Stable | 2× | Direct | 320 / 409 | 142 / 143 | 472 / 585 |

All 3,600 price glyphs used the selected path on each frame. Each ticking
run shaped 80,000 uncached lines and sent 312 whole lines to DirectWrite.
Stable prices needed no new lines. Direct drawing increased median GPU
time in every case.

The large 1× outlier followed the **first scenario** in the direct
executable. Ticking ran first in the table above. Increasing warmup
to 500 frames still gave a median of 15.42 ms with statistics. In two
diagnostic runs with only the workload order swapped, Stable ran first
and took 15.51 and 15.57 ms. Ticking ran second and took 0.805 and
0.804 ms, with about 225 µs of GPU time. The cause of the order effect
is unknown. The first row for direct drawing cannot isolate the cost
of changing prices.

The frame timings exclude substantial startup work. The strict pixel
test took 5.72 and 5.57 seconds in two fresh processes. A separate
instrumented run measured 16 ms and 227 ms in `D3DCompile` for the Draw
vertex and pixel shaders, and 12 ms and 5,031 ms for Paint. The first
atlas currently compiles both pipelines even for monochrome prices.
The bytecode cache only lasts for the lifetime of the process.

## Native wgpu measurements on Apple M2 Pro

Four pairs of release runs alternated the order of the bitmap and direct
variants on 2026-12-18. Each run used `--wgpu`, 40 warmup frames and 200
measured frames per scenario. Both variants used Cosmic Text, grayscale
and the wgpu Metal backend. Each cell shows median **p50 / p95** across
runs, in microseconds per frame.

| Grid | Scale | Bitmap CPU | Direct CPU | Bitmap wall with stats | Direct wall with stats |
| --- | --- | ---: | ---: | ---: | ---: |
| Ticking | 1× | 544 / 729 | 637 / 847 | 1003 / 1683 | 2736 / 3589 |
| Stable | 1× | 399 / 494 | 444 / 588 | 841 / 1292 | 2149 / 3021 |
| Ticking | 2× | 574 / 770 | 651 / 848 | 1127 / 1827 | 2026 / 2657 |
| Stable | 2× | 407 / 509 | 423 / 529 | 961 / 1576 | 1449 / 2301 |

All 3,600 sprites per quote frame used the selected renderer. Each ticking
run at each scale shaped 80,000 uncached lines with 312 whole-line calls
to Cosmic Text. Here wgpu reported intermittent zero-duration timestamp
pairs. The wall columns include query resolution, readback and the wait
for completion. They measure the cost of this synchronized benchmark.
Standalone GPU time was unavailable. These results support keeping the
bitmap cache for this workload. Measure browser WebGPU and Linux adapters
separately before drawing conclusions about their performance.

## Metal measurements on Apple M2 Pro

Measured on 2026-12-18 with HarfBuzz 15.2.0, Rust 1.100.1, release builds
and runtime shaders. Five pairs of runs alternated which renderer came
first. Each run used 40 warmup frames and 200 measured frames per scenario.
Values are **microseconds per frame**, shown as **p50 / p95**. Each
percentile is the median of that percentile across the five runs.

| Grid | Scale | Native CPU | Direct CPU | Native GPU | Direct GPU |
| --- | --- | ---: | ---: | ---: | ---: |
| Ticking | 1× | 716 / 1331 | 896 / 1588 | 98 / 1021 | 1288 / 2522 |
| Stable | 1× | 358 / 719 | 488 / 919 | 78 / 1020 | 1176 / 2498 |
| Ticking | 2× | 745 / 1373 | 815 / 1784 | 176 / 1334 | 552 / 1729 |
| Stable | 2× | 406 / 756 | 421 / 843 | 174 / 1224 | 550 / 1609 |
| English | 1× | 363 / 730 | 437 / 782 | 77 / 970 | 1350 / 2582 |
| Chinese | 1× | 232 / 515 | 269 / 529 | 69 / 1216 | 1264 / 2487 |
| English | 2× | 367 / 740 | 461 / 876 | 173 / 1207 | 525 / 1742 |
| Chinese | 2× | 220 / 440 | 241 / 473 | 157 / 1263 | 552 / 1833 |

Both renderers shaped 80,000 uncached ticking quotes per run at each
scale, with 312 whole-line Core Text calls. Stable quotes had zero layout
misses. Direct coverage was 3,600 of 3,600 sprites in both price grids.
The English control mixed 3,600 outlines with 400 bitmap sprites. The
Chinese control used 1,500 outlines.

Keep the native path for warm price grids. The small set of digits and
punctuation fits easily in the bitmap cache. Direct drawing evaluates
outlines on every repaint. At 1× the 13 px text also falls under the
16 ppem threshold where this HarfBuzz shader takes four extra samples.
The benchmark did not isolate the cost of those samples.

The table covers the build with both Draw and Paint enabled. The price
grid only exercises Draw. At 2×, native GPU medians for ticking quotes
varied from 174 to 299 µs, while direct medians ranged from 548 to
557 µs. In an earlier run before Paint was added, direct drawing had a
lower GPU p95 at 2× (1576 vs 1956 µs). That result did not repeat.
The variation in native times makes comparisons across runs unreliable.
These measurements cannot isolate the cost of adding the Paint pipeline.

## How the renderers work

### DirectWrite and D3D11

DirectWrite still resolves and shapes text. The atlas requests font data
only while building a matching glyph. An encoder copies the original
font file once per face, with the collection index and variable font
coordinates. For simulated oblique text the vertex shader uses the
face's caret slope. Explicit ClearType, simulated bold, nonlocal fonts
and requests outside an atlas lookup keep DirectWrite rasterization.

The renderer compiles the loaded library's HLSL and GPUI's shader
helpers with D3DCompile. It caches the bytecode per process and keeps
the D3D11 objects per atlas. A typed buffer expands each 8-byte record
into four signed values on fetch. The first 65,536 records hold indices,
format tags and shear. The buffer grows up to 64 MiB. Device recovery
recreates the resources. The direct batches use GPUI's normal sprite
ordering, opacity, clipping and retained layer passes.

Paint is optional even when Draw succeeds. DirectWrite identifies
COLRv0 layers and the integration adds COLRv1 paint graphs when Paint
is active. If encoding fails, the original DirectWrite renderer can
draw COLRv0 or a monochrome base outline. A pure COLRv1 glyph without
either representation can still be blank on fallback.

### wgpu and WebGPU

Cosmic Text supplies font bytes, collection indices and resolved variable
weights. Swash provides placement without rasterizing a mask. An extra
device pixel on each side accommodates differences between hinted bounds
and unhinted outlines. A fallback bitmap keeps its original position
inside those bounds. The default mode prefers grayscale while a direct
atlas is active. Explicit subpixel requests retain Swash coverage.

The [WGSL integration](../crates/gpui_renderer_wgpu/src/fast/harfbuzz_gpu/gpu.rs)
uses the [HarfBuzz GPU shader helpers](https://github.com/harfbuzz/harfbuzz/blob/15.2.0/src/hb-gpu.h)
from the same library that encodes the glyphs. It passes a base index to
the helpers so the shader works without unrestricted storage pointer
parameters. The buffer holds the packed 8-byte records. The shader
sign-extends their components on access. Each glyph has an offset and
a Draw or Paint tag. Each atlas caches up to 65,536 glyphs in at most
64 MiB of GPU storage and keeps a CPU copy for buffer growth. Device loss
resets this cache. A missing encoder, unrecognized WGSL storage interface
or insufficient storage limits leaves the bitmap path in place.

### Metal

Core Text still selects fonts, shapes lines and supplies raster bounds.
Some COLR fonts have an empty base glyph with all ink in the color layers.
For those fonts the renderer includes HarfBuzz's layer extents in the
bounds before padding and caching them. This preserves the correct
bearing and keeps the scene from discarding visible glyphs.

The Metal atlas scopes a request around its synchronous builder.
For a matching Apple glyph, the text system supplies a reference to the
encoded outline in this request. The atlas consumes the reference in
place of uploading pixels. Ordinary standalone calls to rasterize a glyph
continue to return bitmaps.

Each atlas owns its encoders and a shared Metal buffer. The key consists
of the base font id, glyph id and atlas kind. Per-size and per-phase
tile entries carry only instance metadata. Texture index `0xd0000000`
identifies both kinds of direct batches. The high bit of each stored
offset distinguishes the two formats. The Metal vertex shader checks
that bit before the fragment shader can read the blob.

- Monochrome sprites use `hb_gpu_draw` for coverage. The vertex shader
  maps device pixels into design units relative to the glyph pen. For
  synthesized italics it inverts GPUI's 12° shear in that mapping. The
  sprite keeps the slanted bounds and reuses the upright outline. A real
  italic face has its own outlines.
- Color sprites use `hb_gpu_paint`. GPUI marks color glyphs with
  `is_emoji`, including COLR glyphs such as a multicolored letter.
  The encoder attempts each glyph individually. The first encodable
  glyph triggers compilation of the Paint pipeline. The shader uses
  the default palette and the same black foreground as the native
  color path. It converts premultiplied RGBA to straight alpha before
  applying element opacity and GPUI's rounded clip stack.

HarfBuzz 15.2 cannot encode image paints, including `sbix` strikes in
Apple Color Emoji and `CBDT` images. If the glyph walk fails, the paint
cannot be encoded or the pipeline is unavailable, the native rasterizer
supplies the bitmap for that glyph. An unavailable Paint pipeline leaves
Draw enabled. The same HarfBuzz library supplies both the encoders and
the shader helpers.

The buffer grows geometrically up to 64 MiB per atlas, with at most
65,536 glyph ids. It only appends so that retained scenes and in-flight
frames keep valid references. The buffer lives as long as the atlas.
When full, new glyphs use the normal bitmap path. Missing outlines and
glyphs that would exceed their padded sprite bounds also use that path.

The monochrome shader uses direct grayscale coverage. Font smoothing,
hinting and optical sizing can differ from CoreGraphics, especially at
small sizes. The benchmark measures costs separately from visual quality.
