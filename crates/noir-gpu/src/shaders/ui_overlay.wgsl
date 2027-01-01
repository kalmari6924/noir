// Unified single-draw-call instanced SDF UI pipeline with crisp TrueType font rendering.
//   kind 0 = rounded card / pill / button
//   kind 1 = skewed parallelogram card / pill (Section 5 / ZZZ aesthetic)
//   kind 2 = diamond status pip
//   kind 3 = smooth TrueType alpha glyph (Google Sans SemiBold via swash)
//   kind 4 = hollow outlined ring (damage debug / selection border)
//   kind 5 = region-cutout dimmer
//   kind 6 = flat vector icon (0=gear, 1=camera, 2=record, 3=close, 4=grid, 5=save, 6=pause, 7=play, 8=stop)

struct UiGlobals {
    resolution: vec2<f32>,
    time: f32,
    _pad: f32,
};
var<immediate> globals: UiGlobals;

@group(0) @binding(0) var font_tex: texture_2d<f32>;
@group(0) @binding(1) var font_samp: sampler;

struct InstIn {
    @location(0) rect: vec4<f32>,
    @location(1) uv: vec4<f32>,
    @location(2) color: vec4<f32>,
    @location(3) border_col: vec4<f32>,
    @location(4) params: vec4<f32>,
    @location(5) kind: u32,
};

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) local_px: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) screen_px: vec2<f32>,
    @location(3) uv: vec4<f32>,
    @location(4) color: vec4<f32>,
    @location(5) border_col: vec4<f32>,
    @location(6) params: vec4<f32>,
    @location(7) @interpolate(flat) kind: u32,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: InstIn) -> VsOut {
    let corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 1.0), vec2<f32>(0.0, 1.0),
    );
    let pad = select(2.0 + abs(inst.params.z) * inst.rect.w * 0.55, 0.0, inst.kind == 3u);
    let c = corners[vid];
    let px = inst.rect.xy - vec2<f32>(pad) + c * (inst.rect.zw + vec2<f32>(pad * 2.0));
    let ndc = (px / max(globals.resolution, vec2<f32>(1.0))) * 2.0 - 1.0;

    var out: VsOut;
    out.clip = vec4<f32>(ndc, 0.0, 1.0);
    out.local_px = px - (inst.rect.xy + inst.rect.zw * 0.5);
    out.size = inst.rect.zw;
    out.screen_px = px;
    out.uv = inst.uv;
    out.color = inst.color;
    out.border_col = inst.border_col;
    out.params = inst.params;
    out.kind = inst.kind;
    return out;
}

fn sd_rrect(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let cr = clamp(r, 0.0, min(b.x, b.y));
    let q = abs(p) - b + cr;
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - cr;
}

fn sd_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / max(dot(ba, ba), 1e-5), 0.0, 1.0);
    return length(pa - ba * h);
}

