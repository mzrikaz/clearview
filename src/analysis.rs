//! Frame analysis: looks at a captured BGRA frame and decides how to correct it.
//!
//! Camcorded screens typically have lifted blacks, dimmed whites, a colour cast
//! (blue/green from the camera's white balance) and muted saturation. We measure
//! per-channel percentiles and mean chroma, then derive shader parameters.

use bytemuck::{Pod, Zeroable};

/// Uniform block shared with `shader.wgsl`. Layout must match exactly (96 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Params {
    /// Black point per channel (r, g, b, unused).
    pub lo: [f32; 4],
    /// White point per channel (r, g, b, unused).
    pub hi: [f32; 4],
    pub gamma: f32,
    pub saturation: f32,
    pub vibrance: f32,
    pub sharpen: f32,
    pub texel: [f32; 2],
    /// 0 = enhanced, 1 = bypass (original), 2 = split compare.
    pub mode: f32,
    /// 0..1 blend between original and enhanced.
    pub strength: f32,
    /// Midtone white-balance gains per channel (r, g, b, unused).
    pub gain: [f32; 4],
    /// Video area inside the captured window, in uv (x0, y0, x1, y1). Outside is left untouched.
    pub rect: [f32; 4],
}

impl Default for Params {
    fn default() -> Self {
        Self {
            lo: [0.0; 4],
            hi: [1.0; 4],
            gamma: 1.0,
            saturation: 1.0,
            vibrance: 0.0,
            sharpen: 0.0,
            texel: [0.0; 2],
            mode: 0.0,
            strength: 1.0,
            gain: [1.0; 4],
            rect: [0.0, 0.0, 1.0, 1.0],
        }
    }
}

/// How hard the auto-correction pushes. Values are user-tunable.
#[derive(Clone, Copy, Debug)]
pub struct Tuning {
    /// 0 = only neutral (luma) levels, 1 = full per-channel white balance.
    pub white_balance: f32,
    /// 0..1 how much of a midtone colour cast to remove (keeps some of the film's grade).
    pub cast_removal: f32,
    pub vibrance: f32,
    pub sharpen: f32,
}

impl Default for Tuning {
    fn default() -> Self {
        Self { white_balance: 0.7, cast_removal: 0.6, vibrance: 0.25, sharpen: 0.45 }
    }
}

fn percentile(hist: &[u32; 256], total: u32, p: f32) -> f32 {
    let target = (total as f32 * p) as u32;
    let mut acc = 0u32;
    for (i, &c) in hist.iter().enumerate() {
        acc += c;
        if acc > target {
            return i as f32 / 255.0;
        }
    }
    1.0
}

/// Analyse a BGRA8 frame. `stride` is bytes per row.
#[cfg(any(test, feature = "dev-tools"))]
pub fn analyze(bgra: &[u8], width: u32, height: u32, stride: u32, tuning: Tuning) -> Params {
    analyze_region(bgra, width, height, stride, tuning, [0.0, 0.0, 1.0, 1.0])
}

