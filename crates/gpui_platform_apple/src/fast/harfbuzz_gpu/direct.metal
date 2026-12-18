// The sprite includes the padded device-space bounds. Map the quad back
// to untransformed, y-up design coordinates relative to the glyph pen.
float2 fast_glyph_coord(AtlasTile tile, float2 corner) {
  float2 origin = float2(as_type<float>(tile.bounds.origin.x),
                         as_type<float>(tile.bounds.origin.y));
  float2 size = float2(tile.bounds.size.width, tile.bounds.size.height);
  float ppem = as_type<float>(tile.padding);
  float2 coord = (origin + corner * size) * float2(1, -1) * (fast_em / abs(ppem));
  if (ppem < 0.0f) coord.x -= fast_shear * coord.y;
  return coord;
}

#ifndef FAST_GPU_PAINT
struct FastGlyph {
  float4 position [[position]];
  float2 coord;
  uint offset [[flat]];
  float4 color [[flat]];
  float4 clip_distance;
};

vertex FastGlyph fast_glyph_vertex(
    uint vertex_id [[vertex_id]], uint sprite_id [[instance_id]],
    constant MonochromeSprite *sprites [[buffer(SpriteInputIndex_Sprites)]],
    constant Size_DevicePixels *viewport [[buffer(GlobalInputIndex_ViewportSize)]],
    device const uint *offsets [[buffer(3)]], constant uint &count [[buffer(4)]]) {
  MonochromeSprite sprite = sprites[sprite_id];
  uint id = sprite.tile.tile_id._0;
  if (id >= count || (offsets[id] & fast_paint_bit) != 0u) return FastGlyph{};
  float2 corner = float2(vertex_id & 1u, vertex_id >> 1u);
  float4 position = to_device_position_transformed(
      corner, sprite.bounds, sprite.transformation, viewport);
  float4 clip = distance_from_clip_rect_transformed(
      corner, sprite.bounds, sprite.content_mask.bounds, sprite.transformation);

  float2 coord = fast_glyph_coord(sprite.tile, corner);
  return FastGlyph{position, coord, offsets[id], hsla_to_rgba(sprite.color), clip};
}

fragment float4 fast_glyph_fragment(
    FastGlyph input [[stage_in]], device const short4 *outlines [[buffer(2)]],
    constant FastRoundedClip *shapes [[buffer(28)]], constant uint &count [[buffer(29)]]) {
  // hb_gpu_draw uses derivatives, including next to a clipping edge.
  float coverage = hb_gpu_draw(input.coord, input.offset, outlines);
  if (any(input.clip_distance < 0.0f)) return float4(0);
  float4 color = input.color;
  color.a *= coverage;
  return fast_rounded_clip_color(color, input.position.xy, shapes, count, false);
}

#else
struct FastPaint {
  float4 position [[position]];
  float2 coord;
  uint offset [[flat]];
  float opacity [[flat]];
};

vertex FastPaint fast_paint_vertex(
    uint vertex_id [[vertex_id]], uint sprite_id [[instance_id]],
    constant PolychromeSprite *sprites [[buffer(SpriteInputIndex_Sprites)]],
    constant Size_DevicePixels *viewport [[buffer(GlobalInputIndex_ViewportSize)]],
    device const uint *offsets [[buffer(3)]], constant uint &count [[buffer(4)]]) {
  PolychromeSprite sprite = sprites[sprite_id];
  uint id = sprite.tile.tile_id._0;
  if (id >= count || (offsets[id] & fast_paint_bit) == 0u) return FastPaint{};
  float2 corner = float2(vertex_id & 1u, vertex_id >> 1u);
  ClippedVertex clipped = clip_to_mask(corner, sprite.bounds, sprite.content_mask.bounds);
  return FastPaint{to_device_position_impl(clipped.position, viewport),
                   fast_glyph_coord(sprite.tile, clipped.unit_vertex),
                   offsets[id] & ~fast_paint_bit, sprite.opacity};
}

fragment float4 fast_paint_fragment(
    FastPaint input [[stage_in]], device const short4 *paints [[buffer(2)]],
    constant FastRoundedClip *shapes [[buffer(28)]], constant uint &count [[buffer(29)]]) {
  // Match CoreGraphics' opaque black foreground for palette index 0xffff.
  // Paint already incorporates layer coverage and returns premultiplied RGBA.
  float coverage;
  float4 color = hb_gpu_paint(input.coord, input.offset, float4(0, 0, 0, 1),
                              paints, coverage);
  if (color.a <= 0.0f) return float4(0);
  color.rgb /= color.a;
  color.a *= input.opacity;
  return fast_rounded_clip_color(color, input.position.xy, shapes, count, false);
}
#endif
