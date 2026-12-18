//! Synchronous half of web/harfbuzz-gpu.mjs. Loading the optional module is
//! the page's job, before GPUI creates a WebGPU atlas.

use std::cell::RefCell;
use std::sync::{Arc, Weak};

use gpui_util::collections::FxHashMap;
use js_sys::wasm_bindgen::{JsCast, JsValue};
use js_sys::{Function, Reflect, Uint8Array};

use super::{Glyph, SCALE};

fn bridge() -> Option<JsValue> {
    Reflect::get(&js_sys::global(), &"gpuiHarfBuzzGpu".into())
        .ok()
        .filter(|value| value.is_object())
}

pub(super) fn shader_source() -> Option<String> {
    Reflect::get(&bridge()?, &"shaderSource".into())
        .ok()?
        .as_string()
        .filter(|source| !source.is_empty())
}

// A shared-memory build can move a Rust handle between workers. Keep the
// JS functions on the creating worker and use the bitmap fallback elsewhere.
// A weak reference prevents key reuse until that worker retires the face.
thread_local! {
    static FACES: RefCell<FxHashMap<usize, Face>> = RefCell::default();
}

struct Face {
    owner: Weak<()>,
    encode: Function,
    destroy: Function,
}

impl Drop for Face {
    fn drop(&mut self) {
        let _ = self.destroy.call0(&JsValue::UNDEFINED);
    }
}

pub(super) struct Encoder(Arc<()>);

impl Encoder {
    fn key(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    pub(super) fn new(data: &[u8], index: u32, variations: &[(u32, f32)]) -> Option<Self> {
        let module = bridge()?;
        let create: Function = Reflect::get(&module, &"create".into())
            .ok()?
            .dyn_into()
            .ok()?;
        let mut axes = Vec::with_capacity(variations.len() * 8);
        for &(tag, value) in variations {
            axes.extend_from_slice(&tag.to_le_bytes());
            axes.extend_from_slice(&value.to_le_bytes());
        }
        let face = create
            .call4(
                &module,
                &Uint8Array::from(data).into(),
                &index.into(),
                &Uint8Array::from(axes.as_slice()).into(),
                &SCALE.into(),
            )
            .ok()?;
        if !face.is_object() {
            return None;
        }
        let encoder = Self(Arc::new(()));
        let functions = Face {
            owner: Arc::downgrade(&encoder.0),
            encode: Reflect::get(&face, &"encode".into())
                .ok()?
                .dyn_into()
                .ok()?,
            destroy: Reflect::get(&face, &"destroy".into())
                .ok()?
                .dyn_into()
                .ok()?,
        };
        FACES.with_borrow_mut(|faces| {
            // A handle dropped on another worker cannot call its JS destructor.
            faces.retain(|_, face| face.owner.strong_count() > 0);
            faces.insert(encoder.key(), functions);
        });
        Some(encoder)
    }

    pub(super) fn encode(&mut self, glyph: u32, paint: bool) -> Option<Glyph> {
        let result = FACES.with_borrow(|faces| {
            faces
                .get(&self.key())?
                .encode
                .call2(&JsValue::UNDEFINED, &glyph.into(), &paint.into())
                .ok()
        })?;
        let result: Uint8Array = result.dyn_into().ok()?;
        let mut bytes = result.to_vec();
        // Four little-endian i32s precede the unmodified packed glyph blob.
        let mut extents = [0; 4];
        for (field, word) in extents.iter_mut().zip(bytes.get(..16)?.chunks_exact(4)) {
            *field = i32::from_le_bytes(word.try_into().ok()?);
        }
        bytes.drain(..16);
        Some(Glyph { bytes, extents })
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = FACES.try_with(|faces| faces.borrow_mut().remove(&self.key()));
    }
}
