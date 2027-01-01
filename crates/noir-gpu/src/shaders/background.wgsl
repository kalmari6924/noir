// Diegetic flat game-like canvas inspired by Section 5 / ZZZ UI craft:
// Crisp architectural off-white (Light) or deep obsidian (Dark), giant subtle
// watermark typography geometry, and an iconic amber structural chevron.

struct BgParams {
    resolution: vec2<f32>,
    time: f32,
    dark_mode: f32,
};

var<immediate> u: BgParams;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) px: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    let x = f32(i32(vid & 1u) * 4 - 1);
    let y = f32(i32(vid & 2u) * 2 - 1);
    let uv = vec2<f32>((x + 1.0) * 0.5, (y + 1.0) * 0.5);
    return VsOut(vec4<f32>(x, y, 0.0, 1.0), uv * u.resolution);
}

fn sd_box(p: vec2<f32>, b: vec2<f32>) -> f32 {
    let d = abs(p) - b;
    return length(max(d, vec2<f32>(0.0))) + min(max(d.x, d.y), 0.0);
}

fn sd_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / max(dot(ba, ba), 1e-5), 0.0, 1.0);
    return length(pa - ba * h);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let res = max(u.resolution, vec2<f32>(1.0));
    let p = in.px;
    let min_dim = min(res.x, res.y);
    let aa = 1.0;

    let light_bg = vec3<f32>(0.949, 0.953, 0.973); // #F2F3F8 crisp gallery slate
    let dark_bg = vec3<f32>(0.055, 0.059, 0.075);  // #0E0F13 obsidian
    let base = mix(light_bg, dark_bg, u.dark_mode);

    let mark_col = mix(vec3<f32>(0.882, 0.890, 0.922), vec3<f32>(0.095, 0.102, 0.128), u.dark_mode);
    let grid_col = mix(vec3<f32>(0.905, 0.912, 0.940), vec3<f32>(0.082, 0.088, 0.110), u.dark_mode);
    let amber = vec3<f32>(1.0, 0.745, 0.055);      // #FFBE0E signature chevron

    var col = base;

    // Subtle micro dot grid for diegetic precision
    let cell = 48.0;
    let gp = (p - floor(p / cell) * cell) - vec2<f32>(cell * 0.5);
    let dot_cov = clamp(1.3 - length(gp), 0.0, 1.0);
    col = mix(col, grid_col, dot_cov * 0.65);

    // Subtle giant architectural slash / geometric watermark in bottom-left -> top-right
    let breath = sin(u.time * 0.35) * 6.0;
    let s1 = sd_segment(p, vec2<f32>(res.x * 0.06, res.y * 0.96), vec2<f32>(res.x * 0.28, res.y * 0.64)) - min_dim * 0.048;
    let s2 = sd_box(p - vec2<f32>(res.x * 0.38, res.y * 0.82), vec2<f32>(min_dim * 0.095, min_dim * 0.022));
    let s3 = length(p - vec2<f32>(res.x * 0.50, res.y * 0.82)) - min_dim * 0.032;
    let wm_d = min(min(s1, s2), s3);
    let wm_cov = clamp(0.5 - wm_d / aa, 0.0, 1.0);
    col = mix(col, mark_col, wm_cov * 0.85);

    // Iconic flat amber chevron anchored on the right side (echoes game-like hero card)
    let c_origin = vec2<f32>(res.x * 0.72, res.y * 0.44 + breath);
    let arm = min_dim * 0.24;
    let thick = min_dim * 0.042;
    let ch1 = sd_segment(p, c_origin + vec2<f32>(-arm * 0.55, -arm * 0.72), c_origin + vec2<f32>(arm * 0.35, 0.0)) - thick;
    let ch2 = sd_segment(p, c_origin + vec2<f32>(arm * 0.35, 0.0), c_origin + vec2<f32>(-arm * 0.55, arm * 0.72)) - thick;
    let ch_d = min(ch1, ch2);
    let ch_cov = clamp(0.5 - ch_d / aa, 0.0, 1.0);
    col = mix(col, amber, ch_cov * mix(0.88, 0.24, u.dark_mode));

    // Hairline neon acid-green structural accent bar along bottom-left corner
    let bar_d = sd_box(p - vec2<f32>(res.x * 0.14, res.y - 6.0), vec2<f32>(res.x * 0.11, 2.5));
    let bar_cov = clamp(0.5 - bar_d / aa, 0.0, 1.0);
    col = vec3<f32>(0.0, 0.0, 0.0);
    //col = mix(col, lime, bar_cov * 0.92);

    return vec4<f32>(col, 1.0);
}
