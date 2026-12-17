//! Window capture: shared frame analysis plus a per-platform backend
//! (macOS: ScreenCaptureKit, Windows: Windows.Graphics.Capture).

use crate::analysis::{self, Params, Tuning, VideoArea};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::*;
#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::*;

/// Latest captured frame, plus smoothed correction parameters.
#[derive(Default)]
pub struct Frame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub params: Params,
    pub fresh: bool,
    count: u64,
    area: Option<VideoArea>,
    /// Mean brightness of the video area in the previous frame (for scene-cut detection).
    last_mean: f32,
    deflicker: Option<crate::flicker::Deflicker>,
    /// Per-band deflicker gains for the newest frame (empty = none yet).
    pub flicker: Vec<f32>,
    /// The newest frame starts a new scene (denoise history must restart).
    pub cut: bool,
}

pub type Shared = Arc<Mutex<Frame>>;

#[derive(Clone, Debug)]
pub struct TargetInfo {
    pub id: u32,
    pub pid: i32,
    pub app: String,
    pub title: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub on_screen: bool,
}

/// Store a captured BGRA frame (rows of `stride` bytes) and update the scene analysis:
/// scene cuts, deflicker gains, video area and smoothed grading parameters.
pub(crate) fn ingest(shared: &Shared, src: &[u8], w: u32, h: u32, stride: u32) {
    let tuning = Tuning::default();
    let Ok(mut f) = shared.lock() else { return };
    f.data.clear();
    f.data.extend_from_slice(src);
    f.width = w;
    f.height = h;
    f.stride = stride;
    // Every frame: band brightness → scene-cut detection + deflicker gains.
    let rect = f.area.as_ref().map(|a| a.rect).unwrap_or([0.0, 0.0, 1.0, 1.0]);
    let bands = crate::flicker::band_means(&f.data, w, h, stride, rect);
    let mean = bands.iter().sum::<f32>() / bands.len() as f32;
    let cut = f.count == 0 || (mean - f.last_mean).abs() > 0.06 + 0.15 * f.last_mean;
    f.last_mean = mean;
    let d = f.deflicker.get_or_insert_with(crate::flicker::Deflicker::new);
    d.update(&bands);
    // Real camcorder flicker is a few percent; cap the correction so a bright object
    // moving vertically can never be "corrected" into a visible pumping band.
    let gains: Vec<f32> = d.gains.iter().map(|g| g.clamp(0.95, 1.05)).collect();
    f.flicker = gains;
    f.cut |= cut;
    // Re-analyse every 3rd frame (or at a cut); smooth to avoid flicker.
    if f.count % 3 == 0 || cut {
        let mut area = f.area.take().unwrap_or_else(VideoArea::new);
        if area.update(&f.data, w, h, stride) {
            log::info!("video area: {:?}", area.rect);
        }
        let rect = area.rect;
        f.area = Some(area);
        let next = analysis::analyze_region(&f.data, w, h, stride, tuning, rect);
        // Scene cut → jump straight to the new scene's correction. Easing in over
        // ~0.5 s after every cut would read as a "blink"/pulse in fast-cut videos.
        if cut { log::debug!("scene cut → snap grading"); }
        let alpha = if f.count == 0 || cut { 1.0 } else { 0.12 };
        let (mode, strength) = (f.params.mode, f.params.strength);
        f.params = analysis::smooth(&f.params, &next, alpha);
        f.params.mode = mode;
        f.params.strength = if f.count == 0 { 1.0 } else { strength };
    }
    f.count += 1;
    f.fresh = true;
}
