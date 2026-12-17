//! Borderless, click-through, always-on-top window that sits exactly over the target
//! window and shows the enhanced capture of it.

use crate::capture::{self, Shared, TargetInfo};
use crate::gpu::Enhancer;
use std::sync::Arc;
use std::time::Duration;
use winit::application::ApplicationHandler;
use winit::dpi::{Position, Size};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
#[cfg(target_os = "macos")]
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS, WindowAttributesExtMacOS};
#[cfg(windows)]
use winit::platform::windows::WindowAttributesExtWindows;

// Window coordinates from the capture backend: points on macOS, pixels on Windows.
#[cfg(target_os = "macos")]
fn pos(x: f64, y: f64) -> Position {
    winit::dpi::LogicalPosition::new(x, y).into()
}
#[cfg(target_os = "macos")]
fn size(w: f64, h: f64) -> Size {
    winit::dpi::LogicalSize::new(w, h).into()
}
#[cfg(windows)]
fn pos(x: f64, y: f64) -> Position {
    winit::dpi::PhysicalPosition::new(x as i32, y as i32).into()
}
#[cfg(windows)]
fn size(w: f64, h: f64) -> Size {
    winit::dpi::PhysicalSize::new(w as u32, h as u32).into()
}
use winit::window::{Window, WindowId, WindowLevel};

#[derive(Debug)]
pub enum Event {
    Frame,
    Track(Option<TargetInfo>),
    Cmd(String),
    /// macOS dropped the capture session (e.g. "application connection interrupted").
    StreamDied(String),
    Restart,
}

struct Gpu {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    enhancer: Enhancer,
}

struct App {
    proxy: EventLoopProxy<Event>,
    info: TargetInfo,
    shared: Shared,
    window: Option<Arc<Window>>,
    gpu: Option<Gpu>,
    stream: Option<capture::Stream>,
    enabled: bool,
    mode: f32,
    strength: f32,
    /// 0 = sharpening off, 1 = normal (fine texture/moiré is boosted by sharpening).
    sharpen: f32,
    denoise: bool,
    deflicker: bool,
    /// Keep the overlay up even when the player isn't the front app.
    pin: bool,
    /// Last front-app decision, reused while ClearView itself is momentarily frontmost.
    player_front: bool,
    /// Live audio clean-up (kept alive for the whole session; dropping it un-mutes the player).
    audio: Option<crate::audio::Session>,
    audio_controls: std::sync::Arc<crate::dsp::Controls>,
}

impl App {
    fn px(&self, scale: f64) -> (u32, u32) {
        (((self.info.w * scale).round() as u32).max(1), ((self.info.h * scale).round() as u32).max(1))
    }

    fn apply_controls(&self) {
        if let Ok(mut f) = self.shared.lock() {
            f.params.mode = self.mode;
            f.params.strength = self.strength;
        }
    }

    fn status(&self) {
        let mode = match self.mode as i32 {
            0 => "enhanced",
            1 => "original",
            _ => "split compare",
        };
        println!(
            "[clearview] {} | mode: {mode} | strength: {:.0}% | sharpen: {} | grain removal: {} | flicker fix: {}",
            if self.enabled { "ON" } else { "OFF" },
            self.strength * 100.0,
            if self.sharpen > 0.0 { "on" } else { "off" },
            if self.denoise { "on" } else { "off" },
            if self.deflicker { "on" } else { "off" },
        );
    }

    fn command(&mut self, cmd: &str, el: &ActiveEventLoop) {
        if self.audio.is_some() && self.audio_controls.key(cmd.trim()) {
            println!("[clearview] {}", self.audio_controls.describe());
            return;
        }
        match cmd.trim() {
            "" | "o" => self.enabled = !self.enabled,
            "c" => self.mode = if self.mode == 2.0 { 0.0 } else { 2.0 },
            "b" => self.mode = if self.mode == 1.0 { 0.0 } else { 1.0 },
            "+" | "=" => self.strength = (self.strength + 0.1).min(1.0),
            "-" => self.strength = (self.strength - 0.1).max(0.0),
            "s" => self.sharpen = if self.sharpen > 0.0 { 0.0 } else { 1.0 },
            "d" => self.denoise = !self.denoise,
            "f" => self.deflicker = !self.deflicker,
            "q" => {
                if let Some(s) = self.stream.take() {
                    capture::stop(s);
                }
                self.audio = None;
                el.exit();
                return;
            }
            other => {
                println!("unknown command '{other}'. keys: [Enter]/o on-off, c compare, b original, s sharpen, d grain removal, f flicker fix, + / - strength, q quit");
                return;
            }
        }
        self.apply_controls();
        self.update_visibility();
        self.status();
    }

