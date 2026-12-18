//! The renderer offers a typed callback only inside a D3D11 glyph builder.
//! Keep this signature in sync with gpui_renderer_d3d11's fast/harfbuzz_gpu.
//! The callback borrows the font file synchronously, only on an encoder miss.

use gpui::{Bounds, DevicePixels, RenderGlyphParams};
use windows::{
    Win32::{Graphics::DirectWrite::IDWriteFontFace3, System::DataExchange::FindAtomW},
    core::w,
};

type FontReader<'a> = dyn FnMut(&mut dyn FnMut(&[u8], u32, &[(u32, f32)])) + 'a;
type Offer = fn(&RenderGlyphParams, Bounds<DevicePixels>, f32, &mut FontReader<'_>) -> bool;

// D3D11 holds a process-local atom for the lifetime of each compatible atlas.
// Mode selection happens before the builder runs, even without a window.
pub(crate) fn available() -> bool {
    // SAFETY: This is a static nul-terminated string. No ownership is acquired.
    unsafe { FindAtomW(w!("gpui-fast.harfbuzz-gpu.d3d11.v1")) != 0 }
}

pub(crate) fn paint_available() -> bool {
    // SAFETY: As above. Paint compilation can fail independently of Draw.
    unsafe { FindAtomW(w!("gpui-fast.harfbuzz-gpu.d3d11.paint.v1")) != 0 }
}

pub(crate) fn offer(
    face: &IDWriteFontFace3,
    params: &RenderGlyphParams,
    bounds: Bounds<DevicePixels>,
    shear: f32,
) -> bool {
    let Ok(offer) = illicit::get::<Offer>() else {
        return false;
    };
    offer(params, bounds, shear, &mut |consume| {
        super::harfbuzz_gpu::with_bytes(face, |data, index, axes| {
            consume(data, index, axes);
            Some(())
        });
    })
}