/// Analyse only the `rect` (uv) part of the frame — the video, not the player's UI.
pub fn analyze_region(bgra: &[u8], width: u32, height: u32, stride: u32, tuning: Tuning, rect: [f32; 4]) -> Params {
    let x0 = (rect[0] * width as f32) as u32;
    let y0 = (rect[1] * height as f32) as u32;
    let x1 = ((rect[2] * width as f32) as u32).clamp(x0 + 1, width);
    let y1 = ((rect[3] * height as f32) as u32).clamp(y0 + 1, height);
    let (rw, rh) = (x1 - x0, y1 - y0);
    let mut hist = [[0u32; 256]; 4]; // r, g, b, luma
    // Subsample to roughly 40k pixels regardless of resolution.
    let step = (((rw as u64 * rh as u64) / 40_000) as f64).sqrt().max(1.0) as u32;
    let mut total = 0u32;
    for y in (y0..y1).step_by(step as usize) {
        let row = (y * stride) as usize;
        for x in (x0..x1).step_by(step as usize) {
            let i = row + (x * 4) as usize;
            if i + 2 >= bgra.len() {
                continue;
            }
            let (b, g, r) = (bgra[i], bgra[i + 1], bgra[i + 2]);
            hist[0][r as usize] += 1;
            hist[1][g as usize] += 1;
            hist[2][b as usize] += 1;
            let l = (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) as usize;
            hist[3][l.min(255)] += 1;
            total += 1;
        }
    }
    if total == 0 {
        return Params::default();
    }

    let luma_lo = percentile(&hist[3], total, 0.005);
    let luma_hi = percentile(&hist[3], total, 0.995);

    let mut p = Params::default();
    for c in 0..3 {
        let c_lo = percentile(&hist[c], total, 0.005);
        let c_hi = percentile(&hist[c], total, 0.995);
        // Blend neutral levels with per-channel levels: per-channel removes colour casts.
        let mut lo = luma_lo + (c_lo - luma_lo) * tuning.white_balance;
        let mut hi = luma_hi + (c_hi - luma_hi) * tuning.white_balance;
        // Safety rails: never treat bright content as black or dark scenes as white,
        // and never stretch more than ~2.8x (dark movie scenes should stay dark).
        lo = lo.clamp(0.0, 0.25);
        hi = hi.clamp(0.55, 1.0);
        if hi - lo < 0.36 {
            hi = (lo + 0.36).min(1.0);
        }
        p.lo[c] = lo;
        p.hi[c] = hi;
    }

    // Midtone gamma: estimate mean luma after levels and nudge it toward ~0.45.
    let mut sum = 0f64;
    for (i, &c) in hist[3].iter().enumerate() {
        sum += c as f64 * (i as f64 / 255.0);
    }
    let mean = (sum / total as f64) as f32;
    let avg_lo = (p.lo[0] + p.lo[1] + p.lo[2]) / 3.0;
    let avg_hi = (p.hi[0] + p.hi[1] + p.hi[2]) / 3.0;
    let mapped = ((mean - avg_lo) / (avg_hi - avg_lo)).clamp(0.02, 0.98);
    p.gamma = ((0.45f32).ln() / mapped.ln()).clamp(0.85, 1.15);

    // Saturation: measure mean chroma (max-min) in the stretched space.
    let mut chroma_sum = 0f32;
    let mut n = 0f32;
    let mut grey = [0f64; 3];
    let mut grey_n = 0f64;
    for y in (y0..y1).step_by((step * 2) as usize) {
        let row = (y * stride) as usize;
        for x in (x0..x1).step_by((step * 2) as usize) {
            let i = row + (x * 4) as usize;
            if i + 2 >= bgra.len() {
                continue;
            }
            let px = [bgra[i + 2], bgra[i + 1], bgra[i]];
            let mut v = [0f32; 3];
            for c in 0..3 {
                v[c] = ((px[c] as f32 / 255.0 - p.lo[c]) / (p.hi[c] - p.lo[c])).clamp(0.0, 1.0);
            }
            // Ignore near-black pixels: dark backgrounds would make the frame look
            // "colourless" and trigger an oversaturation boost.
            let luma = 0.2126 * v[0] + 0.7152 * v[1] + 0.0722 * v[2];
            if luma < 0.15 {
                continue;
            }
            let chroma = v.iter().cloned().fold(0., f32::max) - v.iter().cloned().fold(1., f32::min);
            chroma_sum += chroma;
            n += 1.0;
            // Near-grey midtones (skin, walls, metal, clouds) reveal the camera's cast;
            // strongly coloured pixels (blue sky, neon) are deliberate and ignored.
            if chroma < 0.3 && luma < 0.9 {
                for c in 0..3 {
                    grey[c] += v[c] as f64;
                }
                grey_n += 1.0;
            }
        }
    }
    if grey_n > 50.0 {
        let m = [grey[0] / grey_n, grey[1] / grey_n, grey[2] / grey_n];
        let avg = (m[0] + m[1] + m[2]) / 3.0;
        for c in 0..3 {
            let full = (avg / m[c].max(1e-3)) as f32;
            p.gain[c] = full.powf(tuning.cast_removal).clamp(0.8, 1.25);
        }
        // Keep overall brightness: normalise so the luma-weighted gain is 1.
        let lg = 0.2126 * p.gain[0] + 0.7152 * p.gain[1] + 0.0722 * p.gain[2];
        for c in 0..3 {
            p.gain[c] /= lg;
        }
    }
    let mean_chroma = if n > 0.0 { chroma_sum / n } else { 0.25 };
    p.saturation = (0.25 / mean_chroma.max(0.01)).clamp(1.0, 1.3);
    p.vibrance = tuning.vibrance;
    p.sharpen = tuning.sharpen;
    p.texel = [1.0 / width as f32, 1.0 / height as f32];
    p.rect = rect;
    p
}

