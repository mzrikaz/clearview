//! Windows backend: Windows.Graphics.Capture window capture + window tracking.
//!
//! Window ids are the window handles (HWND). Coordinates are physical pixels.

use super::{ingest, Shared, TargetInfo};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindowVisible};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
    SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn hwnd(id: u32) -> HWND {
    HWND(id as usize as *mut _)
}

/// The visible frame of a window (without the invisible resize borders and shadow that
/// `GetWindowRect` includes on Windows 10/11), in physical pixels.
fn bounds(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe {
        DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut RECT as *mut _, size_of::<RECT>() as u32)
    }
    .ok()?;
    Some(r)
}

fn visible(h: HWND) -> bool {
    let mut cloaked = 0u32;
    let _ = unsafe { DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4) };
    let shown = unsafe { IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() };
    shown && cloaked == 0
}

fn info(w: &Window) -> Option<TargetInfo> {
    let h = HWND(w.as_raw_hwnd());
    let r = bounds(h)?;
    let app = w.process_name().unwrap_or_default();
    Some(TargetInfo {
        id: h.0 as usize as u32,
        pid: w.process_id().ok()? as i32,
        app: app.strip_suffix(".exe").unwrap_or(&app).to_string(),
        title: w.title().unwrap_or_default(),
        x: r.left as f64,
        y: r.top as f64,
        w: (r.right - r.left) as f64,
        h: (r.bottom - r.top) as f64,
        on_screen: visible(h),
    })
}

/// Normal app windows (titled, reasonably sized, not ours).
pub fn list() -> anyhow::Result<Vec<TargetInfo>> {
    let me = std::process::id() as i32;
    Ok(Window::enumerate()
        .map_err(|e| anyhow::anyhow!("can't list windows: {e}"))?
        .iter()
        .filter_map(info)
        .filter(|t| t.pid != me && !t.title.is_empty() && t.on_screen && t.w >= 160.0 && t.h >= 120.0)
        .collect())
}

/// Find a window by id, or by case-insensitive substring of app name / title; prefers an
/// app-name match, then the largest window.
pub fn find(query: &str) -> anyhow::Result<TargetInfo> {
    if let Ok(id) = query.parse::<u32>() {
        if let Some(t) = track(id) {
            return Ok(t);
        }
    }
    let q = query.to_lowercase();
    let all = list()?;
    let area = |t: &&TargetInfo| (t.w * t.h) as i64;
    all.iter()
        .filter(|t| t.app.to_lowercase().contains(&q))
        .max_by_key(area)
        .or_else(|| all.iter().filter(|t| t.title.to_lowercase().contains(&q)).max_by_key(area))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no window matching '{query}' (try `clearview list`)"))
}

/// Re-query a window's position/visibility. None if it closed.
pub fn track(id: u32) -> Option<TargetInfo> {
    let w = Window::from_raw_hwnd(hwnd(id).0);
    if !w.is_valid() {
        return None;
    }
    info(&w)
}

/// Process id of the app in front.
pub fn frontmost_pid() -> Option<i32> {
    let h = unsafe { GetForegroundWindow() };
    if h.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    (pid != 0).then_some(pid as i32)
}

/// The overlay is created without taking focus on Windows, so there's nothing to hand back.
pub fn activate(_pid: i32) {}

struct Handler {
    shared: Shared,
    on_frame: Box<dyn Fn() + Send + Sync>,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = (Shared, Box<dyn Fn() + Send + Sync>);
    type Error = BoxError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let (shared, on_frame) = ctx.flags;
        Ok(Self { shared, on_frame })
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame, _control: InternalCaptureControl) -> Result<(), Self::Error> {
        let mut buf = frame.buffer()?;
        let (w, h, pitch) = (buf.width(), buf.height(), buf.row_pitch());
        ingest(&self.shared, buf.as_raw_buffer(), w, h, pitch);
        (self.on_frame)();
        Ok(())
    }
}

/// A running capture; stops when dropped.
pub struct Stream(Option<CaptureControl<Handler, BoxError>>);

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(c) = self.0.take() {
            let _ = c.stop();
        }
    }
}

/// Capture window `id` at its native size (Windows delivers whatever the window draws),
/// calling `on_frame` after each frame is stored in `shared`.
pub fn start(
    id: u32,
    _w_px: u32,
    _h_px: u32,
    shared: Shared,
    on_frame: impl Fn() + Send + Sync + 'static,
    _on_error: impl Fn(String) + Send + Sync + 'static,
) -> anyhow::Result<Stream> {
    let settings = Settings::new(
        Window::from_raw_hwnd(hwnd(id).0),
        CursorCaptureSettings::WithoutCursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        (shared, Box::new(on_frame) as Box<dyn Fn() + Send + Sync>),
    );
    let control =
        Handler::start_free_threaded(settings).map_err(|e| anyhow::anyhow!("can't capture that window: {e:?}"))?;
    Ok(Stream(Some(control)))
}

pub fn stop(stream: Stream) {
    drop(stream);
}

/// Windows captures at the window's own size; nothing to reconfigure.
pub fn resize(_stream: &Stream, _w_px: u32, _h_px: u32) {}