fn icon_sdf(p: vec2<f32>, id: i32) -> f32 {
    if (id == 0) {
        let ang = atan2(p.y, p.x);
        let teeth = 0.09 * cos(ang * 6.0);
        return max(length(p) - (0.68 + teeth), 0.28 - length(p));
    } else if (id == 1) {
        let body = sd_rrect(p - vec2<f32>(0.0, 0.08), vec2<f32>(0.76, 0.50), 0.14);
        let hump = sd_rrect(p - vec2<f32>(0.0, -0.44), vec2<f32>(0.30, 0.16), 0.06);
        return max(min(body, hump), 0.27 - length(p - vec2<f32>(0.0, 0.08)));
    } else if (id == 2) {
        return length(p) - 0.58;
    } else if (id == 3) {
        let a = sd_segment(p, vec2<f32>(-0.48, -0.48), vec2<f32>(0.48, 0.48)) - 0.16;
        let b = sd_segment(p, vec2<f32>(0.48, -0.48), vec2<f32>(-0.48, 0.48)) - 0.16;
        return min(a, b);
    } else if (id == 4) {
        return sd_rrect(abs(p) - vec2<f32>(0.32, 0.32), vec2<f32>(0.22, 0.22), 0.06);
    } else if (id == 5) {
        let s1 = sd_segment(p, vec2<f32>(-0.55, 0.04), vec2<f32>(-0.14, 0.45)) - 0.15;
        let s2 = sd_segment(p, vec2<f32>(-0.14, 0.45), vec2<f32>(0.58, -0.42)) - 0.15;
        return min(s1, s2);
    } else if (id == 6) {
        // Pause bars
        let b1 = sd_rrect(p - vec2<f32>(-0.28, 0.0), vec2<f32>(0.16, 0.54), 0.07);
        let b2 = sd_rrect(p - vec2<f32>( 0.28, 0.0), vec2<f32>(0.16, 0.54), 0.07);
        return min(b1, b2);
    } else if (id == 7) {
        // Play triangle approximation
        let d1 = sd_segment(p, vec2<f32>(-0.32, -0.52), vec2<f32>(0.48, 0.0)) - 0.15;
        let d2 = sd_segment(p, vec2<f32>(0.48, 0.0), vec2<f32>(-0.32, 0.52)) - 0.15;
        let d3 = sd_segment(p, vec2<f32>(-0.32, 0.52), vec2<f32>(-0.32, -0.52)) - 0.15;
        return min(min(d1, d2), d3);
    }
    // Stop rounded square (id == 8)
    return sd_rrect(p, vec2<f32>(0.48, 0.48), 0.14);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let half_s = max(in.size * 0.5, vec2<f32>(0.5));
    let r = in.params.x;
    let bw = in.params.y;
    let skew = in.params.z;

    if (in.kind == 3u) {
        let tuv = (in.local_px + half_s) / max(in.size, vec2<f32>(1.0));
        let g_uv = mix(in.uv.xy, in.uv.zw, tuv);
        let alpha = textureSample(font_tex, font_samp, g_uv).r * in.color.a;
        if (alpha <= 0.004) { discard; }
        return vec4<f32>(in.color.rgb, alpha);
    }

    if (in.kind == 5u) {
        let cut_center = (in.uv.xy + in.uv.zw) * 0.5;
        let cut_half = max((in.uv.zw - in.uv.xy) * 0.5, vec2<f32>(0.0));
        let d_cut = sd_rrect(in.screen_px - cut_center, cut_half, r);
        let aa = max(fwidth(d_cut), 0.75);
        let outside = smoothstep(-aa, aa, d_cut);
        let border = clamp(0.5 - (abs(d_cut) - bw * 0.5) / aa, 0.0, 1.0) * step(0.1, bw);
        let a = max(in.color.a * outside, in.border_col.a * border);
        if (a <= 0.002) { discard; }
        return vec4<f32>(mix(in.color.rgb, in.border_col.rgb, border), a);
    }

    if (in.kind == 6u) {
        let p_norm = in.local_px / max(min(half_s.x, half_s.y), 1.0);
        let d = icon_sdf(p_norm, i32(in.params.w + 0.5));
        let aa = max(fwidth(d), 0.03);
        let a = clamp(0.5 - d / aa, 0.0, 1.0) * in.color.a;
        if (a <= 0.002) { discard; }
        return vec4<f32>(in.color.rgb, a);
    }

    var p = in.local_px;
    if (in.kind == 1u) {
        p.x += p.y * skew;
    }

    var d: f32;
    if (in.kind == 2u) {
        let s = min(half_s.x, half_s.y) * 0.92;
        d = (abs(p.x) + abs(p.y)) * 0.70710678 - s * 0.70710678;
    } else {
        d = sd_rrect(p, half_s, r);
    }

    let aa = max(fwidth(d), 0.75);
    if (in.kind == 4u) {
        let ring = clamp(0.5 - (abs(d) - max(bw, 1.0) * 0.5) / aa, 0.0, 1.0);
        let a = ring * in.border_col.a;
        if (a <= 0.002) { discard; }
        return vec4<f32>(in.border_col.rgb, a);
    }

    let fill_cov = clamp(0.5 - d / aa, 0.0, 1.0);
    let border_cov = clamp(0.5 - (-d - bw) / aa, 0.0, 1.0) * select(0.0, 1.0, bw > 0.0) * fill_cov;
    let rgb = mix(in.color.rgb, in.border_col.rgb, border_cov * in.border_col.a);
    let a = fill_cov * max(in.color.a, border_cov * in.border_col.a);
    if (a <= 0.002) { discard; }
    return vec4<f32>(rgb, a);
}
