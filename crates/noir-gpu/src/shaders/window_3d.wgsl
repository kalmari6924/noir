// Perspective-correct planar 2D-plane tilt Wayland surface shader with:
// - Exact rigid isotropic rotation & `clip_pos.w` perspective correction (zero skew/morph seam)
// - Exact 1:1 integer pixel snapping & `textureLoad` bypass when flat (preserves RGB subpixel AA)
// - Clamped 5-tap sRGB Catmull-Rom reconstruction when gently tilted (crisp text, no moire, no glow)
// - Smooth crossfade into 8x anisotropic sRGB mipmaps under stronger foreshortening
// - Coplanar child subsurface clipping (`flags.x == 2`) & rounded border overlay (`flags.x == 3`)
// - Full-window 10-tap shutter blur when moving
// - Sharp content + seamless edge-color bleed + edge-only frame/border/shadow blur when resizing

struct WindowParams {
    center_size: vec4<f32>,    // cx, cy, display_w, display_h
    viewport_tilt: vec4<f32>,  // vp_w, vp_h, pitch, yaw
    tex_rect: vec4<f32>,       // u0, v0, uw, vh
    content_info: vec4<f32>,   // content_off_x, content_off_y, buf_log_w, buf_log_h
    fx_style: vec4<f32>,       // center_vel_x, center_vel_y, corner_radius, border_thickness
    border_color: vec4<f32>,   // r, g, b, a
    flags: vec4<f32>,          // mode (0=win, 1=alpha, 2=coplanar_sub, 3=border_only), dark, focused, shadow_pad
    filter_info: vec4<f32>,    // size_vel_x, size_vel_y, is_flat, use_box_filter
};

var<immediate> pc: WindowParams;

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_samp: sampler;

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) local_px: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    let corners = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0), vec2<f32>( 1.0, -1.0), vec2<f32>( 1.0,  1.0),
        vec2<f32>(-1.0, -1.0), vec2<f32>( 1.0,  1.0), vec2<f32>(-1.0,  1.0),
    );
    let center = pc.center_size.xy;
    let size = max(pc.center_size.zw, vec2<f32>(1.0));
    let half_size = size * 0.5;
    let pad = pc.flags.w;
    let trail = min((abs(pc.fx_style.xy) + abs(pc.filter_info.xy) * 0.5) * 0.95, vec2<f32>(80.0));
    let local_px = corners[vid] * (half_size + vec2<f32>(pad) + trail);
    let vp = max(pc.viewport_tilt.xy, vec2<f32>(1.0));

    // When below the tilt deadzone, bypass perspective projection and snap the quad
    // origin to an integer pixel boundary for exact 1:1 native text clarity.
    if (pc.filter_info.z > 0.5) {
        let snapped_origin = floor(center - half_size + vec2<f32>(0.5));
        let sx = snapped_origin.x + half_size.x + local_px.x;
        let sy_px = snapped_origin.y + half_size.y + local_px.y;
        let ndc = vec2<f32>((sx / vp.x) * 2.0 - 1.0, (sy_px / vp.y) * 2.0 - 1.0);
        return VsOut(vec4<f32>(ndc, 0.0, 1.0), local_px);
    }

    let pitch = pc.viewport_tilt.z;
    let yaw = pc.viewport_tilt.w;

    // Isotropic pixel-space orthonormal basis R_x(pitch) * R_y(yaw).
    // Matches `scene::tilt_basis` identically.
    let sp = sin(pitch);
    let cp = cos(pitch);
    let sy = sin(yaw);
    let cy = cos(yaw);

    let right = vec3<f32>(cy, sy * sp, -sy * cp);
    let up = vec3<f32>(0.0, cp, sp);
    let p3 = local_px.x * right + local_px.y * up;

    let focal = max(vp.x, vp.y) * 1.5;
    let w = max((focal + p3.z) / focal, 0.25);

    // Hardware perspective-correct interpolation via clip_pos.w = w (eliminates affine triangle warp).
    let sx = center.x + p3.x / w;
    let sy_px = center.y + p3.y / w;
    let ndc = vec2<f32>((sx / vp.x) * 2.0 - 1.0, (sy_px / vp.y) * 2.0 - 1.0);
    return VsOut(vec4<f32>(ndc * w, 0.0, w), local_px);
}

fn sd_rrect(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let cr = clamp(r, 0.0, min(b.x, b.y));
    let q = abs(p) - b + cr;
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - cr;
}

