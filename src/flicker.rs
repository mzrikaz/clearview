//! Deflicker: removes the brightness "blink" and rolling "wave" bands you get when a
//! camera films a screen (the screen's refresh and the camera shutter drift in and out of
//! phase, so whole frames or horizontal bands get brighter/darker several times a second).
//!
//! Method: split the video area into horizontal bands and track each band's brightness over
//! time. Real content changes slowly or with scene cuts; flicker is a fast oscillation around
//! the trend, and its banding is smooth top-to-bottom. So per band we compute
//! `trend / current`, smooth that vertically (bands from flicker are wide and smooth; picture
//! detail is not), clamp it, and the shader multiplies each row by the interpolated gain.

pub const BANDS: usize = 96;

pub struct Deflicker {
    trend: Vec<f32>,
    pub gains: [f32; BANDS],
    frames: u32,
}

/// Mean luma (0..1) of each horizontal band inside `rect` (uv).
pub fn band_means(bgra: &[u8], width: u32, height: u32, stride: u32, rect: [f32; 4]) -> [f32; BANDS] {
    let x0 = (rect[0] * width as f32) as u32;
    let x1 = ((rect[2] * width as f32) as u32).min(width);
    let y0 = (rect[1] * height as f32) as u32;
    let y1 = ((rect[3] * height as f32) as u32).min(height);
    let mut out = [0f32; BANDS];
    if x1 <= x0 + 8 || y1 <= y0 + BANDS as u32 {
        return out;
    }
    let xstep = ((x1 - x0) / 96).max(1);
    let rows_per_band = (y1 - y0) as f32 / BANDS as f32;
    for (b, o) in out.iter_mut().enumerate() {
        let ys = y0 + (b as f32 * rows_per_band) as u32;
        let ye = (y0 + ((b + 1) as f32 * rows_per_band) as u32).min(y1);
        let ystep = ((ye - ys) / 4).max(1);
        let (mut sum, mut n) = (0f32, 0f32);
        for y in (ys..ye).step_by(ystep as usize) {
            let row = (y * stride) as usize;
            for x in (x0..x1).step_by(xstep as usize) {
                let i = row + (x * 4) as usize;
                if i + 2 < bgra.len() {
                    sum += 0.0722 * bgra[i] as f32 + 0.7152 * bgra[i + 1] as f32 + 0.2126 * bgra[i + 2] as f32;
                    n += 1.0;
                }
            }
        }
        *o = if n > 0.0 { sum / n / 255.0 } else { 0.0 };
    }
    out
}

#[cfg(any(test, feature = "dev-tools"))]
/// Smooth a band profile with a wide triangular kernel (keeps only slow top-to-bottom shapes).
fn smooth_vertical(v: &[f32; BANDS], radius: usize) -> [f32; BANDS] {
    let mut out = [0f32; BANDS];
    for i in 0..BANDS {
        let (mut s, mut w) = (0f32, 0f32);
        for j in i.saturating_sub(radius)..(i + radius + 1).min(BANDS) {
            let k = (radius + 1 - i.abs_diff(j)) as f32;
            s += v[j] * k;
            w += k;
        }
        out[i] = s / w;
    }
    out
}

impl Deflicker {
    pub fn new() -> Self {
        Self { trend: vec![], gains: [1.0; BANDS], frames: 0 }
    }