    fn update_visibility(&mut self) {
        // Only cover the player while you're actually watching it (it's the front app);
        // switch to another app and the overlay steps aside.
        let fpid = capture::frontmost_pid();
        if fpid != Some(std::process::id() as i32) {
            self.player_front = fpid == Some(self.info.pid);
        }
        let front = self.pin || self.player_front;
        let show = self.enabled && self.info.on_screen && front;
        if let Some(w) = &self.window {
            if w.is_visible() != Some(show) {
                log::info!("overlay visible={show} (front pid {fpid:?}, player pid {}, on_screen {})", self.info.pid, self.info.on_screen);
                w.set_visible(show);
            }
        }
    }

    fn start_capture(&mut self) -> anyhow::Result<()> {
        let scale = self.window.as_ref().map_or(2.0, |w| w.scale_factor());
        let (w_px, h_px) = self.px(scale);
        let (p1, p2) = (self.proxy.clone(), self.proxy.clone());
        let stream = capture::start(
            self.info.id,
            w_px,
            h_px,
            self.shared.clone(),
            move || {
                let _ = p1.send_event(Event::Frame);
            },
            move |err| {
                let _ = p2.send_event(Event::StreamDied(err));
            },
        )?;
        self.stream = Some(stream);
        Ok(())
    }

    fn render(&mut self) {
        let Some(gpu) = self.gpu.as_mut() else { return };
        let params = {
            let Ok(mut f) = self.shared.lock() else { return };
            if f.fresh && !f.data.is_empty() {
                let ones = [1f32; crate::flicker::BANDS];
                let pre = crate::gpu::Prepass {
                    denoise: if self.denoise { 1.0 } else { 0.0 },
                    gains: if self.deflicker && !f.flicker.is_empty() { &f.flicker } else { &ones },
                    cut: f.cut,
                    rect: f.params.rect,
                };
                gpu.enhancer.upload(&gpu.device, &gpu.queue, &f.data, f.width, f.height, f.stride, &pre);
                f.fresh = false;
                f.cut = false;
            }
            let mut p = f.params;
            p.sharpen *= self.sharpen;
            p
        };
        if !gpu.enhancer.has_frame() {
            return;
        }
        let frame = match gpu.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                gpu.surface.configure(&gpu.device, &gpu.config);
                return;
            }
            _ => return,
        };
        let view = frame.texture.create_view(&Default::default());
        let mut enc = gpu.device.create_command_encoder(&Default::default());
        gpu.enhancer.draw(&gpu.queue, &mut enc, &view, &params);
        gpu.queue.submit([enc.finish()]);
        gpu.queue.present(frame);
    }
}

impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("ClearView")
            .with_decorations(false)
            .with_resizable(false)
            .with_active(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_position(pos(self.info.x, self.info.y))
            .with_inner_size(size(self.info.w, self.info.h));
        #[cfg(target_os = "macos")]
        let attrs = attrs.with_has_shadow(false);
        #[cfg(windows)]
        let attrs = attrs.with_skip_taskbar(true);
        let window = Arc::new(el.create_window(attrs).expect("create overlay window"));
        // Clicks, scrolls and keys go straight through to the player underneath.
        let _ = window.set_cursor_hittest(false);
        #[cfg(target_os = "macos")]
        follow_into_fullscreen(&window);

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = instance.create_surface(window.clone()).expect("surface");
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .expect("adapter");
        let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).expect("device");
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| *f == wgpu::TextureFormat::Bgra8Unorm)
            .or_else(|| caps.formats.iter().copied().find(|f| f.remove_srgb_suffix() == *f))
            .unwrap_or(caps.formats[0]);
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);
        let enhancer = Enhancer::new(&device, format);
        self.gpu = Some(Gpu { surface, device, queue, config, enhancer });

        self.window = Some(window);
        // Hand focus back to the player so the overlay shows right away and keys go to it.
        capture::activate(self.info.pid);
        if let Err(e) = self.start_capture() {
            eprintln!("{e}");
            el.exit();
            return;
        }
        self.update_visibility();
        self.status();
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: Event) {
        match event {
            Event::Frame => {
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            Event::Cmd(c) => self.command(&c, el),
            Event::StreamDied(err) => {
                println!("[clearview] capture interrupted ({err}) — reconnecting…");
                self.stream = None;
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(800));
                    let _ = proxy.send_event(Event::Restart);
                });
            }
            Event::Restart => {
                // Re-resolve the window (its SCWindow handle may be stale) and start again.
                match capture::find(&self.info.id.to_string()).and_then(|_| self.start_capture()) {
                    Ok(()) => println!("[clearview] reconnected"),
                    Err(e) => {
                        println!("[clearview] reconnect failed ({e}), retrying…");
                        let proxy = self.proxy.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_secs(2));
                            let _ = proxy.send_event(Event::Restart);
                        });
                    }
                }
            }
            Event::Track(None) => {
                println!("[clearview] target window closed");
                el.exit();
            }
            Event::Track(Some(t)) => {
                let Some(window) = self.window.clone() else { return };
                let moved = (t.x, t.y) != (self.info.x, self.info.y);
                let resized = (t.w, t.h) != (self.info.w, self.info.h);
                
                self.info = t;
                if moved {
                    window.set_outer_position(pos(self.info.x, self.info.y));
                }
                if resized {
                    let _ = window.request_inner_size(size(self.info.w, self.info.h));
                    if let Some(s) = &self.stream {
                        let (w, h) = self.px(window.scale_factor());
                        capture::resize(s, w, h);
                    }
                }
                self.update_visibility();
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::Resized(size) => {
                if let Some(g) = self.gpu.as_mut() {
                    g.config.width = size.width.max(1);
                    g.config.height = size.height.max(1);
                    g.surface.configure(&g.device, &g.config);
                }
            }
            WindowEvent::RedrawRequested => self.render(),
            WindowEvent::CloseRequested => el.exit(),
            _ => {}
        }
    }
}

