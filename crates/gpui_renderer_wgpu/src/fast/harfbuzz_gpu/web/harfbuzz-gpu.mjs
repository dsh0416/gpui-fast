// Call before starting GPUI in the browser or the worker that renders it.
// No module import or fetch is needed when using GPUI's bitmap path.
export async function initHarfBuzzGpu(input = new URL("./harfbuzz-gpu.wasm", import.meta.url)) {
    if (input instanceof URL || typeof input === "string") {
        const response = await fetch(input);
        if (!response.ok) throw new Error(`HarfBuzz GPU fetch failed (${response.status})`);
        input = await response.arrayBuffer();
    }
    const { instance } = await WebAssembly.instantiate(input);
    const hb = instance.exports;
    hb._initialize();
    const decoder = new TextDecoder("utf-8", { fatal: true });
    const shaderSource = [
        hb.hb_gpu_shader_source, hb.hb_gpu_draw_shader_source, hb.hb_gpu_paint_shader_source,
    ].map(source => {
        const start = source(1, 2) >>> 0; // fragment, WGSL
        const heap = new Uint8Array(hb.memory.buffer);
        const end = heap.indexOf(0, start);
        if (!start || end <= start) throw new Error("Missing HarfBuzz WGSL helpers");
        return decoder.decode(heap.subarray(start, end));
    }).join("\n");
    globalThis.gpuiHarfBuzzGpu = {
        shaderSource,
        create: (data, index, variations, scale) => create(hb, data, index, variations, scale),
    };
}

function create(hb, data, index, variations, scale) {
    // The face owns its read-only font bytes for its entire lifetime. Reuse
    // the variation scratch space for four i32 extents and a u32 blob length.
    const scratch = Math.max(20, variations.length);
    if (!data.length || scratch + data.length >= 0x80000000 || variations.length % 8) return null;
    const base = hb.malloc(scratch + data.length) >>> 0;
    if (!base) return null;
    let font = 0, draw = 0, paint = 0, face = 0, blob = 0, live = false;
    try {
        const heap = new Uint8Array(hb.memory.buffer);
        heap.set(variations, base);
        heap.set(data, base + scratch);
        blob = hb.hb_blob_create_or_fail(base + scratch, data.length, 1, 0, 0);
        if (!blob) return null;
        face = hb.hb_face_create(blob, index);
        if (!face || !hb.hb_face_get_glyph_count(face)) return null;
        font = hb.hb_font_create(face);
        if (!font) return null;
        hb.hb_font_set_scale(font, scale, scale);
        if (variations.length) hb.hb_font_set_variations(font, base, variations.length / 8);
        live = true;
        return { encode, destroy };
    } finally {
        if (face) hb.hb_face_destroy(face);
        if (blob) hb.hb_blob_destroy(blob);
        if (!live) hb.free(base);
    }

    function destroy() {
        if (!live) return;
        live = false;
        if (draw) hb.hb_gpu_draw_destroy(draw);
        if (paint) hb.hb_gpu_paint_destroy(paint);
        hb.hb_font_destroy(font);
        hb.free(base);
    }

    function encode(glyph, color) {
        if (!live) return null;
        let encoded;
        if (color) {
            paint ||= hb.hb_gpu_paint_create_or_fail();
            if (!paint) return null;
            hb.hb_gpu_paint_clear(paint);
            if (!hb.hb_gpu_paint_glyph_or_fail(paint, font, glyph)) return null;
            encoded = hb.hb_gpu_paint_encode(paint, base);
        } else {
            draw ||= hb.hb_gpu_draw_create_or_fail();
            if (!draw) return null;
            hb.hb_gpu_draw_clear(draw);
            if (!hb.hb_gpu_draw_glyph_or_fail(draw, font, glyph)) return null;
            encoded = hb.hb_gpu_draw_encode(draw, base);
        }
        if (!encoded) return null;
        try {
            const start = hb.hb_blob_get_data(encoded, base + 16) >>> 0;
            // Any allocation inside HarfBuzz can grow memory and detach old views.
            const heap = new Uint8Array(hb.memory.buffer);
            const length = new DataView(heap.buffer).getUint32(base + 16, true);
            if (!start || !length || start + length > heap.length) return null;
            const result = new Uint8Array(16 + length);
            result.set(heap.subarray(base, base + 16));
            result.set(heap.subarray(start, start + length), 16);
            return result;
        } finally {
            if (color) hb.hb_gpu_paint_recycle_blob(paint, encoded);
            else hb.hb_gpu_draw_recycle_blob(draw, encoded);
        }
    }
}
