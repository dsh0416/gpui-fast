use std::{cell::OnceCell, ops::Range, ptr};

use anyhow::{Context as _, Result};
use gpui::{AtlasTextureId, AtlasTextureKind, TileId};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLDevice, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder,
    MTLRenderPipelineState, MTLResource, MTLResourceOptions,
};

use super::{TEXTURE_INDEX, ffi};
use crate::fast::synthetic_italic;
use crate::metal_renderer::{
    InstanceBindings, MetalRenderer, SpriteInputIndex, build_pipeline_state,
};

// The upstream header, transformations, colour conversion and rounded clip
// helpers are the ones built for this exact checkout in either shader mode.
#[cfg(feature = "runtime_shaders")]
const BASE: &str = include_str!(concat!(env!("OUT_DIR"), "/stitched_shaders.metal"));
#[cfg(not(feature = "runtime_shaders"))]
const BASE: &str = concat!(
    include_str!(concat!(env!("OUT_DIR"), "/scene.h")),
    "\n",
    include_str!(concat!(env!("OUT_DIR"), "/shaders.metal")),
);

const MAX_GLYPHS: usize = 65536;
const INDEX_BYTES: usize = MAX_GLYPHS * size_of::<u32>();
const MAX_BYTES: usize = 64 * 1024 * 1024;
// Offsets are short4 indices. Reserve the high bit to keep a sprite from
// pointing a Paint decoder at a Draw blob or vice versa.
const PAINT: u32 = 1 << 31;
const _: () = assert!(MAX_BYTES / 8 < PAINT as usize);

type Pipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;

fn pipeline(device: &ProtocolObject<dyn MTLDevice>, paint: bool) -> Result<Pipeline> {
    let mut helpers = ffi::shader_source().context("missing HarfBuzz Metal shader source")?;
    let (label, vertex, fragment) = if paint {
        helpers.push_str(&ffi::paint_shader_source().context("missing HarfBuzz Paint source")?);
        helpers.push_str("\n#define FAST_GPU_PAINT\n");
        ("harfbuzz_paint", "fast_paint_vertex", "fast_paint_fragment")
    } else {
        ("harfbuzz_draw", "fast_glyph_vertex", "fast_glyph_fragment")
    };
    let source = format!(
        "{BASE}\n{helpers}\nconstant float fast_em = {}.0f;\nconstant float fast_shear = {}f;\nconstant uint fast_paint_bit = {PAINT}u;\n{}",
        ffi::SCALE,
        synthetic_italic::shear(),
        include_str!("direct.metal")
    );
    let library = device
        .newLibraryWithSource_options_error(&NSString::from_str(&source), None)
        .context("compiling HarfBuzz Metal shader")?;
    build_pipeline_state(
        device,
        &library,
        label,
        vertex,
        fragment,
        MTLPixelFormat::BGRA8Unorm,
        true,
    )
}

/// The first words are a vertex-stage lookup table. A scene can only select
/// a valid blob start, even if a caller supplies an arbitrary tile id.
/// Offsets never move or get reassigned while a retained scene can use them.
/// After reaching the cap new glyphs fall back to the ordinary bitmap atlas.
pub(super) struct Gpu {
    pipeline: Pipeline,
    paint: OnceCell<Option<Pipeline>>,
    buffer: Retained<ProtocolObject<dyn MTLBuffer>>,
    used: usize,
    count: u32,
    full: bool,
}

impl Gpu {
    pub(super) fn new(device: &ProtocolObject<dyn MTLDevice>) -> Result<Self> {
        let pipeline = pipeline(device, false)?;
        let buffer = device
            .newBufferWithLength_options(2 * INDEX_BYTES, MTLResourceOptions::StorageModeShared)
            .context("allocating glyph outlines")?;
        Ok(Self {
            pipeline,
            paint: OnceCell::new(),
            buffer,
            used: INDEX_BYTES,
            count: 0,
            full: false,
        })
    }