fn ign(p: vec2<f32>) -> f32 {
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}

fn buf_in_bounds(buf_px: vec2<f32>, buf_size: vec2<f32>) -> f32 {
    let ok = buf_px.x >= 0.0 && buf_px.y >= 0.0 && buf_px.x <= buf_size.x && buf_px.y <= buf_size.y;
    return select(0.0, 1.0, ok);
}

fn sample_aligned_level0(pt: vec2<f32>, half_w: vec2<f32>) -> vec4<f32> {
    let buf_size = max(pc.content_info.zw, vec2<f32>(1.0));
    let buf_px = (pt + half_w) - pc.content_info.xy;
    let mask = buf_in_bounds(buf_px, buf_size);
    let uv = clamp(buf_px / buf_size, vec2<f32>(0.0), vec2<f32>(1.0));
    let suv = pc.tex_rect.xy + uv * pc.tex_rect.zw;
    return textureSampleLevel(src_tex, src_samp, suv, 0.0) * mask;
}

fn sample_aligned_flat(pt: vec2<f32>, half_w: vec2<f32>) -> vec4<f32> {
    let buf_size = max(pc.content_info.zw, vec2<f32>(1.0));
    let buf_px = (pt + half_w) - pc.content_info.xy;
    let mask = buf_in_bounds(buf_px, buf_size);
    let tdim = max(vec2<f32>(textureDimensions(src_tex, 0)), vec2<f32>(1.0));
    let exact_scale = abs(pc.tex_rect.zw * tdim - buf_size);
    if (exact_scale.x < 0.5 && exact_scale.y < 0.5) {
        let idim = max(vec2<i32>(textureDimensions(src_tex, 0)), vec2<i32>(1));
        let min_t = clamp(vec2<i32>(floor(pc.tex_rect.xy * tdim)), vec2<i32>(0), idim - vec2<i32>(1));
        let max_t = clamp(
            vec2<i32>(floor((pc.tex_rect.xy + pc.tex_rect.zw) * tdim)) - vec2<i32>(1),
            min_t,
            idim - vec2<i32>(1),
        );
        let tc = clamp(vec2<i32>(floor(buf_px + pc.tex_rect.xy * tdim)), min_t, max_t);
        return textureLoad(src_tex, tc, 0) * mask;
    }
    let uv = clamp(buf_px / buf_size, vec2<f32>(0.0), vec2<f32>(1.0));
    let suv = pc.tex_rect.xy + uv * pc.tex_rect.zw;
    return textureSampleLevel(src_tex, src_samp, suv, 0.0) * mask;
}

// Softly extends the client's nearest edge color into the temporarily exposed resize gap
// so fast resizes never flash a mismatched dark/black tear bar.
fn sample_resize_gap(buf_px: vec2<f32>, buf_size: vec2<f32>, outside: f32) -> vec4<f32> {
    let min_uv = pc.tex_rect.xy;
    let max_uv = pc.tex_rect.xy + pc.tex_rect.zw;
    let tdim = max(vec2<f32>(textureDimensions(src_tex, 0)), vec2<f32>(1.0));
    let inset = min(vec2<f32>(1.5) / tdim, pc.tex_rect.zw * 0.25);
    let clamped_uv = clamp(buf_px / buf_size, vec2<f32>(0.0), vec2<f32>(1.0));
    let edge_uv = clamp(pc.tex_rect.xy + clamped_uv * pc.tex_rect.zw, min_uv + inset, max_uv - inset);
    let step_uv = vec2<f32>(6.0) / tdim;

    let e0 = textureSampleLevel(src_tex, src_samp, edge_uv, 0.0);
    let e1 = textureSampleLevel(src_tex, src_samp, clamp(edge_uv + vec2<f32>(0.0, step_uv.y), min_uv + inset, max_uv - inset), 0.0);
    let e2 = textureSampleLevel(src_tex, src_samp, clamp(edge_uv - vec2<f32>(0.0, step_uv.y), min_uv + inset, max_uv - inset), 0.0);
    let e3 = textureSampleLevel(src_tex, src_samp, clamp(edge_uv + vec2<f32>(step_uv.x, 0.0), min_uv + inset, max_uv - inset), 0.0);
    let e4 = textureSampleLevel(src_tex, src_samp, clamp(edge_uv - vec2<f32>(step_uv.x, 0.0), min_uv + inset, max_uv - inset), 0.0);
    let bleed = (e0 * 2.0 + e1 + e2 + e3 + e4) * (1.0 / 6.0);
    let shade = mix(1.0, 0.92, smoothstep(0.0, 48.0, outside));
    return vec4<f32>(bleed.rgb * shade, bleed.a);
}