/// Exponential smoothing so corrections don't flicker between frames.
pub fn smooth(prev: &Params, next: &Params, alpha: f32) -> Params {
    let lerp = |a: f32, b: f32| a + (b - a) * alpha;
    let mut out = *next;
    for c in 0..4 {
        out.lo[c] = lerp(prev.lo[c], next.lo[c]);
        out.hi[c] = lerp(prev.hi[c], next.hi[c]);
    }
    out.gamma = lerp(prev.gamma, next.gamma);
    out.saturation = lerp(prev.saturation, next.saturation);
    for c in 0..4 {
        out.gain[c] = lerp(prev.gain[c], next.gain[c]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = f(x, y);
                v.extend_from_slice(&[b, g, r, 255]);
            }
        }
        v
    }

    #[test]
    fn washed_out_frame_gets_stretched() {
        // Grey ramp squeezed into 60..180: lifted blacks, dim whites.
        let data = frame(256, 64, |x, _| {
            let v = 60 + (x * 120 / 255) as u8;
            [v, v, v]
        });
        let p = analyze(&data, 256, 64, 256 * 4, Tuning::default());
        assert!(p.lo[0] > 0.2 && p.lo[0] <= 0.25, "lo={}", p.lo[0]);
        assert!(p.hi[0] < 0.72, "hi={}", p.hi[0]);
    }

    #[test]
    fn blue_cast_is_reduced() {
        // Neutral ramp with blue lifted and red reduced.
        let data = frame(256, 64, |x, _| {
            let v = x as u8;
            [(v as f32 * 0.8) as u8, v, (40 + (v as u32 * 215 / 255)) as u8]
        });
        let p = analyze(&data, 256, 64, 256 * 4, Tuning::default());
        // Blue black point raised, red white point lowered → cast pulled back to neutral.
        assert!(p.lo[2] > p.lo[1]);
        assert!(p.hi[0] < p.hi[1]);
    }

    #[test]
    fn yellow_midtone_cast_is_neutralised() {
        // Neutral black and white extremes (like subtitles), yellowish midtones.
        let data = frame(256, 64, |x, y| {
            if y < 4 {
                return [255, 255, 255];
            }
            if y > 60 {
                return [0, 0, 0];
            }
            let v = 60 + (x as u32 * 140 / 255);
            [(v as f32 * 1.15).min(255.) as u8, (v as f32 * 1.08) as u8, (v as f32 * 0.75) as u8]
        });
        let p = analyze(&data, 256, 64, 256 * 4, Tuning::default());
        assert!(p.gain[2] > 1.05, "blue should be boosted: {:?}", p.gain);
        assert!(p.gain[0] < 1.0, "red should be reduced: {:?}", p.gain);
    }

    #[test]
    fn dark_scene_is_not_overstretched() {
        let data = frame(128, 64, |x, _| {
            let v = (x / 8) as u8; // 0..15
            [v, v, v]
        });
        let p = analyze(&data, 128, 64, 128 * 4, Tuning::default());
        assert!(p.hi[0] >= 0.55, "dark scene must keep white point high");
    }
}

/// Finds the moving (video) part of a player window by watching which areas change
/// between frames. Static UI — title bars, buttons, progress bars, page text — is excluded.
pub struct VideoArea {
    prev: Vec<f32>,
    activity: Vec<f32>,
    gw: usize,
    gh: usize,
    updates: u32,
    /// Recent UI-trim results; the union of these is used so one odd frame can't shrink it.
    history: std::collections::VecDeque<[f32; 4]>,
    size: (u32, u32),
    pub rect: [f32; 4],
}

impl VideoArea {
    const GW: usize = 96;
    const GH: usize = 54;

    pub fn new() -> Self {
        Self {
            prev: vec![],
            activity: vec![0.0; Self::GW * Self::GH],
            gw: Self::GW,
            gh: Self::GH,
            updates: 0,
            history: Default::default(),
            size: (0, 0),
            rect: [0.0, 0.0, 1.0, 1.0],
        }
    }

