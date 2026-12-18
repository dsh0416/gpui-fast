//! Direct outline and paint rendering for CosmicText on storage-buffer wgpu.
//! Only a synchronous request from a compatible atlas may consume an encoded
//! tile. Canvas fonts, standalone rasterization, LCD and WebGL keep bitmaps.

#[cfg(not(target_family = "wasm"))]
#[path = "native.rs"]
mod backend;
#[cfg(target_family = "wasm")]
#[path = "web.rs"]
mod backend;
pub(crate) mod cosmic;
mod gpu;
#[cfg(all(test, not(target_family = "wasm")))]
mod tests;

use std::{
    cell::Cell,
    sync::atomic::{AtomicUsize, Ordering},
};

use anyhow::Result;
use gpui::{
    AtlasKey, AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, DevicePixels, FontId, GlyphId,
    RenderGlyphParams, Size, TileId, point,
};
use gpui_util::collections::FxHashMap;
use parking_lot::Mutex;
use scoped_tls::scoped_thread_local;

use super::frame::FrameTarget;

const TEXTURE_INDEX: u32 = 0xd000_0000;
const SCALE: i32 = 2048;
const MAX_GLYPHS: usize = 65_536;
const INDEX_BYTES: usize = MAX_GLYPHS * 8;
const MAX_BYTES: usize = 64 * 1024 * 1024;

// The rendering preference is requested before the atlas lookup. The atlas
// itself always checks its own capabilities, including for nested builders.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

fn available() -> bool {
    ACTIVE.load(Ordering::Relaxed) > 0
}

struct Source<'a> {
    base: FontId,
    data: &'a [u8],
    index: u32,
    variations: Vec<(u32, f32)>,
    shear: f32,
}

struct Glyph {
    bytes: Vec<u8>,
    extents: [i32; 4],
}

pub(crate) struct Outlines(Mutex<Option<Store>>);

struct Store {
    encoders: FxHashMap<FontId, backend::Encoder>,
    glyphs: FxHashMap<(FontId, GlyphId, AtlasTextureKind), Entry>,
    // Each entry points into the immutable, append-only payload. Keep the
    // source bytes to rebuild a larger GPU buffer without a GPU readback.
    offsets: Vec<[u32; 2]>,
    bytes: Vec<u8>,
    capacity: usize,
    shader: String,
    resources: Option<gpu::Resources>,
}

impl Drop for Store {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy)]
struct Entry {
    id: TileId,
    extents: [i32; 4],
}

impl Outlines {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        Self(Mutex::new(Store::new(device)))
    }

    pub(crate) fn reset(&self, device: &wgpu::Device) {
        *self.0.lock() = Store::new(device);
    }
}

