//! macOS backend: ScreenCaptureKit window capture + window tracking.

use super::{ingest, Shared, TargetInfo};
use screencapturekit::cm::CMSampleBufferExt;
use screencapturekit::cv::CVPixelBufferLockFlags;
use screencapturekit::prelude::*;


fn info(w: &SCWindow) -> TargetInfo {
    let f = w.frame();
    TargetInfo {
        id: w.window_id(),
        pid: w.owning_application().map(|a| a.process_id()).unwrap_or(-1),
        app: w.owning_application().map(|a| a.application_name()).unwrap_or_default(),
        title: w.title().unwrap_or_default(),
        x: f.origin.x,
        y: f.origin.y,
        w: f.size.width,
        h: f.size.height,
        on_screen: w.is_on_screen(),
    }
}

fn shareable() -> anyhow::Result<SCShareableContent> {
    SCShareableContent::create()
        .with_exclude_desktop_windows(true)
        .with_on_screen_windows_only(false)
        .get()
        .map_err(|e| anyhow::anyhow!("ScreenCaptureKit: {e:?} (grant Screen Recording permission to your terminal in System Settings → Privacy & Security)"))
}

/// Normal app windows (layer 0, reasonably sized, not ours).
pub fn list() -> anyhow::Result<Vec<TargetInfo>> {
    let me = std::process::id() as i32;
    Ok(shareable()?
        .windows()
        .iter()
        .filter(|w| w.window_layer() == 0 && w.is_on_screen())
        .filter(|w| w.owning_application().is_none_or(|a| a.process_id() != me))
        .map(info)
        .filter(|t| t.w >= 160.0 && t.h >= 120.0)
        .collect())
}

/// Find a window by numeric id, or by case-insensitive substring of app name / title.
pub fn find(query: &str) -> anyhow::Result<TargetInfo> {
    find_window(query).map(|w| info(&w))
}

fn find_window(query: &str) -> anyhow::Result<SCWindow> {
    let content = shareable()?;
    let windows = content.windows();
    if let Ok(id) = query.parse::<u32>() {
        if let Some(w) = windows.iter().find(|w| w.window_id() == id) {
            return Ok(w.clone());
        }
    }
    let q = query.to_lowercase();
    let me = std::process::id() as i32;
    let candidates: Vec<&SCWindow> = windows
        .iter()
        .filter(|w| w.window_layer() == 0 && w.is_on_screen())
        .filter(|w| w.owning_application().is_none_or(|a| a.process_id() != me))
        .filter(|w| w.frame().size.width >= 160.0)
        .collect();
    // Prefer an app-name match ("VLC"), then fall back to window titles, and pick the
    // largest matching window (the video, not a small palette or a terminal mentioning it).
    let area = |w: &&&SCWindow| (w.frame().size.width * w.frame().size.height) as i64;
    let by_app = candidates.iter().filter(|w| info(w).app.to_lowercase().contains(&q)).max_by_key(area);
    let by_title = || candidates.iter().filter(|w| info(w).title.to_lowercase().contains(&q)).max_by_key(area);
    by_app
        .or_else(by_title)
        .map(|w| (*w).clone())
        .ok_or_else(|| anyhow::anyhow!("no window matching '{query}' (try `clearview list`)"))
}


/// Re-query a window's current frame/visibility by id. None if it closed.
pub fn track(id: u32) -> Option<TargetInfo> {
    shareable().ok()?.windows().iter().find(|w| w.window_id() == id).map(info)
}

struct Handler {
    shared: Shared,
    on_frame: Box<dyn Fn() + Send + Sync>,
}

impl SCStreamOutputTrait for Handler {
    fn did_output_sample_buffer(&self, sample: CMSampleBuffer, kind: SCStreamOutputType) {
        if !matches!(kind, SCStreamOutputType::Screen) {
            return;
        }
        let Some(pb) = sample.pixel_buffer() else { return };
        let Ok(guard) = pb.lock(CVPixelBufferLockFlags::READ_ONLY) else { return };
        let Some(src) = (unsafe { guard.as_slice() }) else { return };
        let (w, h, stride) = (pb.width() as u32, pb.height() as u32, pb.bytes_per_row() as u32);
        if w == 0 || h == 0 {
            return;
        }
        ingest(&self.shared, src, w, h, stride);
        (self.on_frame)();
    }
}

fn config(w_px: u32, h_px: u32) -> SCStreamConfiguration {
    let base = SCStreamConfiguration::new()
        .with_width(w_px)
        .with_height(h_px)
        .with_pixel_format(PixelFormat::BGRA)
        // Always fill the output with the window, whatever the display's scale factor.
        .with_scales_to_fit(true)
        .with_shows_cursor(false)
        .with_queue_depth(3)
        .with_minimum_frame_interval(&CMTime::new(1, 60));
    // Window shadows would make the capture larger than the overlay; drop them when supported.
    match base.clone().with_ignores_shadows_single_window(true) {
        Ok(c) => c,
        Err(_) => base,
    }
}

struct Delegate {
    on_error: Box<dyn Fn(String) + Send + Sync>,
}

impl SCStreamDelegateTrait for Delegate {
    fn did_stop_with_error(&self, error: SCError) {
        (self.on_error)(format!("{error}"));
    }
}

/// A running capture; stops when dropped.
pub type Stream = SCStream;

/// Capture window `id` at `w_px`×`h_px`, calling `on_frame` after each frame is stored in
/// `shared` and `on_error` if macOS drops the session.
pub fn start(
    id: u32,
    w_px: u32,
    h_px: u32,
    shared: Shared,
    on_frame: impl Fn() + Send + Sync + 'static,
    on_error: impl Fn(String) + Send + Sync + 'static,
) -> anyhow::Result<SCStream> {
    let window = find_window(&id.to_string())?;
    let filter = SCContentFilter::create().with_window(&window).build().map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let delegate = Delegate { on_error: Box::new(on_error) };
    let mut stream =
        SCStream::new_with_delegate(&filter, &config(w_px, h_px), delegate).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    stream
        .add_output_handler(
            Handler { shared, on_frame: Box::new(on_frame) },
            SCStreamOutputType::Screen,
        )
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    stream.start_capture().map_err(|e| anyhow::anyhow!("start capture: {e:?}"))?;
    Ok(stream)
}

pub fn resize(stream: &SCStream, w_px: u32, h_px: u32) {
    if let Err(e) = stream.update_configuration(&config(w_px, h_px)) {
        log::warn!("resize capture: {e:?}");
    }
}

pub fn stop(stream: Stream) {
    let _ = stream.stop_capture();
}

/// Process id of the app in front.
pub fn frontmost_pid() -> Option<i32> {
    objc2_app_kit::NSWorkspace::sharedWorkspace().frontmostApplication().map(|a| a.processIdentifier())
}

/// Bring an app to the front (hands focus back to the player).
pub fn activate(pid: i32) {
    if let Some(app) = objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        app.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::empty());
    }
}
