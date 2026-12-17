// ClearView pre-pass: deflicker + motion-adaptive temporal denoise.
//
// Output goes into a history texture that is fed back next frame. Where the picture is
// still, each new frame is blended with the history (grain averages out over several
// frames); where something moves, the new frame is used as-is, so motion never ghosts.

struct Dn {
    rect: vec4<f32>,
    texel: vec2<f32>,
    // 0 = off, 1 = full.
    strength: f32,
    // 1 on the first frame / after a scene cut: start the history fresh.
    reset: f32,
    // 96 per-band deflicker gains, packed 4 per vec4.
    gains: array<vec4<f32>, 24>,
};

@group(0) @binding(0) var cur_tex: texture_2d<f32>;
@group(0) @binding(1) var prev_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> D: Dn;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VsOut {
    var xy = array<vec2<f32>, 6>(
        vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0),
        vec2(-1.0, 1.0), vec2(1.0, -1.0), vec2(1.0, 1.0),
    );
    var o: VsOut;
    let p = xy[i];
    o.pos = vec4(p, 0.0, 1.0);
    o.uv = vec2((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    return o;
}

fn gain_at(i: i32) -> f32 {
    let j = clamp(i, 0, 95);
    return D.gains[j / 4][j % 4];
}

// Deflicker gain for this row: linear interpolation between band centres.
fn row_gain(uv: vec2<f32>) -> f32 {
    let t = (uv.y - D.rect.y) / max(D.rect.w - D.rect.y, 1e-4);
    if (t < 0.0 || t > 1.0) {
        return 1.0;
    }
    let f = t * 96.0 - 0.5;
    let i = i32(floor(f));
    return mix(gain_at(i), gain_at(i + 1), fract(f));
}

fn cur(uv: vec2<f32>, dx: f32, dy: f32) -> vec3<f32> {
    return textureSampleLevel(cur_tex, samp, uv + vec2(dx, dy) * D.texel, 0.0).rgb;
}

fn prev(uv: vec2<f32>, dx: f32, dy: f32) -> vec3<f32> {
    return textureSampleLevel(prev_tex, samp, uv + vec2(dx, dy) * D.texel, 0.0).rgb;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let uv = in.uv;
    let c0 = cur(uv, 0.0, 0.0);
    let inside = all(uv >= D.rect.xy) && all(uv <= D.rect.zw);
    if (!inside) {
        return vec4(c0, 1.0);
    }
    let g = row_gain(uv);
    let c = clamp(c0 * g, vec3(0.0), vec3(1.0));
    if (D.strength <= 0.0) {
        return vec4(c, 1.0);
    }

    // Spatial: 3x3 edge-preserving average (neighbours that differ a lot, i.e. real
    // edges, get little weight). Also gives a clean local mean for motion detection.
    var acc = c;
    var wsum = 1.0;
    var box_c = c;
    var box_p = prev(uv, 0.0, 0.0);
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            if (x == 0 && y == 0) {
                continue;
            }
            let n = clamp(cur(uv, f32(x), f32(y)) * g, vec3(0.0), vec3(1.0));
            let d = n - c;
            let w = exp(-dot(d, d) / 0.006);
            acc += n * w;
            wsum += w;
            box_c += n;
            box_p += prev(uv, f32(x), f32(y));
        }
    }
    let spatial = acc / wsum;
    let cs = mix(c, spatial, 0.6 * D.strength);
    if (D.reset > 0.5) {
        return vec4(cs, 1.0);
    }

    // Temporal: compare local means (robust to grain) of this frame and the history.
    let diff = abs(box_c - box_p) / 9.0;
    let motion = smoothstep(0.02, 0.07, max(diff.r, max(diff.g, diff.b)));
    // Still: keep ~80% history (≈5-frame average). Moving: take the new frame.
    let alpha = mix(mix(1.0, 0.2, D.strength), 1.0, motion);
    let p = prev(uv, 0.0, 0.0);
    // Never let history pull a pixel far from the current frame (no smearing).
    let lo = min(c, spatial) - vec3(0.03);
    let hi = max(c, spatial) + vec3(0.03);
    let out = mix(clamp(p, lo, hi), cs, alpha);
    return vec4(out, 1.0);
}