impl Store {
    fn new(device: &wgpu::Device) -> Option<Self> {
        let limits = device.limits();
        let capacity = MAX_BYTES
            .min(limits.max_storage_buffer_binding_size as usize)
            .min(limits.max_buffer_size.min(MAX_BYTES as u64) as usize);
        // GPUI requests WebGL2 limits for texture-backed instance data.
        if limits.max_storage_buffers_per_shader_stage < 2 || capacity <= INDEX_BYTES {
            return None;
        }
        let shader = gpu::shader_source()?;
        ACTIVE.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            encoders: FxHashMap::default(),
            glyphs: FxHashMap::default(),
            offsets: Vec::new(),
            bytes: Vec::new(),
            capacity,
            shader,
            resources: None,
        })
    }

    fn get(
        &mut self,
        source: &Source<'_>,
        glyph: GlyphId,
        kind: AtlasTextureKind,
    ) -> Option<Entry> {
        let key = (source.base, glyph, kind);
        if let Some(entry) = self.glyphs.get(&key) {
            return Some(*entry);
        }
        if self.offsets.len() == MAX_GLYPHS {
            return None;
        }
        let encoder =
            match self.encoders.entry(source.base) {
                std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
                std::collections::hash_map::Entry::Vacant(slot) => slot.insert(
                    backend::Encoder::new(source.data, source.index, &source.variations)?,
                ),
            };
        let paint = kind == AtlasTextureKind::Polychrome;
        let data = encoder.encode(glyph.0, paint)?;
        let len = data.bytes.len();
        let start = INDEX_BYTES + self.bytes.len();
        if len < (if paint { 24 } else { 16 })
            || !len.is_multiple_of(8)
            || len > self.capacity - start
            || data.extents[2] <= 0
            || data.extents[3] >= 0
        {
            return None;
        }
        let entry = Entry {
            id: TileId(self.offsets.len() as u32),
            extents: data.extents,
        };
        self.offsets
            .push([(start / 8) as u32, if paint { 2 } else { 1 }]);
        self.bytes.extend_from_slice(&data.bytes);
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

pub(crate) fn lookup(
    atlas: &Outlines,
    key: AtlasKey,
    lookup: impl FnOnce(AtlasKey) -> Result<Option<AtlasTile>>,
) -> Result<Option<AtlasTile>> {
    let request = match &key {
        AtlasKey::Glyph(params) if !params.subpixel_rendering && available() => Some(Request {
            params: params.clone(),
            kind: key.texture_kind(),
            tile: Cell::new(None),
        }),
        _ => None,
    };
    ATLAS.set(atlas, || REQUEST.set(&request, || lookup(key)))
}

fn offer<'a>(
    params: &RenderGlyphParams,
    bounds: Bounds<DevicePixels>,
    source: impl FnOnce() -> Option<Source<'a>>,
) -> Option<(Size<DevicePixels>, Vec<u8>)> {
    if !REQUEST.is_set() {
        return None;
    }
    REQUEST.with(|r| {
        let r = r.as_ref()?;
        if r.params != *params || r.tile.get().is_some() {
            return None;
        }
        let ppem = f32::from(params.font_size) * params.scale_factor;
        if !ppem.is_finite() || ppem <= 0. || bounds.size.width.0 <= 0 || bounds.size.height.0 <= 0
        {
            return None;
        }
        let source = source()?;
        let entry = ATLAS.with(|atlas| {
            atlas
                .0
                .lock()
                .as_mut()?
                .get(&source, params.glyph_id, r.kind)
        })?;
        let [x, y] = cosmic::origin(params, bounds);
        let [left, top, width, height] = entry.extents.map(|v| v as f32);
        let scale = ppem / SCALE as f32;
        let bottom = top + height;
        // Placement is hinted and HarfBuzz geometry is unhinted. Keep the
        // bitmap when the outline would be cut off by the sprite.
        if (left + source.shear * bottom) * scale < x - 0.01
            || -top * scale < y - 0.01
            || (left + width + source.shear * top) * scale > x + bounds.size.width.0 as f32 + 0.01
            || -bottom * scale > y + bounds.size.height.0 as f32 + 0.01
        {
            return None;
        }
        r.tile.set(Some(AtlasTile {
            texture_id: AtlasTextureId {
                index: TEXTURE_INDEX,
                kind: r.kind,
            },
            tile_id: entry.id,
            padding: (if source.shear != 0. { -ppem } else { ppem }).to_bits(),
            bounds: Bounds::new(
                point(
                    DevicePixels(x.to_bits() as i32),
                    DevicePixels(y.to_bits() as i32),
                ),
                bounds.size,
            ),
        }));
        Some((bounds.size, Vec::new()))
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

pub(crate) fn batch(
    target: &FrameTarget<'_>,
    id: AtlasTextureId,
    kind: AtlasTextureKind,
) -> Option<(wgpu::RenderPipeline, wgpu::BindGroup)> {
    if id.index != TEXTURE_INDEX || id.kind != kind {
        return None;
    }
    let mut lock = target.atlas.fast_outlines.0.lock();
    let store = lock.as_mut()?;
    let resources = store
        .resources
        .get_or_insert_with(|| gpu::Resources::new(target, &store.shader));
    if !resources.matches(target) {
        *resources = gpu::Resources::new(target, &store.shader);
    }
    Some(resources.binding(target, kind, &store.offsets, &store.bytes, store.capacity))
}
