// Head-anchored swept shutter-blur cursor:
// Keeps the crisp cursor head pinned dead-center on `pc.pos` at all speeds (zero lag
// against app-rendered cursors) with a seamless tapered motion-blur ribbon trailing behind.

struct CursorParams {
    pos: vec2<f32>,
    prev_pos: vec2<f32>,
    size: vec2<f32>,
    resolution: vec2<f32>,
    radius: f32,
    _pad: f32,
};
var<immediate> pc: CursorParams;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) px: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    let half_ext = pc.size * 0.5 + vec2<f32>(6.0);
    let bmin = min(pc.pos, pc.prev_pos) - half_ext;
    let bmax = max(pc.pos, pc.prev_pos) + half_ext;
    let corner = vec2<f32>(f32((vid << 1u) & 2u) * 0.5, f32(vid & 2u) * 0.5);
    let px = mix(bmin, bmax, corner);
    let ndc = (px / max(pc.resolution, vec2<f32>(1.0))) * 2.0 - 1.0;
    return VsOut(vec4<f32>(ndc, 0.0, 1.0), px);
}

fn sd_rrect(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let cr = min(r, min(b.x, b.y));
    let q = abs(p) - b + cr;
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0))) - cr;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let hb = pc.size * 0.5;
    let vel = pc.pos - pc.prev_pos;
    let speed = length(vel);
    let head_d = sd_rrect(in.px - pc.pos, hb, pc.radius);
    let aa = max(fwidth(head_d), 0.6);
    let head_a = clamp(0.5 - head_d / aa, 0.0, 1.0);

    if (speed < 0.75) {
        if (head_a <= 0.002) { discard; }
        return vec4<f32>(head_a);
    }

    // Swept capsule strictly behind `pc.pos` (u = 0 at tail `prev_pos`, u = speed at head `pos`).
    let dir = vel / speed;
    let rel = in.px - pc.prev_pos;
    let u = dot(rel, dir);
    let u_clamped = clamp(u, 0.0, speed);
    let cap_rel = rel - dir * u_clamped;
    let t = clamp(u / max(speed, 1e-4), 0.0, 1.0);

    // Taper smoothly from 0.60x radius at the tail to 1.0x radius right inside the head.
    let r = min(hb.x, hb.y);
    let taper_r = r * mix(0.60, 1.0, smoothstep(0.0, 0.85, t));
    let trail_d = length(cap_rel) - taper_r;
    let aa_t = max(fwidth(trail_d), 0.75);
    let trail_cov = clamp(0.5 - trail_d / aa_t, 0.0, 1.0);

    // NaN-free t^1.5 shutter falloff fading seamlessly from full opacity at `pc.pos` to 0 at tail.
    let trail_strength = smoothstep(0.75, 6.0, speed);
    let tail_fade = t * sqrt(t);
    let trail_a = trail_cov * tail_fade * trail_strength;

    // Union with `max` keeps the head 100% locked on `pc.pos` with zero seam or double-inversion.
    let a = max(head_a, trail_a);
    if (a <= 0.002) { discard; }
    return vec4<f32>(a);
}