// 5-tap bilinear-accelerated Catmull-Rom reconstruction clamped to the 2x2 neighborhood.
// Keeps tilted text crisp without bilinear moire/shimmer, mipmap blur, or ringing halos.
fn sample_catmull_rom_clamped(
    suv: vec2<f32>,
    tdim: vec2<f32>,
    min_uv: vec2<f32>,
    max_uv: vec2<f32>,
) -> vec4<f32> {
    let inv_size = vec2<f32>(1.0) / tdim;
    let sample_pos = suv * tdim;
    let tc1 = floor(sample_pos - vec2<f32>(0.5)) + vec2<f32>(0.5);
    let f = sample_pos - tc1;

    let w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    let w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    let w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    let w3 = f * f * (-0.5 + 0.5 * f);

    let w12 = w1 + w2;
    let offset12 = w2 / max(w12, vec2<f32>(1e-5));

    let tp0 = clamp((tc1 - vec2<f32>(1.0)) * inv_size, min_uv, max_uv);
    let tp3 = clamp((tc1 + vec2<f32>(2.0)) * inv_size, min_uv, max_uv);
    let tp12 = clamp((tc1 + offset12) * inv_size, min_uv, max_uv);

    let cw0 = w12.x * w0.y;
    let cw1 = w0.x * w12.y;
    let cw2 = w12.x * w12.y;
    let cw3 = w3.x * w12.y;
    let cw4 = w12.x * w3.y;
    let wsum = cw0 + cw1 + cw2 + cw3 + cw4;

    let cr = (
        textureSampleLevel(src_tex, src_samp, vec2<f32>(tp12.x, tp0.y), 0.0) * cw0 +
        textureSampleLevel(src_tex, src_samp, vec2<f32>(tp0.x, tp12.y), 0.0) * cw1 +
        textureSampleLevel(src_tex, src_samp, vec2<f32>(tp12.x, tp12.y), 0.0) * cw2 +
        textureSampleLevel(src_tex, src_samp, vec2<f32>(tp3.x, tp12.y), 0.0) * cw3 +
        textureSampleLevel(src_tex, src_samp, vec2<f32>(tp12.x, tp3.y), 0.0) * cw4
    ) / max(wsum, 1e-5);

    let idim = max(vec2<i32>(tdim), vec2<i32>(1));
    let base_tc = vec2<i32>(floor(sample_pos - vec2<f32>(0.5)));
    let min_t = clamp(vec2<i32>(floor(pc.tex_rect.xy * tdim)), vec2<i32>(0), idim - vec2<i32>(1));
    let max_t = clamp(
        vec2<i32>(floor((pc.tex_rect.xy + pc.tex_rect.zw) * tdim)) - vec2<i32>(1),
        min_t,
        idim - vec2<i32>(1),
    );
    let c00 = textureLoad(src_tex, clamp(base_tc, min_t, max_t), 0);
    let c10 = textureLoad(src_tex, clamp(base_tc + vec2<i32>(1, 0), min_t, max_t), 0);
    let c01 = textureLoad(src_tex, clamp(base_tc + vec2<i32>(0, 1), min_t, max_t), 0);
    let c11 = textureLoad(src_tex, clamp(base_tc + vec2<i32>(1, 1), min_t, max_t), 0);
    let nb_min = min(min(c00, c10), min(c01, c11));
    let nb_max = max(max(c00, c10), max(c01, c11));
    return clamp(cr, nb_min, nb_max);
}

