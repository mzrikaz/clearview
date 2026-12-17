// ClearView enhancement shader: adaptive sharpen -> levels/white balance -> gamma -> vibrance/saturation.

struct Params {
    lo: vec4<f32>,
    hi: vec4<f32>,
    gamma: f32,
    saturation: f32,
    vibrance: f32,
    sharpen: f32,
    texel: vec2<f32>,
    mode: f32,
    strength: f32,
    gain: vec4<f32>,
    rect: vec4<f32>,
};

@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var<uniform> P: Params;
// Denoised + deflickered frame from the pre-pass (same size as src).
@group(0) @binding(3) var den: texture_2d<f32>;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VsOut {
    // Two triangles covering the viewport; uv origin top-left.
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

fn tap(uv: vec2<f32>, dx: f32, dy: f32) -> vec3<f32> {
    return textureSampleLevel(den, samp, uv + vec2(dx, dy) * P.texel, 0.0).rgb;
}

// Contrast-adaptive sharpening (after AMD FidelityFX CAS): sharpens soft detail
// but backs off on already high-contrast edges, so it avoids halos and doesn't blow up moiré too much.
fn cas(uv: vec2<f32>, c: vec3<f32>) -> vec3<f32> {
    let n = tap(uv, 0.0, -1.0);
    let s = tap(uv, 0.0, 1.0);
    let e = tap(uv, 1.0, 0.0);
    let w = tap(uv, -1.0, 0.0);
    let mn = min(c, min(min(n, s), min(e, w)));
    let mx = max(c, max(max(n, s), max(e, w)));
    let amp = sqrt(clamp(min(mn, 1.0 - mx) / max(mx, vec3(1e-4)), vec3(0.0), vec3(1.0)));
    let peak = -1.0 / mix(8.0, 5.0, clamp(P.sharpen, 0.0, 1.0));
    let wt = amp * peak;
    let rcp = 1.0 / (1.0 + 4.0 * wt);
    return clamp((c + (n + s + e + w) * wt) * rcp, vec3(0.0), vec3(1.0));
}

fn grade(c0: vec3<f32>) -> vec3<f32> {
    // Per-channel levels (fixes casts) blended to neutral levels near white, so
    // subtitles, light greys and player UI never pick up a tint.
    let per_ch = clamp((c0 - P.lo.rgb) / max(P.hi.rgb - P.lo.rgb, vec3(0.05)), vec3(0.0), vec3(1.0));
    let nlo = (P.lo.r + P.lo.g + P.lo.b) / 3.0;
    let nhi = (P.hi.r + P.hi.g + P.hi.b) / 3.0;
    let neutral = clamp((c0 - vec3(nlo)) / max(nhi - nlo, 0.05), vec3(0.0), vec3(1.0));
    let lum0 = dot(neutral, vec3(0.2126, 0.7152, 0.0722));
    let hl = smoothstep(0.7, 0.95, lum0);
    var c = mix(per_ch, neutral, hl);
    // Midtone cast removal; also fades out toward white.
    let g = mix(P.gain.rgb, vec3(1.0), hl);
    c = clamp(c * g, vec3(0.0), vec3(1.0));
    c = pow(c, vec3(P.gamma));
    let l = dot(c, vec3(0.2126, 0.7152, 0.0722));
    let chroma = max(c.r, max(c.g, c.b)) - min(c.r, min(c.g, c.b));
    // Vibrance boosts muted colours more than already-saturated ones.
    // Ease off in highlights so bright skin / clouds don't clip into flat blobs.
    let s = mix(P.saturation * (1.0 + P.vibrance * (1.0 - chroma)), 1.0, smoothstep(0.7, 1.0, l));
    return clamp(vec3(l) + (c - vec3(l)) * s, vec3(0.0), vec3(1.0));
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let orig = textureSampleLevel(src, samp, in.uv, 0.0).rgb;
    // Only the detected video area is enhanced; player UI passes through untouched.
    // The edge is feathered over a few pixels so no hard seam can show.
    let feather = P.texel * 6.0;
    let inside = smoothstep(P.rect.xy, P.rect.xy + feather, in.uv) * (vec2(1.0) - smoothstep(P.rect.zw - feather, P.rect.zw, in.uv));
    let mask = inside.x * inside.y;
    if (mask <= 0.0) {
        return vec4(orig, 1.0);
    }
    if (P.mode > 0.5 && P.mode < 1.5) {
        return vec4(orig, 1.0);
    }
    let mid = (P.rect.x + P.rect.z) * 0.5;
    if (P.mode > 1.5) {
        // Split compare: left original, right enhanced, thin divider.
        if (abs(in.uv.x - mid) < P.texel.x * 1.5) {
            return vec4(1.0, 1.0, 1.0, 1.0);
        }
        if (in.uv.x < mid) {
            return vec4(orig, 1.0);
        }
    }
    var c = textureSampleLevel(den, samp, in.uv, 0.0).rgb;
    if (P.sharpen > 0.0) {
        c = cas(in.uv, c);
    }
    c = grade(c);
    return vec4(mix(orig, c, P.strength * mask), 1.0);
}
