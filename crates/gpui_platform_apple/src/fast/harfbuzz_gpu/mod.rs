//! Direct glyph rendering for macOS. Sprites with our reserved texture id
//! carry Draw or Paint instances. They go through normal scene batching,
//! transforms, retained replay and clipping, without allocating a bitmap.
//!
//! Only the matched Apple text system and Metal atlas opt in. GPUI's atlas
//! builder is synchronous and already runs under the atlas lock. Scope the
//! request to that call so the text system can supply the actual font and
//! bearings without a public trait change or a global FontId registry.

mod ffi;
mod metal;
#[cfg(test)]
mod tests;

use std::cell::Cell;

use anyhow::Result;
use font_kit::font::Font;
use gpui::{
    AtlasKey, AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, DevicePixels, FontId, GlyphId,
    RenderGlyphParams, SUBPIXEL_VARIANTS_X, SUBPIXEL_VARIANTS_Y, Size, TileId, point,
};
use gpui_util::collections::FxHashMap;
use objc2::runtime::ProtocolObject;
use objc2_metal::MTLDevice;
use parking_lot::Mutex;
use scoped_tls::scoped_thread_local;

use super::synthetic_italic::{self, Italics};
pub(crate) use metal::draw;

// Below the dynamic texture and layer ranges (0xe... and 0xf...).
const TEXTURE_INDEX: u32 = 0xd000_0000;

pub(crate) struct Outlines(Option<Mutex<Store>>);

struct Store {
    gpu: metal::Gpu,
    encoders: FxHashMap<FontId, ffi::Encoder>,
    outlines: FxHashMap<(FontId, GlyphId, AtlasTextureKind), Outline>,
}

#[derive(Clone, Copy)]
struct Outline {
    id: TileId,
    extents: [i32; 4],
}

impl Outlines {
    pub(crate) fn new(device: &ProtocolObject<dyn MTLDevice>) -> Self {
        match metal::Gpu::new(device) {
            Ok(gpu) => Self(Some(Mutex::new(Store {
                gpu,
                encoders: FxHashMap::default(),
                outlines: FxHashMap::default(),
            }))),
            Err(err) => {
                log::warn!("HarfBuzz GPU disabled for this atlas: {err:#}");
                Self(None)
            }
        }
    }
}

impl Store {
    fn get(
        &mut self,
        base: FontId,
        glyph_id: GlyphId,
        kind: AtlasTextureKind,
        fonts: &[Font],
    ) -> Option<Outline> {
        let key = (base, glyph_id, kind);
        if let Some(outline) = self.outlines.get(&key) {
            return Some(*outline);
        }
        if self.gpu.full() {
            return None;
        }
        let encoder = match self.encoders.entry(base) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let font = fonts.get(base.0)?.native_font();
                entry.insert(ffi::Encoder::new(&font)?)
            }
        };
        let glyph = match kind {
            AtlasTextureKind::Monochrome => encoder.encode(glyph_id.0)?,
            AtlasTextureKind::Polychrome => encoder.paint(glyph_id.0)?,
            AtlasTextureKind::Subpixel => return None,
        };
        let id = self.gpu.append(kind, &glyph.bytes)?;
        let outline = Outline {
            id,
            extents: glyph.extents,
        };
        self.outlines.insert(key, outline);
        Some(outline)
    }
}

struct Request {
    params: RenderGlyphParams,
    kind: AtlasTextureKind,
    tile: Cell<Option<AtlasTile>>,
}

scoped_thread_local!(static ATLAS: Mutex<Store>);
scoped_thread_local!(static REQUEST: Option<Request>);

/// Expand the native box before GPUI caches the bearing and decides whether
/// the glyph is visible. The caller adds the usual one-pixel AA margin.
pub(crate) fn color_bounds(
    params: &RenderGlyphParams,
    font: &Font,
    native: Bounds<DevicePixels>,
) -> Bounds<DevicePixels> {
    if !params.is_emoji {
        return native;
    }
    let Some(extents) = ffi::color_extents(&font.native_font(), params.glyph_id.0) else {
        return native;
    };
    let [left, top, width, height] = extents.map(|v| v as f32);
    let scale = f32::from(params.font_size) * params.scale_factor / ffi::SCALE as f32;
    let edges = [left, -top, left + width, -top - height].map(|v| v * scale);
    if !edges.iter().all(|v| v.abs() < i32::MAX as f32 / 4.) || scale <= 0. {
        return native;
    }
    let [x0, y0, x1, y1] = edges;
    let color = Bounds::from_corners(
        point(
            DevicePixels(x0.floor() as i32),
            DevicePixels(y0.floor() as i32),
        ),
        point(
            DevicePixels(x1.ceil() as i32),
            DevicePixels(y1.ceil() as i32),
        ),
    );
    if native.size.width.0 == 0 || native.size.height.0 == 0 {
        color
    } else {
        native.union(&color)
    }
}