    /// Feed the band means of a new frame; updates `gains`.
    pub fn update(&mut self, means: &[f32; BANDS]) {
        self.frames += 1;
        let valid = |m: f32, t: f32| m > 0.02 && t > 0.02;
        let frame_mean = means.iter().sum::<f32>() / BANDS as f32;
        let trend_mean = if self.trend.is_empty() { 0.0 } else { self.trend.iter().sum::<f32>() / BANDS as f32 };
        // Scene cut / first frame: restart the trend instead of fighting a real change.
        let cut = self.trend.is_empty() || (frame_mean - trend_mean).abs() > 0.15 * trend_mean.max(0.05);
        if cut {
            self.trend = means.to_vec();
            self.gains = [1.0; BANDS];
            return;
        }
        // Per-band deviation from its recent trend (~0.25 s, longer than one flicker cycle).
        let mut r = [0f32; BANDS];
        let mut w = [0f32; BANDS];
        for b in 0..BANDS {
            if valid(means[b], self.trend[b]) {
                r[b] = means[b] / self.trend[b] - 1.0;
                w[b] = 1.0;
            }
        }
        for (t, &m) in self.trend.iter_mut().zip(means) {
            *t += (m - *t) * 0.12;
        }
        let wsum: f32 = w.iter().sum();
        if wsum < 8.0 {
            self.gains = [1.0; BANDS];
            return;
        }
        // 1) Whole-frame blink.
        let dc = (0..BANDS).map(|b| r[b] * w[b]).sum::<f32>() / wsum;
        // 2) Rolling bands: least-squares fit of low-order stripes (1..4 cycles per picture
        //    height). Flicker bands are exactly this shape; picture content mostly isn't, so
        //    only the stripe pattern is cancelled.
        let mut fit = [0f32; BANDS];
        for k in 1..=4 {
            let (mut cs, mut sn, mut cc, mut ss) = (0f32, 0f32, 0f32, 0f32);
            for b in 0..BANDS {
                let ph = std::f32::consts::TAU * k as f32 * (b as f32 + 0.5) / BANDS as f32;
                let (sb, cb) = ph.sin_cos();
                cs += w[b] * (r[b] - dc) * cb;
                sn += w[b] * (r[b] - dc) * sb;
                cc += w[b] * cb * cb;
                ss += w[b] * sb * sb;
            }
            let (a, bcoef) = (cs / cc.max(1e-3), sn / ss.max(1e-3));
            for (b, f) in fit.iter_mut().enumerate() {
                let ph = std::f32::consts::TAU * k as f32 * (b as f32 + 0.5) / BANDS as f32;
                *f += a * ph.cos() + bcoef * ph.sin();
            }
        }
        for b in 0..BANDS {
            self.gains[b] = (1.0 / (1.0 + dc.clamp(-0.1, 0.1) + fit[b])).clamp(0.88, 1.14);
        }
    }
}

