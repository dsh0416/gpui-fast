use super::{INDEX_BYTES, MAX_GLYPHS, SCALE, backend};
use crate::{
    fast::{frame::FrameTarget, rounded_clip, synthetic_italic::SKEW},
    wgpu_renderer::DEPTH_FORMAT,
};
use gpui::AtlasTextureKind;

const BASE: &str = concat!(
    include_str!("../../shaders.wgsl"),
    include_str!("../../shaders_storage.wgsl")
);

/// WebGPU implementations without unrestricted pointer parameters cannot
/// forward a storage pointer through every helper. Pass a base index instead,
/// keeping the original packed short4 data and sign-extending only on fetch.
pub(super) fn shader_source() -> Option<String> {
    let source = backend::shader_source()?;
    const PTR: &str = "hb_gpu_atlas: ptr<storage, array<vec4<i32>>, read>";
    const FETCH: &str = "(*hb_gpu_atlas)[offset]";
    if !source.contains(PTR) || !source.contains(FETCH) {
        log::warn!("Unrecognized HarfBuzz WGSL storage interface, using bitmap glyphs");
        return None;
    }
    let hb = source
        .replace(PTR, "hb_gpu_atlas: u32")
        .replace(FETCH, "fast_short4(hb_gpu_atlas + u32(offset))");
    let gpui = rounded_clip::shader(BASE);
    let shader = include_str!("direct.wgsl");
    Some(format!(
        "{gpui}\nconst FAST_EM = {SCALE}.0;\nconst FAST_MAX_IDS = {MAX_GLYPHS}u;\nconst FAST_SHEAR = {SKEW};\n{hb}\n{shader}"
    ))
}

pub(super) struct Resources {
    // Changed when GPUI recreates the device, format or pipeline layout.
    parent: wgpu::RenderPipeline,
    draw: wgpu::RenderPipeline,
    paint: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    buffer: Option<Buffer>,
}

struct Buffer {
    storage: wgpu::Buffer,
    group: wgpu::BindGroup,
    ids: usize,
    bytes: usize,
}

impl Resources {
    pub(super) fn new(target: &FrameTarget<'_>, shader: &str) -> Self {
        let device = target.device;
        let bindings = target.bind_group_layouts;
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("HarfBuzz glyph data"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("HarfBuzz GPU"),
            source: wgpu::ShaderSource::Wgsl(shader.into()),
        });
        let mut layouts = vec![
            Some(&bindings.globals),
            Some(&bindings.instances),
            Some(&layout),
        ];
        rounded_clip::pipeline_layouts(&mut layouts, bindings);
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("HarfBuzz GPU"),
            bind_group_layouts: &layouts,
            immediate_size: 0,
        });
        let blend = if target.premultiplied_alpha {
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING
        } else {
            wgpu::BlendState::ALPHA_BLENDING
        };
        let pipeline = |vs, fs| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(fs),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some(vs),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(fs),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: target.format,
                        blend: Some(blend),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: DEPTH_FORMAT,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(wgpu::CompareFunction::Greater),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        Self {
            parent: target.pipelines.mono_sprites.clone(),
            draw: pipeline("vs_fast_draw", "fs_fast_draw"),
            paint: pipeline("vs_fast_paint", "fs_fast_paint"),
            layout,
            buffer: None,
        }
    }

    pub(super) fn matches(&self, target: &FrameTarget<'_>) -> bool {
        self.parent == target.pipelines.mono_sprites
    }

    pub(super) fn binding(
        &mut self,
        target: &FrameTarget<'_>,
        kind: AtlasTextureKind,
        offsets: &[[u32; 2]],
        bytes: &[u8],
        capacity: usize,
    ) -> (wgpu::RenderPipeline, wgpu::BindGroup) {
        let required = INDEX_BYTES + bytes.len();
        if self
            .buffer
            .as_ref()
            .is_none_or(|b| b.storage.size() < required as u64)
        {
            let storage = target.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("HarfBuzz glyph data"),
                size: required.next_power_of_two().min(capacity) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let group = target.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("HarfBuzz glyph data"),
                layout: &self.layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: storage.as_entire_binding(),
                }],
            });
            self.buffer = Some(Buffer {
                storage,
                group,
                ids: 0,
                bytes: 0,
            });
        }
        let b = self.buffer.as_mut().unwrap();
        if offsets.len() > b.ids {
            target.queue.write_buffer(
                &b.storage,
                (8 * b.ids) as u64,
                bytemuck::cast_slice(&offsets[b.ids..]),
            );
            target.queue.write_buffer(
                &b.storage,
                (INDEX_BYTES + b.bytes) as u64,
                &bytes[b.bytes..],
            );
            b.ids = offsets.len();
            b.bytes = bytes.len();
        }
        let pipeline = if kind == AtlasTextureKind::Polychrome {
            &self.paint
        } else {
            &self.draw
        };
        (pipeline.clone(), b.group.clone())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn portable_wgsl_validates_with_webgpu_capabilities() {
        let source = super::shader_source().unwrap();
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|e| panic!("{}", e.emit_to_string(&source)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap_or_else(|e| panic!("{}", e.emit_to_string(&source)));
    }
}
