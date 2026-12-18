//! D3D11 shaders and append-only glyph storage. The ordinary sprite pipeline
//! supplies the instance buffer, depth and blend states, and batch uniforms.

use std::sync::OnceLock;

use anyhow::{Context as _, Result, ensure};
use gpui::AtlasTextureKind;
use windows::Win32::Graphics::{
    Direct3D::{
        D3D_FEATURE_LEVEL_11_0, D3D_SRV_DIMENSION_BUFFER,
        Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile},
        ID3DBlob,
    },
    Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_BUFFER_DESC, D3D11_BUFFER_SRV,
        D3D11_BUFFER_SRV_1, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
        D3D11_USAGE_DEFAULT, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
        ID3D11ShaderResourceView, ID3D11VertexShader,
    },
    Dxgi::Common::DXGI_FORMAT_R16G16B16A16_SINT,
};
use windows_core::{PCSTR, s};

use super::{INDEX_BYTES, MAX_GLYPHS, SCALE};
use crate::fast::frame::Target;

const BASE: &str = include_str!(concat!(env!("OUT_DIR"), "/rounded_clip_shaders.hlsl"));
const DIRECT: &str = include_str!("direct.hlsl");

// The process loads one HarfBuzz DLL pair. DXBC is independent of the
// device, so opening another window or recovering a device can reuse it.
type Bytecode = OnceLock<Result<(ID3DBlob, ID3DBlob)>>;

pub(super) struct Resources {
    draw: Shaders,
    paint: Option<Shaders>,
    buffer: Buffer,
}

#[derive(Clone)]
pub(crate) struct Shaders {
    pub(crate) vertex: ID3D11VertexShader,
    pub(crate) fragment: ID3D11PixelShader,
}

pub(crate) struct Binding {
    pub(crate) shaders: Shaders,
    pub(crate) view: ID3D11ShaderResourceView,
}

impl Resources {
    pub(super) fn new(device: &ID3D11Device, shader: &str) -> Result<Self> {
        // SAFETY: GetFeatureLevel only reads the device's capabilities.
        ensure!(
            unsafe { device.GetFeatureLevel() }.0 >= D3D_FEATURE_LEVEL_11_0.0,
            "HarfBuzz GPU requires Shader Model 5.0"
        );
        // FXC cannot evaluate fwidth inside the paint interpreter's variable
        // loop. Reuse the reciprocal derivatives already passed to the layer
        // helper. This preserves HarfBuzz's extra samples below 16 ppem.
        let hb = shader.replace(
            "float ppem = hb_gpu_ppem (renderCoord, glyphLoc_);",
            "float2 glyphScale = _hb_gpu_decode_glyph(renderCoord, glyphLoc_).scale;
             float ppem = min(glyphScale.x, glyphScale.y) * min(pixelsPerEm.x, pixelsPerEm.y);",
        );
        let source = format!(
            "{BASE}\nBuffer<int4> hb_gpu_atlas : register(t0);\n\
             static const float FAST_EM = {SCALE}.0;\n\
             static const uint FAST_MAX_IDS = {MAX_GLYPHS}u;\n{hb}\n{DIRECT}"
        );
        static DRAW: Bytecode = OnceLock::new();
        static PAINT: Bytecode = OnceLock::new();
        let draw = Shaders::new(
            device,
            &DRAW,
            &source,
            s!("fast_draw_vertex"),
            s!("fast_draw_fragment"),
        )?;
        let paint = match Shaders::new(
            device,
            &PAINT,
            &source,
            s!("fast_paint_vertex"),
            s!("fast_paint_fragment"),
        ) {
            Ok(shaders) => Some(shaders),
            Err(error) => {
                log::warn!("Using bitmap color glyphs after HarfBuzz Paint failed: {error:#}");
                None
            }
        };
        Ok(Self {
            draw,
            paint,
            buffer: Buffer::new(device, INDEX_BYTES * 2)?,
        })
    }

    pub(super) fn supports_paint(&self) -> bool {
        self.paint.is_some()
    }

