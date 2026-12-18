//! A single D3D11 atlas owns the encoders and the matching HLSL pipelines.
//! DirectWrite lives in another crate. A scoped, type-indexed callback lets
//! its synchronous glyph builder offer a face without extending the GPUI API.

pub(crate) mod gpu;
mod native;

use std::{borrow::Cow, cell::Cell, collections::hash_map};

use anyhow::Result;
use gpui::{
    AtlasKey, AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, DevicePixels, FontId, GlyphId,
    RenderGlyphParams, SUBPIXEL_VARIANTS_X, SUBPIXEL_VARIANTS_Y, Size, TileId, point,
};
use gpui_util::collections::FxHashMap;
use parking_lot::Mutex;
use scoped_tls::scoped_thread_local;
use windows::{
    Win32::{
        Graphics::Direct3D11::ID3D11Device,
        System::DataExchange::{AddAtomW, DeleteAtom},
    },
    core::w,
};

use crate::{directx_atlas::DirectXAtlas, fast::frame::Target};

pub(super) const TEXTURE_INDEX: u32 = 0xd000_0000;
const SCALE: i32 = 2048;
const MAX_GLYPHS: usize = 65_536;
const INDEX_BYTES: usize = MAX_GLYPHS * 8;
const MAX_BYTES: usize = 64 * 1024 * 1024;

struct Glyph {
    bytes: Vec<u8>,
    extents: [i32; 4],
}

#[derive(Clone, Copy)]
struct Entry {
    id: TileId,
    extents: [i32; 4],
}

pub(crate) struct Outlines(Mutex<Option<Store>>);

impl Outlines {
    pub(crate) fn new(device: &ID3D11Device) -> Self {
        Self(Mutex::new(Store::new(device)))
    }

    pub(crate) fn reset(&self, device: &ID3D11Device) {
        *self.0.lock() = Store::new(device);
    }
}

struct Store {
    atom: u16,
    paint_atom: u16,
    encoders: FxHashMap<FontId, native::Encoder>,
    glyphs: FxHashMap<(FontId, GlyphId, AtlasTextureKind), Entry>,
    offsets: Vec<[u32; 2]>,
    bytes: Vec<u8>,
    resources: gpu::Resources,
}

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: Each successful AddAtomW owns exactly one local reference.
        unsafe {
            if self.paint_atom != 0 {
                DeleteAtom(self.paint_atom);
            }
            DeleteAtom(self.atom);
        }
    }
}