pub fn run(query: &str, pin: bool, with_audio: bool) -> anyhow::Result<()> {
    let info = capture::find(query)?;
    println!("Enhancing: {} — \"{}\" ({}x{} pt, id {})", info.app, info.title, info.w, info.h, info.id);
    println!("video keys (type + Enter): [Enter]/o on-off, c split-compare, b original, s sharpen on/off, d grain removal, f flicker fix, + / - strength, q quit");

    // Audio: tap the player, clean it up, play it on the current output.
    let audio_controls = crate::dsp::Controls::defaults(false);
    let audio = if with_audio {
        let c2 = audio_controls.clone();
        match crate::audio::Session::start(
            info.pid,
            Box::new(move || Ok(Box::new(crate::dsp::Chain::new(c2)?) as Box<dyn crate::audio::Processor>)),
        ) {
            Ok(s) => {
                if crate::dsp::is_builtin_speaker(&s.output_name) {
                    audio_controls.speaker.store(1, std::sync::atomic::Ordering::Relaxed);
                }
                println!("audio → {}", s.output_name);
                println!("[clearview] {}", audio_controls.describe());
                println!("audio keys: p preset (light → balanced → max crowd removal), a original/cleaned, k crowd screams, w whistles, l voice leveller, m speaker mode\n  fine-tune: g crowd gate, n AI noise cut");
                Some(s)
            }
            Err(e) => {
                println!("[clearview] audio not available: {e}");
                None
            }
        }
    } else {
        None
    };

    #[allow(unused_mut)]
    let mut builder = EventLoop::<Event>::with_user_event();
    // No Dock icon, never steals focus from the video player.
    #[cfg(target_os = "macos")]
    builder.with_activation_policy(ActivationPolicy::Accessory);
    let el = builder.build()?;
    el.set_control_flow(ControlFlow::Wait);

    // Follow the target window as it moves / resizes / minimises.
    let proxy = el.create_proxy();
    let id = info.id;
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(250));
        let t = capture::track(id);
        let gone = t.is_none();
        if proxy.send_event(Event::Track(t)).is_err() || gone {
            break;
        }
    });

    // Terminal controls.
    let proxy = el.create_proxy();
    std::thread::spawn(move || {
        let mut line = String::new();
        while std::io::stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
            if proxy.send_event(Event::Cmd(std::mem::take(&mut line))).is_err() {
                break;
            }
        }
        // Started by the ClearView app: when the app goes away (pipe closed), quit too.
        if std::env::var_os("CLEARVIEW_CHILD").is_some() {
            let _ = proxy.send_event(Event::Cmd("q".into()));
        }
    });

    let mut app = App {
        proxy: el.create_proxy(),
        info,
        shared: Default::default(),
        window: None,
        gpu: None,
        stream: None,
        enabled: true,
        mode: 0.0,
        strength: 1.0,
        sharpen: 1.0,
        denoise: true,
        deflicker: true,
        pin,
        player_front: true,
        audio,
        audio_controls,
    };
    el.run_app(&mut app)?;
    Ok(())
}

/// A player in macOS fullscreen lives on its own Space, where normal windows never
/// appear. Let the overlay join every Space as a fullscreen helper so it stays on top of
/// the player there too.
#[cfg(target_os = "macos")]
fn follow_into_fullscreen(window: &Window) {
    use objc2_app_kit::{NSView, NSWindowCollectionBehavior};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = window.window_handle() else { return };
    let RawWindowHandle::AppKit(h) = handle.as_raw() else { return };
    // SAFETY: winit hands us its live NSView; we only touch it on the main thread.
    let view: &NSView = unsafe { h.ns_view.cast().as_ref() };
    if let Some(w) = view.window() {
        w.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
    }
}
