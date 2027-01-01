@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var<storage, read_write> y_plane: array<u32>;
@group(0) @binding(2) var<storage, read_write> uv_plane: array<u32>;

struct Params { width: u32, height: u32, y_stride_u32: u32, uv_stride_u32: u32 }
@group(0) @binding(3) var<uniform> p: Params;

fn to_y(rgb: vec3<f32>) -> u32 {
    return u32(clamp((0.2126 * rgb.r + 0.7152 * rgb.g + 0.0722 * rgb.b) * 219.0 + 16.0, 16.0, 235.0));
}
fn to_uv(rgb: vec3<f32>) -> vec2<u32> {
    let u = (-0.1146 * rgb.r - 0.3854 * rgb.g + 0.5 * rgb.b) * 224.0 + 128.0;
    let v = (0.5 * rgb.r - 0.4542 * rgb.g - 0.0458 * rgb.b) * 224.0 + 128.0;
    return vec2<u32>(u32(clamp(u, 16.0, 240.0)), u32(clamp(v, 16.0, 240.0)));
}

@compute @workgroup_size(16, 16, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let bx = id.x * 4u;
    let by = id.y * 2u;
    if (bx >= p.width || by >= p.height) { return; }
    for (var row = 0u; row < 2u; row++) {
        let py = min(by + row, p.height - 1u);
        var packed = 0u;
        for (var col = 0u; col < 4u; col++) {
            let px = min(bx + col, p.width - 1u);
            packed |= to_y(textureLoad(src_tex, vec2<i32>(i32(px), i32(py)), 0).rgb) << (col * 8u);
        }
        y_plane[py * p.y_stride_u32 + id.x] = packed;
    }
    let x1 = min(bx + 1u, p.width - 1u);
    let x2 = min(bx + 2u, p.width - 1u);
    let x3 = min(bx + 3u, p.width - 1u);
    let y1 = min(by + 1u, p.height - 1u);
    let uv0 = to_uv((
        textureLoad(src_tex, vec2<i32>(i32(bx), i32(by)), 0).rgb +
        textureLoad(src_tex, vec2<i32>(i32(x1), i32(by)), 0).rgb +
        textureLoad(src_tex, vec2<i32>(i32(bx), i32(y1)), 0).rgb +
        textureLoad(src_tex, vec2<i32>(i32(x1), i32(y1)), 0).rgb
    ) * 0.25);
    let uv1 = to_uv((
        textureLoad(src_tex, vec2<i32>(i32(x2), i32(by)), 0).rgb +
        textureLoad(src_tex, vec2<i32>(i32(x3), i32(by)), 0).rgb +
        textureLoad(src_tex, vec2<i32>(i32(x2), i32(y1)), 0).rgb +
        textureLoad(src_tex, vec2<i32>(i32(x3), i32(y1)), 0).rgb
    ) * 0.25);
    uv_plane[id.y * p.uv_stride_u32 + id.x] = uv0.x | (uv0.y << 8u) | (uv1.x << 16u) | (uv1.y << 24u);
}