#[cfg(any(test, feature = "dev-tools"))]
/// Flicker strength of a sequence of band profiles: average frame-to-frame relative change of
/// the smooth (wave) component, in percent. 0 = rock steady.
pub fn flicker_score(frames: &[[f32; BANDS]]) -> f32 {
    if frames.len() < 3 {
        return 0.0;
    }
    let mut total = 0f32;
    let mut n = 0f32;
    for w in frames.windows(2) {
        let a = smooth_vertical(&w[0], 4);
        let b = smooth_vertical(&w[1], 4);
        for i in 0..BANDS {
            if a[i] > 0.03 {
                total += ((b[i] - a[i]) / a[i]).abs();
                n += 1.0;
            }
        }
    }
    100.0 * total / n.max(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Static picture with a rolling sinusoidal band + global blink, like a filmed screen.
    fn flickery(t: usize) -> [f32; BANDS] {
        let mut m = [0f32; BANDS];
        for (b, v) in m.iter_mut().enumerate() {
            let content = 0.3 + 0.3 * (b as f32 / BANDS as f32);
            let wave = 0.03 * ((b as f32 / BANDS as f32) * 6.28 * 2.5 - t as f32 * 1.1).sin();
            let blink = 0.02 * (t as f32 * 2.1).sin();
            *v = content * (1.0 + wave + blink);
        }
        m
    }

    #[test]
    fn removes_most_of_the_wave_and_blink() {
        let mut d = Deflicker::new();
        let mut raw = vec![];
        let mut fixed = vec![];
        for t in 0..120 {
            let m = flickery(t);
            d.update(&m);
            raw.push(m);
            let mut c = m;
            for b in 0..BANDS {
                c[b] *= d.gains[b];
            }
            if t > 30 {
                fixed.push(c);
            }
        }
        let before = flicker_score(&raw[31..]);
        let after = flicker_score(&fixed);
        assert!(after < before * 0.45, "before {before:.2}% after {after:.2}%");
    }

    #[test]
    fn leaves_steady_video_alone() {
        let mut d = Deflicker::new();
        let steady = flickery(0).map(|v| v); // same profile every frame
        for _ in 0..60 {
            d.update(&steady);
        }
        assert!(d.gains.iter().all(|g| (g - 1.0).abs() < 1e-3));
    }
}

/// `clearview probe <window>`: record ~6 s of the playing video and report how much it
/// blinks/waves, how much the deflicker would remove, and how steady ClearView's grading is.
#[cfg(all(target_os = "macos", feature = "dev-tools"))]
pub fn probe(query: &str) -> anyhow::Result<()> {
    use crate::capture;
    use std::sync::{Arc, Mutex};
    // ScreenCaptureKit streams need the app's window-server connection set up.
    let mtm = objc2::MainThreadMarker::new().expect("probe must run on the main thread");
    let _app = objc2_app_kit::NSApplication::sharedApplication(mtm);
    let target = capture::find(query)?;
    let info = capture::target_info(&target);
    println!("Probing {} — \"{}\" for 6 s (keep the video playing)…", info.app, info.title);
    let shared: capture::Shared = Default::default();
    let log: Arc<Mutex<Vec<([f32; BANDS], f32, f32)>>> = Default::default();
    let (s2, l2) = (shared.clone(), log.clone());
    let stream = capture::start(
        &target,
        (info.w * 2.0) as u32,
        (info.h * 2.0) as u32,
        shared.clone(),
        move || {
            let Ok(f) = s2.lock() else { return };
            if std::env::var("CLEARVIEW_DEBUG").is_ok() {
                eprintln!("frame {}x{} stride {} bytes {} (need {})", f.width, f.height, f.stride, f.data.len(), f.stride as usize * f.height as usize);
            }
            let m = band_means(&f.data, f.width, f.height, f.stride, f.params.rect);
            let lvl = (f.params.hi[0] + f.params.hi[1] + f.params.hi[2] - f.params.lo[0] - f.params.lo[1] - f.params.lo[2]) / 3.0;
            l2.lock().unwrap().push((m, f.params.gamma, lvl));
        },
        |e| eprintln!("capture error: {e}"),
    )?;
    std::thread::sleep(std::time::Duration::from_secs(6));
    let _ = stream.stop_capture();
    let log = log.lock().unwrap();
    // Skip the first second (video-area detection settling).
    let data: Vec<_> = log.iter().skip(log.len() / 6).cloned().collect();
    if data.len() < 30 {
        println!("Only {} frames captured — is the video playing?", data.len());
        return Ok(());
    }
    // Drop duplicate frames (capture runs faster than the video's own frame rate).
    let raw: Vec<[f32; BANDS]> = data
        .iter()
        .map(|d| d.0)
        .fold(Vec::<[f32; BANDS]>::new(), |mut v, m| {
            if v.last() != Some(&m) {
                v.push(m);
            }
            v
        });
    if let Ok(path) = std::env::var("CLEARVIEW_PROBE_CSV") {
        let mut csv = String::new();
        for m in &raw {
            csv += &m.iter().map(|x| format!("{x:.5}")).collect::<Vec<_>>().join(",");
            csv += "\n";
        }
        std::fs::write(path, csv)?;
    }
    let mut d = Deflicker::new();
    let fixed: Vec<[f32; BANDS]> = raw
        .iter()
        .map(|m| {
            d.update(m);
            let mut c = *m;
            for b in 0..BANDS {
                c[b] *= d.gains[b];
            }
            c
        })
        .collect();
    let jitter = |xs: Vec<f32>| xs.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f32>() / (xs.len() - 1) as f32;
    let gamma_j = jitter(data.iter().map(|d| d.1).collect());
    let level_j = jitter(data.iter().map(|d| d.2).collect());
    println!("unique video frames: {} (~{:.0} fps)", raw.len(), raw.len() as f32 / 5.0);
    println!("source flicker (blink + wave): {:.2}% change per frame", flicker_score(&raw));
    println!("after deflicker:               {:.2}% change per frame", flicker_score(&fixed));
    println!("ClearView grading jitter:      gamma {:.4}/frame, levels {:.4}/frame", gamma_j, level_j);
    Ok(())
}

#[cfg(feature = "dev-tools")]
/// `clearview replay <csv>`: re-run the deflicker on band data saved by `probe`.
pub fn replay(path: &str) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let raw: Vec<[f32; BANDS]> = text
        .lines()
        .filter_map(|l| {
            let v: Vec<f32> = l.split(',').filter_map(|x| x.parse().ok()).collect();
            v.try_into().ok()
        })
        .collect();
    let mut d = Deflicker::new();
    let fixed: Vec<[f32; BANDS]> = raw
        .iter()
        .map(|m| {
            d.update(m);
            let mut c = *m;
            for b in 0..BANDS {
                c[b] *= d.gains[b];
            }
            c
        })
        .collect();
    let skip = 10.min(raw.len());
    println!("frames: {}", raw.len());
    println!("before: {:.2}% change per frame", flicker_score(&raw[skip..]));
    println!("after:  {:.2}% change per frame", flicker_score(&fixed[skip..]));
    if let Ok(out) = std::env::var("CLEARVIEW_REPLAY_OUT") {
        let csv: String = fixed.iter().map(|m| m.iter().map(|x| format!("{x:.5}")).collect::<Vec<_>>().join(",") + "\n").collect();
        std::fs::write(out, csv)?;
    }
    Ok(())
}