pub(crate) fn lookup(
    outlines: &Outlines,
    key: AtlasKey,
    lookup: impl FnOnce(AtlasKey) -> Result<Option<AtlasTile>>,
) -> Result<Option<AtlasTile>> {
    if let (Some(store), AtlasKey::Glyph(params)) = (&outlines.0, &key)
        && !params.subpixel_rendering
    {
        let request = Some(Request {
            params: params.clone(),
            kind: key.texture_kind(),
            tile: Cell::new(None),
        });
        return ATLAS.set(store, || REQUEST.set(&request, || lookup(key)));
    }
    // A builder can populate a different atlas. Mask the outer request
    // even when the inner atlas only wants pixels.
    REQUEST.set(&None, || lookup(key))
}

/// A successful handoff leaves the tile in the matching request. The empty
/// vector travels only as far as take_tile. Unpaired bitmap callers and any
/// failure to encode or allocate run CoreGraphics as usual.
pub(crate) fn outline(
    params: &RenderGlyphParams,
    bounds: Bounds<DevicePixels>,
    fonts: &[Font],
    italics: &Italics,
) -> Option<(Size<DevicePixels>, Vec<u8>)> {
    if !REQUEST.is_set() {
        return None;
    }
    REQUEST.with(|request| {
        let request = request.as_ref()?;
        if request.params != *params || request.tile.get().is_some() {
            return None;
        }
        let ppem = f32::from(params.font_size) * params.scale_factor;
        if !ppem.is_finite() || ppem <= 0. || bounds.size.width.0 <= 0 || bounds.size.height.0 <= 0
        {
            return None;
        }
        let base = italics.base(params.font_id);
        let synthetic = base != params.font_id;
        let outline =
            ATLAS.with(|store| store.lock().get(base, params.glyph_id, request.kind, fonts))?;
        let mut size = bounds.size;
        size.width.0 += i32::from(params.subpixel_variant.x > 0);
        size.height.0 += i32::from(params.subpixel_variant.y > 0);

        // The sprite origin already includes CoreText's integer bearing. Map
        // its upper left back to the glyph pen, retaining the fractional phase.
        let x = bounds.origin.x.0 as f32
            - params.subpixel_variant.x as f32 / SUBPIXEL_VARIANTS_X as f32;
        let y = bounds.origin.y.0 as f32
            - params.subpixel_variant.y as f32 / SUBPIXEL_VARIANTS_Y as f32;
        let [left, top, width, height] = outline.extents.map(|v| v as f32);
        let scale = ppem / ffi::SCALE as f32;
        // Synthetic italics use the upright blob. In y-up font coordinates
        // the box leans right at the top, left below the baseline.
        let shear = if synthetic {
            synthetic_italic::shear()
        } else {
            0.
        };
        let bottom = top + height;
        // A different optical instance or native font transform can put the
        // outline outside the padded quad. Never clip it to make it fit.
        if (left + shear * bottom) * scale < x
            || -top * scale < y
            || (left + width + shear * top) * scale > x + size.width.0 as f32
            || -bottom * scale > y + size.height.0 as f32
        {
            return None;
        }
        let tile = AtlasTile {
            texture_id: AtlasTextureId {
                index: TEXTURE_INDEX,
                kind: request.kind,
            },
            tile_id: outline.id,
            // These three words have no texture coordinates to address on
            // this path. direct.metal uses the sign bit to select shear.
            padding: (if synthetic { -ppem } else { ppem }).to_bits(),
            bounds: Bounds::new(
                point(
                    DevicePixels(x.to_bits() as i32),
                    DevicePixels(y.to_bits() as i32),
                ),
                size,
            ),
        };
        request.tile.set(Some(tile));
        Some((size, Vec::new()))
    })
}

pub(crate) fn take_tile(
    kind: AtlasTextureKind,
    size: Size<DevicePixels>,
    bytes: &[u8],
) -> Option<AtlasTile> {
    if !bytes.is_empty() || !REQUEST.is_set() {
        return None;
    }
    REQUEST.with(|request| {
        request
            .as_ref()?
            .tile
            .take()
            .filter(|tile| tile.texture_id.kind == kind && tile.bounds.size == size)
    })
}