    /// Feed a frame; returns true if the detected rect changed.
    pub fn update(&mut self, bgra: &[u8], width: u32, height: u32, stride: u32) -> bool {
        let (gw, gh) = (self.gw, self.gh);
        let mut cur = vec![0f32; gw * gh];
        for gy in 0..gh {
            let y = ((gy as f32 + 0.5) / gh as f32 * height as f32) as u32;
            for gx in 0..gw {
                let x = ((gx as f32 + 0.5) / gw as f32 * width as f32) as u32;
                let i = (y * stride + x * 4) as usize;
                if i + 2 < bgra.len() {
                    cur[gy * gw + gx] = (0.0722 * bgra[i] as f32 + 0.7152 * bgra[i + 1] as f32 + 0.2126 * bgra[i + 2] as f32) / 255.0;
                }
            }
        }
        if self.prev.len() != cur.len() {
            // First frame: no motion history yet, start from the static-UI estimate.
            self.prev = cur;
            self.rect = static_rect(bgra, width, height, stride);
            return true;
        }
        for (k, a) in self.activity.iter_mut().enumerate() {
            // Long memory (~10 s) so still moments inside the video don't shrink the area.
            *a = *a * 0.995 + (cur[k] - self.prev[k]).abs();
        }
        self.prev = cur;

        let active = |gx: usize, gy: usize| self.activity[gy * gw + gx] > 0.05;
        // A row/column counts as video if a meaningful share of its cells move.
        let row_on: Vec<bool> = (0..gh).map(|gy| (0..gw).filter(|&gx| active(gx, gy)).count() > gw / 10).collect();
        let col_on: Vec<bool> = (0..gw).map(|gx| (0..gh).filter(|&gy| active(gx, gy)).count() > gh / 10).collect();
        let motion = match (
            row_on.iter().position(|&b| b),
            row_on.iter().rposition(|&b| b),
            col_on.iter().position(|&b| b),
            col_on.iter().rposition(|&b| b),
        ) {
            // Need a substantial area before trusting it (a blinking cursor is not a video).
            (Some(r0), Some(r1), Some(c0), Some(c1)) if (r1 - r0 + 1) * (c1 - c0 + 1) >= gw * gh / 10 => {
                Some((r0, r1, c0, c1))
            }
            _ => None,
        };
        self.updates += 1;
        // Primary: trim the player's flat UI bars. Always covers the whole picture,
        // including dark or still parts of it.
        if self.size != (width, height) {
            self.history.clear();
            self.size = (width, height);
        }
        self.history.push_back(static_rect(bgra, width, height, stride));
        if self.history.len() > 90 {
            self.history.pop_front();
        }
        let mut rect = self.history.iter().fold([1.0f32, 1.0, 0.0, 0.0], |a, r| {
            [a[0].min(r[0]), a[1].min(r[1]), a[2].max(r[2]), a[3].max(r[3])]
        });
        // Secondary: once we have a few seconds of motion history, if the moving area is
        // clearly smaller (a video embedded in a web page), shrink to it.
        if let Some((r0, r1, c0, c1)) = motion {
            let m = [
                c0.saturating_sub(1) as f32 / gw as f32,
                r0.saturating_sub(1) as f32 / gh as f32,
                ((c1 + 2).min(gw)) as f32 / gw as f32,
                ((r1 + 2).min(gh)) as f32 / gh as f32,
            ];
            let area = |r: &[f32; 4]| (r[2] - r[0]) * (r[3] - r[1]);
            if self.updates > 100 && area(&m) < 0.7 * area(&rect) {
                rect = [rect[0].max(m[0]), rect[1].max(m[1]), rect[2].min(m[2]), rect[3].min(m[3])];
            }
        }
        let changed = rect.iter().zip(self.rect).any(|(a, b)| (a - b).abs() > 0.01);
        if changed {
            self.rect = rect;
        }
        changed
    }
}

/// How "UI-like" a line of samples is: the fraction of neighbouring samples that are
/// (nearly) identical. UI is made of flat blocks (bars, buttons, progress tracks), so this
/// is ~1.0; camcorded video is noisy and textured, so it is much lower.
fn flatness(samples: &mut [u8]) -> f32 {
    if samples.len() < 2 {
        return 1.0;
    }
    let same = samples.windows(2).filter(|p| (p[0] as i32 - p[1] as i32).abs() <= 2).count();
    same as f32 / (samples.len() - 1) as f32
}