// Also declared in gpui_platform_windows/src/fast/harfbuzz_bridge.rs.
// No raw font pointer or COM object crosses the crate boundary.
type FontReader<'a> = dyn FnMut(&mut dyn FnMut(&[u8], u32, &[(u32, f32)])) + 'a;
type Offer = fn(&RenderGlyphParams, Bounds<DevicePixels>, f32, &mut FontReader<'_>) -> bool;

impl Store {
    fn new(device: &ID3D11Device) -> Option<Self> {
        let shader = native::shader_source()?;
        let resources = gpu::Resources::new(device, &shader)
            .map_err(|err| {
                log::warn!("HarfBuzz GPU unavailable for this D3D11 device: {err:#}");
            })
            .ok()?;
        // SAFETY: The static name is nul-terminated. The local atom only
        // advertises availability for font mode selection, never a pointer.
        let atom = unsafe { AddAtomW(w!("gpui-fast.harfbuzz-gpu.d3d11.v1")) };
        if atom == 0 {
            return None;
        }
        let paint_atom = if resources.supports_paint() {
            // SAFETY: The name denotes a separate process-local capability.
            unsafe { AddAtomW(w!("gpui-fast.harfbuzz-gpu.d3d11.paint.v1")) }
        } else {
            0
        };
        Some(Self {
            atom,
            paint_atom,
            encoders: FxHashMap::default(),
            glyphs: FxHashMap::default(),
            offsets: Vec::new(),
            bytes: Vec::new(),
            resources,
        })
    }

    fn get(
        &mut self,
        params: &RenderGlyphParams,
        kind: AtlasTextureKind,
        shear: f32,
        read: &mut FontReader<'_>,
    ) -> Option<Entry> {
        let key = (params.font_id, params.glyph_id, kind);
        if let Some(entry) = self.glyphs.get(&key) {
            return Some(*entry);
        }
        let paint = kind == AtlasTextureKind::Polychrome;
        if self.offsets.len() >= MAX_GLYPHS || (paint && !self.resources.supports_paint()) {
            return None;
        }
        let encoder = match self.encoders.entry(params.font_id) {
            hash_map::Entry::Occupied(slot) => slot.into_mut(),
            hash_map::Entry::Vacant(slot) => {
                let mut encoder = None;
                read(&mut |data, index, axes| {
                    encoder = native::Encoder::new(data, index, axes);
                });
                slot.insert(encoder?)
            }
        };
        let glyph = encoder.encode(params.glyph_id.0, paint)?;
        let len = glyph.bytes.len();
        let start = INDEX_BYTES + self.bytes.len();
        if len < (if paint { 24 } else { 16 })
            || !len.is_multiple_of(8)
            || len > MAX_BYTES - start
            || glyph.extents[2] <= 0
            || glyph.extents[3] >= 0
        {
            return None;
        }
        let entry = Entry {
            id: TileId(self.offsets.len() as u32),
            extents: glyph.extents,
        };
        // Simulated faces have a separate FontId. Use the low two bits
        // of their caret slope for the Draw/Paint tag.
        let tag = (shear.to_bits() & !3) | if paint { 2 } else { 1 };
        self.offsets.push([(start / 8) as u32, tag]);
        self.bytes.extend_from_slice(&glyph.bytes);
        self.glyphs.insert(key, entry);
        Some(entry)
    }
}

struct Request {
    params: RenderGlyphParams,
    kind: AtlasTextureKind,
    tile: Cell<Option<AtlasTile>>,
}

scoped_thread_local!(static ATLAS: Outlines);
scoped_thread_local!(static REQUEST: Option<Request>);

pub(crate) fn lookup<'a>(
    atlas: &DirectXAtlas,
    key: AtlasKey,
    build: &mut dyn FnMut() -> Result<Option<(Size<DevicePixels>, Cow<'a, [u8]>)>>,
) -> Result<Option<AtlasTile>> {
    let request = match &key {
        AtlasKey::Glyph(params) if !params.subpixel_rendering => Some(Request {
            params: params.clone(),
            kind: key.texture_kind(),
            tile: Cell::new(None),
        }),
        _ => None,
    };
    let mut state = atlas.state.lock();
    REQUEST.set(&request, || {
        state.get_or_insert_with(key, &mut || {
            if request.is_none() || atlas.fast_outlines.0.lock().is_none() {
                return build();
            }
            ATLAS.set(&atlas.fast_outlines, || {
                illicit::Layer::new()
                    .offer(offer as Offer)
                    .enter(&mut *build)
            })
        })
    })
}

fn offer(
    params: &RenderGlyphParams,
    bounds: Bounds<DevicePixels>,
    shear: f32,
    read: &mut FontReader<'_>,
) -> bool {
    if !REQUEST.is_set() || !ATLAS.is_set() {
        return false;
    }
    REQUEST.with(|request| {
        let Some(req) = request else { return false };
        if req.params != *params || req.tile.get().is_some() {
            return false;
        }
        let ppem = f32::from(params.font_size) * params.scale_factor;
        if !ppem.is_finite() || ppem <= 0. || !shear.is_finite() || bounds.is_empty() {
            return false;
        }
        let Some(entry) =
            ATLAS.with(|atlas| atlas.0.lock().as_mut()?.get(params, req.kind, shear, read))
        else {
            return false;
        };
        let x = bounds.origin.x.0 as f32
            - f32::from(params.subpixel_variant.x) / f32::from(SUBPIXEL_VARIANTS_X);
        let y = bounds.origin.y.0 as f32
            - f32::from(params.subpixel_variant.y) / f32::from(SUBPIXEL_VARIANTS_Y);
        let [left, top, width, height] = entry.extents.map(|v| v as f32);
        let scale = ppem / SCALE as f32;
        let bottom = top + height;
        if (left + shear * bottom) * scale < x - 0.01
            || -top * scale < y - 0.01
            || (left + width + shear * top) * scale > x + bounds.size.width.0 as f32 + 0.01
            || -bottom * scale > y + bounds.size.height.0 as f32 + 0.01
        {
            return false;
        }
        req.tile.set(Some(AtlasTile {
            texture_id: AtlasTextureId {
                index: TEXTURE_INDEX,
                kind: req.kind,
            },
            tile_id: entry.id,
            padding: ppem.to_bits(),
            bounds: Bounds::new(
                point(
                    DevicePixels(x.to_bits() as i32),
                    DevicePixels(y.to_bits() as i32),
                ),
                bounds.size,
            ),
        }));
        true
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
    REQUEST.with(|r| {
        r.as_ref()?
            .tile
            .take()
            .filter(|t| t.bounds.size == size && t.texture_id.kind == kind)
    })
}

pub(crate) fn batch(target: &Target<'_>, id: AtlasTextureId) -> Result<Option<gpu::Binding>> {
    if id.index != TEXTURE_INDEX {
        return Ok(None);
    }
    let mut store = target.atlas.fast_outlines.0.lock();
    let Some(store) = store.as_mut() else {
        return Ok(None);
    };
    store
        .resources
        .binding(target, id.kind, &store.offsets, &store.bytes)
        .map(Some)
}