    pub(super) fn binding(
        &mut self,
        target: &Target<'_>,
        kind: AtlasTextureKind,
        offsets: &[[u32; 2]],
        bytes: &[u8],
    ) -> Result<Binding> {
        let shaders = match kind {
            AtlasTextureKind::Monochrome => &self.draw,
            AtlasTextureKind::Polychrome => self.paint.as_ref().context("missing Paint shader")?,
            AtlasTextureKind::Subpixel => anyhow::bail!("LCD glyphs require a bitmap"),
        };
        let required = INDEX_BYTES + bytes.len();
        if required > self.buffer.capacity {
            self.buffer = Buffer::new(target.device, required.next_power_of_two())?;
        }
        let buffer = &mut self.buffer;
        if offsets.len() > buffer.ids {
            // A new buffer needs the complete table and payload. Subsequent
            // updates only append, preserving offsets held by older scenes.
            ensure!(offsets.len() <= MAX_GLYPHS, "too many direct glyphs");
            let new_ids = &offsets[buffer.ids..];
            // SAFETY: Pairs of u32 have no padding. Windows is little-endian.
            let entries = unsafe {
                std::slice::from_raw_parts(new_ids.as_ptr().cast(), std::mem::size_of_val(new_ids))
            };
            let context = target.device_context;
            if buffer.ids == 0 {
                // Unassigned ids must decode as invalid, including after a
                // device reset with retained sprites from the old atlas.
                static EMPTY: [u8; INDEX_BYTES] = [0; INDEX_BYTES];
                buffer.write(context, entries.len(), &EMPTY[entries.len()..])?;
            }
            buffer.write(context, buffer.ids * 8, entries)?;
            buffer.write(context, INDEX_BYTES + buffer.bytes, &bytes[buffer.bytes..])?;
            buffer.ids = offsets.len();
            buffer.bytes = bytes.len();
        }
        Ok(Binding {
            shaders: shaders.clone(),
            view: buffer.view.clone(),
        })
    }
}

impl Shaders {
    fn new(
        device: &ID3D11Device,
        cache: &Bytecode,
        source: &str,
        vs: PCSTR,
        ps: PCSTR,
    ) -> Result<Self> {
        let (vs, ps) = cache
            .get_or_init(|| {
                Ok((
                    compile(source, vs, s!("vs_5_0"))?,
                    compile(source, ps, s!("ps_5_0"))?,
                ))
            })
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error:#}"))?;
        let (mut vertex, mut fragment) = (None, None);
        // SAFETY: DXBC is read synchronously from the corresponding FXC blobs.
        unsafe {
            device.CreateVertexShader(blob_bytes(vs), None, Some(&mut vertex))?;
            device.CreatePixelShader(blob_bytes(ps), None, Some(&mut fragment))?;
        }
        Ok(Self {
            vertex: vertex.context("creating HarfBuzz vertex shader")?,
            fragment: fragment.context("creating HarfBuzz pixel shader")?,
        })
    }
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: Both the bytecode and diagnostics returned by D3DCompile have
    // a contiguous buffer owned by the blob for its entire lifetime.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

fn compile(source: &str, entry: PCSTR, profile: PCSTR) -> Result<ID3DBlob> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: The source lives through compilation. All names are static
    // null-terminated strings and both output pointers refer to local slots.
    let result = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            s!("gpui_harfbuzz.hlsl"),
            None,
            None,
            entry,
            profile,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    result.with_context(|| {
        let message = errors.as_ref().map(blob_bytes).unwrap_or_default();
        format!(
            "compiling HarfBuzz HLSL: {}",
            String::from_utf8_lossy(message)
        )
    })?;
    code.context("D3DCompile produced no bytecode")
}

struct Buffer {
    storage: ID3D11Buffer,
    view: ID3D11ShaderResourceView,
    capacity: usize,
    ids: usize,
    bytes: usize,
}

impl Buffer {
    fn new(device: &ID3D11Device, capacity: usize) -> Result<Self> {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: capacity.try_into()?,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let srv = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R16G16B16A16_SINT,
            ViewDimension: D3D_SRV_DIMENSION_BUFFER,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D11_BUFFER_SRV {
                    Anonymous2: D3D11_BUFFER_SRV_1 {
                        NumElements: desc.ByteWidth / 8,
                    },
                    ..Default::default()
                },
            },
        };
        let (mut storage, mut view) = (None, None);
        // SAFETY: The typed view spans exactly the buffer's eight-byte texels.
        unsafe { device.CreateBuffer(&desc, None, Some(&mut storage))? };
        let storage = storage.context("allocating HarfBuzz buffer")?;
        unsafe { device.CreateShaderResourceView(&storage, Some(&srv), Some(&mut view))? };
        Ok(Self {
            storage,
            view: view.context("creating HarfBuzz buffer view")?,
            capacity,
            ids: 0,
            bytes: 0,
        })
    }

    fn write(&self, context: &ID3D11DeviceContext, offset: usize, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(data.len())
            .context("glyph data overflow")?;
        ensure!(end <= self.capacity, "glyph data exceeds the D3D11 buffer");
        let region = D3D11_BOX {
            left: offset as u32,
            right: end as u32,
            top: 0,
            bottom: 1,
            front: 0,
            back: 1,
        };
        // SAFETY: Buffer boxes use byte coordinates and UpdateSubresource
        // consumes the source bytes before returning to the caller.
        unsafe {
            context.UpdateSubresource(&self.storage, 0, Some(&region), data.as_ptr().cast(), 0, 0);
        }
        Ok(())
    }
}