/// Trim uniform bars (title bars, control bars, letterboxing) from each edge.
/// Camcorded video is noisy, so its rows are never this uniform.
pub fn static_rect(bgra: &[u8], width: u32, height: u32, stride: u32) -> [f32; 4] {
    let luma = |x: u32, y: u32| {
        let i = (y * stride + x * 4) as usize;
        if i + 2 >= bgra.len() {
            return 0u8;
        }
        ((bgra[i] as u32 * 18 + bgra[i + 1] as u32 * 183 + bgra[i + 2] as u32 * 54) >> 8) as u8
    };
    const N: u32 = 200;
    // A UI line is flat AND not dark: dark flat lines are letterboxing or dark scenery,
    // which are safe (and better) to keep inside the enhanced area.
    let is_ui = |mut v: Vec<u8>| {
        let mean = v.iter().map(|&x| x as u32).sum::<u32>() / v.len() as u32;
        mean > 40 && flatness(&mut v) > 0.85
    };
    let row_flat = |y: u32| is_ui((0..N).map(|k| luma(k * width / N, y)).collect());
    let col_flat = |x: u32| is_ui((0..N).map(|k| luma(x, k * height / N)).collect());
    let ystep = (height / 270).max(1);
    let xstep = (width / 480).max(1);
    let mut y0 = 0;
    while y0 < height / 3 && row_flat(y0) {
        y0 += ystep;
    }
    let mut y1 = height - 1;
    while y1 > height * 2 / 3 && row_flat(y1) {
        y1 -= ystep;
    }
    let mut x0 = 0;
    while x0 < width / 3 && col_flat(x0) {
        x0 += xstep;
    }
    let mut x1 = width - 1;
    while x1 > width * 2 / 3 && col_flat(x1) {
        x1 -= xstep;
    }
    [x0 as f32 / width as f32, y0 as f32 / height as f32, (x1 + 1) as f32 / width as f32, (y1 + 1) as f32 / height as f32]
}

#[cfg(test)]
mod area_tests {
    use super::*;

    #[test]
    fn finds_moving_region_inside_static_ui() {
        let (w, h) = (400u32, 300u32);
        let mut va = VideoArea::new();
        // A web page: static but textured (text-like) content around an embedded video.
        let page = |x: u32, y: u32| if (x / 3 + y / 7) % 5 == 0 { 30u8 } else { 235u8 };
        for t in 0..130u32 {
            let mut f = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                for x in 0..w {
                    let i = ((y * w + x) * 4) as usize;
                    let v = page(x, y);
                    f[i..i + 3].copy_from_slice(&[v, v, v]);
                }
            }
            for y in 60..240u32 {
                for x in 40..360u32 {
                    // moving, noisy "video"
                    let v = ((x.wrapping_mul(2654435761) ^ y.wrapping_mul(40503) ^ t.wrapping_mul(97)) >> 3) as u8;
                    let i = ((y * w + x) * 4) as usize;
                    f[i] = v;
                    f[i + 1] = v;
                    f[i + 2] = v;
                }
            }
            va.update(&f, w, h, w * 4);
        }
        let r = va.rect;
        assert!((r[0] - 0.1).abs() < 0.03 && (r[2] - 0.9).abs() < 0.03, "{r:?}");
        assert!((r[1] - 0.2).abs() < 0.04 && (r[3] - 0.8).abs() < 0.04, "{r:?}");
    }

    #[test]
    fn paused_video_trims_flat_ui_bars() {
        let (w, h) = (400u32, 300u32);
        let mut f = vec![220u8; (w * h * 4) as usize];
        // Noisy "video" between rows 30..250, flat UI above and below.
        let mut seed = 1u32;
        for y in 30..250 {
            for x in 0..w {
                seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                let v = (seed >> 16) as u8;
                let i = ((y * w + x) * 4) as usize;
                f[i..i + 3].copy_from_slice(&[v, v, v]);
            }
        }
        let r = static_rect(&f, w, h, w * 4);
        assert!((r[1] - 0.1).abs() < 0.02 && (r[3] - 250.0 / 300.0).abs() < 0.02, "{r:?}");
        assert!(r[0] < 0.01 && r[2] > 0.99, "{r:?}");
    }
}
