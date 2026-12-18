// The first FAST_MAX_IDS texels hold pairs of u32. The remaining texels
// are HarfBuzz's signed short4 payloads, expanded by the typed buffer view.
uint2 fast_record(uint id) {
    if (id >= FAST_MAX_IDS) return uint2(0, 0);
    uint4 words = asuint(hb_gpu_atlas[id]);
    return (words.xz & 0xffffu) | (words.yw << 16u);
}

float2 fast_coord(AtlasTile tile, float2 corner, uint flags) {
    float2 origin = asfloat(tile.bounds.origin);
    float2 coord = (origin + corner * float2(tile.bounds.size))
        * float2(1.0, -1.0) * (FAST_EM / asfloat(tile.padding));
    coord.x -= asfloat(flags & ~3u) * coord.y;
    return coord;
}

struct FastGlyph {
    float4 position : SV_Position;
    float2 coord : TEXCOORD0;
    nointerpolation uint offset : TEXCOORD1;
    nointerpolation float4 color : COLOR;
    float4 clip_distance : SV_ClipDistance;
};

FastGlyph fast_draw_vertex(uint v : SV_VertexID, uint i : SV_InstanceID) {
    MonochromeSprite sprite = mono_sprites[batch_start_index + i];
    uint2 record = fast_record(sprite.tile.tile_id);
    FastGlyph output = (FastGlyph)0;
    output.position = CULLED_POSITION;
    if ((record.y & 3u) != 1u) return output;
    float2 corner = float2(v & 1u, v >> 1u);
    output.position = to_device_position_transformed(corner, sprite.bounds, sprite.transformation);
    output.coord = fast_coord(sprite.tile, corner, record.y);
    output.offset = record.x;
    output.color = hsla_to_rgba(sprite.color);
    output.clip_distance = distance_from_clip_rect_transformed(
        corner, sprite.bounds, sprite.content_mask, sprite.transformation);
    return output;
}

float4 fast_draw_fragment(FastGlyph input) : SV_Target {
    float mask = hb_gpu_draw(input.coord, input.offset);
    float alpha = apply_contrast_and_gamma_correction(
        mask, input.color.rgb, grayscale_enhanced_contrast, gamma_ratios);
    return fast_clip_color(float4(input.color.rgb, alpha * input.color.a), input.position.xy, false);
}

FastGlyph fast_paint_vertex(uint v : SV_VertexID, uint i : SV_InstanceID) {
    PolychromeSprite sprite = poly_sprites[batch_start_index + i];
    uint2 record = fast_record(sprite.tile.tile_id);
    FastGlyph output = (FastGlyph)0;
    output.position = CULLED_POSITION;
    if ((record.y & 3u) != 2u) return output;
    float2 corner = float2(v & 1u, v >> 1u);
    ClippedVertex vertex = clip_to_mask(corner, sprite.bounds, sprite.content_mask);
    output.position = to_device_position_impl(vertex.position);
    output.coord = fast_coord(sprite.tile, vertex.unit_vertex, record.y);
    output.offset = record.x;
    output.color.a = sprite.opacity;
    output.clip_distance = 1.0;
    return output;
}

float4 fast_paint_fragment(FastGlyph input) : SV_Target {
    float coverage;
    float4 paint = hb_gpu_paint(input.coord, input.offset, float4(0, 0, 0, 1), coverage);
    if (paint.a <= 0.0) return float4(0, 0, 0, 0);
    // The normal polychrome pipeline blends straight alpha.
    return fast_clip_color(float4(paint.rgb / paint.a, paint.a * input.color.a),
                           input.position.xy, false);
}