    pub(super) fn full(&self) -> bool {
        self.full || self.count as usize >= MAX_GLYPHS
    }

    #[cfg(test)]
    pub(super) fn capacity(&self) -> usize {
        self.buffer.length()
    }

    pub(super) fn append(&mut self, kind: AtlasTextureKind, bytes: &[u8]) -> Option<TileId> {
        let end = self.used.checked_add(bytes.len())?;
        if end > MAX_BYTES || self.full() {
            self.full = true;
            return None;
        }
        let mut offset = (self.used / 8) as u32;
        if kind == AtlasTextureKind::Polychrome {
            // Compile Paint only on the first encodable color glyph. A
            // bitmap-only emoji font never needs this pipeline.
            self.paint
                .get_or_init(|| {
                    pipeline(&self.buffer.device(), true)
                        .inspect_err(|err| {
                            log::warn!("HarfBuzz Paint disabled for this atlas: {err:#}")
                        })
                        .ok()
                })
                .as_ref()?;
            offset |= PAINT;
        }
        if end > self.buffer.length() {
            let Some(grown) = self.buffer.device().newBufferWithLength_options(
                end.next_power_of_two(),
                MTLResourceOptions::StorageModeShared,
            ) else {
                self.full = true;
                return None;
            };
            // SAFETY: Both buffers are shared, distinct, and at least used
            // bytes long. No GPU command ever writes to these buffers. Prior
            // command buffers retain the old allocation until completion.
            unsafe {
                ptr::copy_nonoverlapping(
                    self.buffer.contents().as_ptr().cast::<u8>(),
                    grown.contents().as_ptr().cast::<u8>(),
                    self.used,
                );
            }
            self.buffer = grown;
        }
        let id = TileId(self.count);
        let ptr = self.buffer.contents().as_ptr().cast::<u8>();
        // SAFETY: The capacity checks above cover both disjoint writes. Only
        // the new id can address the new tail. In-flight draws use earlier ids.
        unsafe {
            ptr.add(self.used)
                .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
            ptr.cast::<u32>().add(self.count as usize).write(offset);
        }
        self.used = end;
        self.count += 1;
        Some(id)
    }
}

pub(crate) fn draw(
    renderer: &MetalRenderer,
    texture: AtlasTextureId,
    kind: AtlasTextureKind,
    sprites: &Range<usize>,
    bindings: &InstanceBindings,
    encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
) -> bool {
    if texture.index != TEXTURE_INDEX {
        return false;
    }
    if texture.kind != kind {
        return true;
    }
    let Some(store) = &renderer.sprite_atlas.fast_outlines.0 else {
        return true;
    };
    let store = store.lock();
    let gpu = &store.gpu;
    let (instances, pipeline) = match kind {
        AtlasTextureKind::Monochrome => (&bindings.monochrome_sprites, &gpu.pipeline),
        AtlasTextureKind::Polychrome => {
            let Some(Some(paint)) = gpu.paint.get() else {
                return true;
            };
            (&bindings.polychrome_sprites, paint)
        }
        AtlasTextureKind::Subpixel => return true,
    };
    encoder.setRenderPipelineState(pipeline);
    // SAFETY: The scene owns this instance range, the slots match direct.metal,
    // the count is copied immediately, and Metal retains both buffers.
    unsafe {
        encoder.setVertexBuffer_offset_atIndex(
            Some(&instances.buffer),
            instances.offset,
            SpriteInputIndex::Sprites as usize,
        );
        encoder.setVertexBuffer_offset_atIndex(Some(&gpu.buffer), 0, 3);
        encoder.setVertexBytes_length_atIndex(
            ptr::NonNull::from(&gpu.count).cast(),
            size_of::<u32>(),
            4,
        );
        encoder.setFragmentBuffer_offset_atIndex(Some(&gpu.buffer), 0, 2);
        encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
            MTLPrimitiveType::TriangleStrip,
            0,
            4,
            sprites.len(),
            sprites.start,
        );
    }
    true
}