fn sample_tilted_crisp(
    pt: vec2<f32>,
    half_w: vec2<f32>,
    uv_dx: vec2<f32>,
    uv_dy: vec2<f32>,
) -> vec4<f32> {
    let buf_size = max(pc.content_info.zw, vec2<f32>(1.0));
    let buf_px = (pt + half_w) - pc.content_info.xy;
    let mask = buf_in_bounds(buf_px, buf_size);
    let tdim = max(vec2<f32>(textureDimensions(src_tex, 0)), vec2<f32>(1.0));
    let half_tex = min(vec2<f32>(0.5) / tdim, pc.tex_rect.zw * 0.5);
    let min_uv = pc.tex_rect.xy + half_tex;
    let max_uv = pc.tex_rect.xy + pc.tex_rect.zw - half_tex;
    let uv = clamp(buf_px / buf_size, vec2<f32>(0.0), vec2<f32>(1.0));
    let suv = clamp(pc.tex_rect.xy + uv * pc.tex_rect.zw, min_uv, max_uv);

    // Stay in perceptual sRGB at mip 0 for gentle tilts (uniform stroke weight, zero glow),
    // and smoothly crossfade into 8x anisotropic sRGB mipmaps only when minifying past ~1.25x.
    let max_foot = max(length(uv_dx * tdim), length(uv_dy * tdim));
    let mip_blend = smoothstep(1.25, 1.85, max_foot);
    var texel = sample_catmull_rom_clamped(suv, tdim, min_uv, max_uv);
    if (mip_blend > 0.001) {
        if (pc.filter_info.w > 0.5) {
            let o0 = uv_dx * 0.125 + uv_dy * 0.375;
            let o1 = uv_dx * -0.125 - uv_dy * 0.375;
            let o2 = uv_dx * 0.375 - uv_dy * 0.125;
            let o3 = uv_dx * -0.375 + uv_dy * 0.125;
            let rgss = (
                textureSampleGrad(src_tex, src_samp, clamp(suv + o0, min_uv, max_uv), uv_dx, uv_dy) +
                textureSampleGrad(src_tex, src_samp, clamp(suv + o1, min_uv, max_uv), uv_dx, uv_dy) +
                textureSampleGrad(src_tex, src_samp, clamp(suv + o2, min_uv, max_uv), uv_dx, uv_dy) +
                textureSampleGrad(src_tex, src_samp, clamp(suv + o3, min_uv, max_uv), uv_dx, uv_dy)
            ) * 0.25;
            texel = mix(texel, rgss, mip_blend);
        } else {
            let mip_s = textureSampleGrad(src_tex, src_samp, suv, uv_dx, uv_dy);
            texel = mix(texel, mip_s, mip_blend);
        }
    }
    return texel * mask;
}

fn shade_window(
    pt: vec2<f32>,
    half_w: vec2<f32>,
    aa: f32,
    texel: vec4<f32>,
    preserve_alpha: bool,
) -> vec4<f32> {
    let radius = pc.fx_style.z;
    let border_w = pc.fx_style.w;
    let dark = pc.flags.y;
    let focused = pc.flags.z;

    let d = sd_rrect(pt, half_w, radius);
    let cov = clamp(0.5 - d / aa, 0.0, 1.0);

    if (preserve_alpha) {
        let a = texel.a * cov;
        if (a <= 0.001) { return vec4<f32>(0.0); }
        return vec4<f32>((texel.rgb / max(texel.a, 0.001)) * a, a);
    }

    let sh_off = mix(vec2<f32>(4.0, 6.0), vec2<f32>(6.0, 9.0), focused);
    let sh_d = sd_rrect(pt - sh_off, half_w, radius);
    let sh_cov = clamp(0.5 - sh_d / (aa * 1.6), 0.0, 1.0) * mix(0.12, 0.26, dark) * (1.0 - cov);
    let sh_col = vec3<f32>(0.04, 0.05, 0.08);

    let buf_size = max(pc.content_info.zw, vec2<f32>(1.0));
    let buf_px = (pt + half_w) - pc.content_info.xy;
    let outside = max(max(-buf_px.x, buf_px.x - buf_size.x), max(-buf_px.y, buf_px.y - buf_size.y));

    let bg_fill = mix(vec3<f32>(0.10, 0.11, 0.14), vec3<f32>(0.055, 0.06, 0.075), dark);
    var rgb: vec3<f32>;
    if (outside > 0.0) {
        let gap = sample_resize_gap(buf_px, buf_size, outside);
        rgb = mix(bg_fill, gap.rgb, gap.a);
    } else {
        rgb = mix(bg_fill, texel.rgb, texel.a);
    }
    let body_a = cov;

    let ring = clamp(0.5 - (-d - border_w) / aa, 0.0, 1.0) * select(0.0, pc.border_color.a, border_w > 0.0);
    rgb = mix(rgb, pc.border_color.rgb, ring);

    let effective_a = max(body_a, ring * cov);
    let total_a = effective_a + sh_cov * (1.0 - effective_a);
    let premul = rgb * effective_a + sh_col * sh_cov * (1.0 - effective_a);
    return vec4<f32>(premul, total_a);
}

