// One record per glyph id, then the original packed HarfBuzz short4s.
// Group 2 replaces the bitmap atlas only for these two entry points.
@group(2) @binding(0) var<storage, read> fast_blobs: array<vec2<u32>>;

fn fast_short4(index: u32) -> vec4<i32> {
    let pair = bitcast<vec2<i32>>(fast_blobs[index]);
    return vec4<i32>((pair.x << 16u) >> 16u, pair.x >> 16u,
                     (pair.y << 16u) >> 16u, pair.y >> 16u);
}

struct FastGlyph {
    @builtin(position) position: vec4<f32>,
    @location(0) coord: vec2<f32>,
    @location(1) @interpolate(flat) offset: u32,
    @location(2) @interpolate(flat) color: vec4<f32>,
    @location(3) clip: vec4<f32>,
}

fn fast_coord(tile: AtlasTile, corner: vec2<f32>) -> vec2<f32> {
    let origin = bitcast<vec2<f32>>(tile.bounds.origin);
    let ppem = bitcast<f32>(tile.padding);
    var coord = (origin + corner * vec2<f32>(tile.bounds.size))
        * vec2<f32>(1.0, -1.0) * (FAST_EM / abs(ppem));
    if (ppem < 0.0) {
        coord.x -= FAST_SHEAR * coord.y;
    }
    return coord;
}

@vertex
fn vs_fast_draw(@builtin(vertex_index) v: u32, @builtin(instance_index) i: u32) -> FastGlyph {
    let sprite = load_mono_sprite(i);
    let id = sprite.tile.tile_id;
    if (id >= FAST_MAX_IDS || fast_blobs[id].y != 1u) { return FastGlyph(); }
    let corner = vec2<f32>(f32(v & 1u), f32(v >> 1u));
    return FastGlyph(
        to_device_position_transformed(corner, sprite.bounds, sprite.transformation),
        fast_coord(sprite.tile, corner), fast_blobs[id].x, hsla_to_rgba(sprite.color),
        distance_from_clip_rect_transformed(corner, sprite.bounds, sprite.content_mask, sprite.transformation)
    );
}

@fragment
fn fs_fast_draw(input: FastGlyph) -> @location(0) vec4<f32> {
    let mask = hb_gpu_draw(input.coord, input.offset, 0u);
    let alpha = apply_contrast_and_gamma_correction(mask, input.color.rgb,
        gamma_params.grayscale_enhanced_contrast, gamma_params.gamma_ratios);
    if (any(input.clip < vec4<f32>(0.0))) { return vec4<f32>(0.0); }
    return fast_clip_color(blend_color(input.color, alpha), input.position.xy,
                           globals.premultiplied_alpha != 0u);
}

@vertex
fn vs_fast_paint(@builtin(vertex_index) v: u32, @builtin(instance_index) i: u32) -> FastGlyph {
    let sprite = load_poly_sprite(i);
    let id = sprite.tile.tile_id;
    if (id >= FAST_MAX_IDS || fast_blobs[id].y != 2u) { return FastGlyph(); }
    let corner = vec2<f32>(f32(v & 1u), f32(v >> 1u));
    let clipped = clip_to_mask(corner, sprite.bounds, sprite.content_mask);
    return FastGlyph(
        to_device_position_impl(clipped.position), fast_coord(sprite.tile, clipped.unit_vertex),
        fast_blobs[id].x, vec4<f32>(0.0, 0.0, 0.0, sprite.opacity), vec4<f32>(0.0)
    );
}

@fragment
fn fs_fast_paint(input: FastGlyph) -> @location(0) vec4<f32> {
    var coverage: f32;
    let paint = hb_gpu_paint(input.coord, input.offset, vec4<f32>(0.0, 0.0, 0.0, 1.0), 0u, &coverage);
    if (paint.a <= 0.0) { return vec4<f32>(0.0); }
    let straight = vec4<f32>(paint.rgb / paint.a, paint.a);
    return fast_clip_color(blend_color(straight, input.color.a), input.position.xy,
                           globals.premultiplied_alpha != 0u);
}