fn local_shutter(local_px: vec2<f32>, half_w: vec2<f32>) -> vec2<f32> {
    // Anchored edge stays razor sharp (vel ~ 0), dragged edge gets smooth shutter blur.
    let s_edge = clamp(local_px / half_w, vec2<f32>(-1.0), vec2<f32>(1.0));
    let local_vel = pc.fx_style.xy + pc.filter_info.xy * 0.5 * s_edge;
    var shutter = local_vel * 1.85;
    let max_shutter = 80.0;
    let sh_len = length(shutter);
    if (sh_len > max_shutter) {
        shutter = shutter * (max_shutter / sh_len);
    }
    return shutter;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let half_w = max(pc.center_size.zw, vec2<f32>(1.0)) * 0.5;
    let buf_size = max(pc.content_info.zw, vec2<f32>(1.0));
    let suv_raw = pc.tex_rect.xy + ((in.local_px + half_w - pc.content_info.xy) / buf_size) * pc.tex_rect.zw;
    // Compute screen-space Jacobian unconditionally in uniform control flow for anisotropic sampling.
    let uv_dx = dpdx(suv_raw);
    let uv_dy = dpdy(suv_raw);

    let aa = max(fwidth(sd_rrect(in.local_px, half_w, pc.fx_style.z)), 0.75);
    let mode = pc.flags.x;
    let move_speed = length(pc.fx_style.xy);
    let resize_speed = length(pc.filter_info.xy) * 0.5;
    let max_speed = move_speed + resize_speed;
    let is_resizing = resize_speed > 0.45;
    let is_flat = pc.filter_info.z > 0.5;

    // Mode 3: crisp rounded border-only overlay pass drawn on top of window + child subsurfaces.
    if (mode > 2.5) {
        if (max_speed < 1.2) {
            let d = sd_rrect(in.local_px, half_w, pc.fx_style.z);
            let cov = clamp(0.5 - d / aa, 0.0, 1.0);
            let ring = clamp(0.5 - (-d - pc.fx_style.w) / aa, 0.0, 1.0) * select(0.0, pc.border_color.a, pc.fx_style.w > 0.0);
            let a = ring * cov;
            if (a <= 0.001) { discard; }
            return vec4<f32>(pc.border_color.rgb, a);
        }
        let shutter = local_shutter(in.local_px, half_w);
        let jitter = ign(in.clip_pos.xy);
        var a_sum = 0.0;
        var wsum = 0.0;
        for (var i = 0; i < 10; i++) {
            let u = (f32(i) + jitter) / 10.0 - 0.5;
            let w = exp(-2.8 * u * u);
            let pt = in.local_px - shutter * u;
            let d = sd_rrect(pt, half_w, pc.fx_style.z);
            let cov = clamp(0.5 - d / aa, 0.0, 1.0);
            let ring = clamp(0.5 - (-d - pc.fx_style.w) / aa, 0.0, 1.0) * select(0.0, pc.border_color.a, pc.fx_style.w > 0.0);
            a_sum += ring * cov * w;
            wsum += w;
        }
        let a = a_sum / max(wsum, 1e-4);
        if (a <= 0.001) { discard; }
        return vec4<f32>(pc.border_color.rgb, a);
    }

    let preserve_alpha = mode > 0.5;

    // Resizing: keep interior text/content 100% razor sharp, fill any exposed gap with soft
    // edge-clamped bleed from the client buffer, and only shutter-blur the moving outer frame/border/shadow.
    if (is_resizing) {
        let texel = select(
            sample_tilted_crisp(in.local_px, half_w, uv_dx, uv_dy),
            sample_aligned_flat(in.local_px, half_w),
            is_flat,
        );
        let radius = pc.fx_style.z;
        let border_w = pc.fx_style.w;
        let dark = pc.flags.y;
        let focused = pc.flags.z;
        let d_here = sd_rrect(in.local_px, half_w, radius);
        let shutter = local_shutter(in.local_px, half_w);
        let sh_len = length(shutter);

        var edge_cov = clamp(0.5 - d_here / aa, 0.0, 1.0);
        var edge_ring = clamp(0.5 - (-d_here - border_w) / aa, 0.0, 1.0) * select(0.0, pc.border_color.a, border_w > 0.0);
        let sh_off = mix(vec2<f32>(4.0, 6.0), vec2<f32>(6.0, 9.0), focused);
        var edge_sh = clamp(0.5 - sd_rrect(in.local_px - sh_off, half_w, radius) / (aa * 1.6), 0.0, 1.0) * mix(0.12, 0.26, dark) * (1.0 - edge_cov);

        if (sh_len > 0.8 && d_here > -(sh_len + border_w + 4.0) && d_here < (sh_len + 18.0)) {
            let jitter = ign(in.clip_pos.xy);
            var cov_sum = 0.0;
            var ring_sum = 0.0;
            var sh_sum = 0.0;
            var wsum = 0.0;
            for (var i = 0; i < 10; i++) {
                let u = (f32(i) + jitter) / 10.0 - 0.5;
                let w = exp(-2.8 * u * u);
                let pt = in.local_px - shutter * u;
                let d = sd_rrect(pt, half_w, radius);
                let c = clamp(0.5 - d / aa, 0.0, 1.0);
                let r = clamp(0.5 - (-d - border_w) / aa, 0.0, 1.0) * select(0.0, pc.border_color.a, border_w > 0.0);
                let s = clamp(0.5 - sd_rrect(pt - sh_off, half_w, radius) / (aa * 1.6), 0.0, 1.0) * mix(0.12, 0.26, dark) * (1.0 - c);
                cov_sum += c * w;
                ring_sum += r * w;
                sh_sum += s * w;
                wsum += w;
            }
            let inv_w = 1.0 / max(wsum, 1e-4);
            edge_cov = cov_sum * inv_w;
            edge_ring = ring_sum * inv_w;
            edge_sh = sh_sum * inv_w;
        }

        if (preserve_alpha) {
            let a = texel.a * edge_cov;
            if (a <= 0.001) { discard; }
            return vec4<f32>(texel.rgb / max(texel.a, 0.001), a);
        }

        let buf_px = (in.local_px + half_w) - pc.content_info.xy;
        let outside = max(max(-buf_px.x, buf_px.x - buf_size.x), max(-buf_px.y, buf_px.y - buf_size.y));
        let bg_fill = mix(vec3<f32>(0.10, 0.11, 0.14), vec3<f32>(0.055, 0.06, 0.075), dark);
        var rgb: vec3<f32>;
        if (outside > 0.0) {
            let gap = sample_resize_gap(buf_px, buf_size, outside);
            rgb = mix(bg_fill, gap.rgb, gap.a);
        } else {
            rgb = mix(bg_fill, texel.rgb, texel.a);
        }
        rgb = mix(rgb, pc.border_color.rgb, edge_ring);
        let sh_col = vec3<f32>(0.04, 0.05, 0.08);
        let effective_a = max(edge_cov, edge_ring * edge_cov);
        let total_a = effective_a + edge_sh * (1.0 - effective_a);
        if (total_a <= 0.001) { discard; }
        let premul = rgb * effective_a + sh_col * edge_sh * (1.0 - effective_a);
        return vec4<f32>(premul / total_a, total_a);
    }

    if (move_speed < 1.2) {
        let texel = select(
            sample_tilted_crisp(in.local_px, half_w, uv_dx, uv_dy),
            sample_aligned_flat(in.local_px, half_w),
            is_flat,
        );
        let pm = shade_window(in.local_px, half_w, aa, texel, preserve_alpha);
        if (pm.a <= 0.001) { discard; }
        return vec4<f32>(pm.rgb / pm.a, pm.a);
    }

    // Pure window movement: fast full-window 10-tap jittered Gaussian shutter blur.
    let shutter = local_shutter(in.local_px, half_w);
    let jitter = ign(in.clip_pos.xy);
    var pm_sum = vec4<f32>(0.0);
    var wsum = 0.0;
    let taps = 10;
    for (var i = 0; i < taps; i++) {
        let u = (f32(i) + jitter) / f32(taps) - 0.5;
        let w = exp(-2.8 * u * u);
        let pt = in.local_px - shutter * u;
        let texel = sample_aligned_level0(pt, half_w);
        pm_sum += shade_window(pt, half_w, aa, texel, preserve_alpha) * w;
        wsum += w;
    }
    let pm = pm_sum / max(wsum, 1e-4);
    if (pm.a <= 0.001) { discard; }
    return vec4<f32>(pm.rgb / pm.a, pm.a);
}
