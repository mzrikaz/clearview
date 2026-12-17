//! `clearview videofile <in> <out.mp4> [start_s] [dur_s] [--split]`: run the live video
//! pipeline (deflicker → temporal denoise → grade → sharpen) over a video file, frame by
//! frame, using ffmpeg for decode/encode. Prints grain and flicker measurements.

use crate::analysis::{self, Params, Tuning};
use crate::flicker::{self, BANDS};
use crate::gpu::{self, Enhancer, Prepass};
use anyhow::Context;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Progress of an export, shared with the GUI / CLI printer.
#[derive(Default)]
pub struct Progress {
    pub video_done: AtomicU64,
    pub video_total: AtomicU64,
    /// Seconds of audio processed / total.
    pub audio_done: AtomicU64,
    pub audio_total: AtomicU64,
    pub cancel: AtomicBool,
    /// Set when finished: final file size in bytes.
    pub finished_bytes: AtomicU64,
}

/// An `ffmpeg` command. Prefers a copy shipped next to ClearView (so users don't
/// need to install anything), then the system PATH. No console window on Windows.
pub fn tool(name: &str) -> Command {
    // (Only ffmpeg is needed: stream details come from `ffmpeg -i`, so no ffprobe.)
    let exe_name = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let bundled = std::env::current_exe().ok().and_then(|e| {
        let dir = e.parent()?.to_path_buf();
        // Next to the binary, or in a macOS bundle's Resources folder.
        // Apps started from Finder don't get the shell's PATH: also try Homebrew/MacPorts.
        [
            dir.join(&exe_name),
            dir.join("../Resources").join(&exe_name),
            format!("/opt/homebrew/bin/{exe_name}").into(),
            format!("/usr/local/bin/{exe_name}").into(),
            format!("/opt/local/bin/{exe_name}").into(),
        ]
        .into_iter()
        .find(|p| p.exists())
    });
    #[allow(unused_mut)]
    let mut c = Command::new(bundled.unwrap_or_else(|| exe_name.clone().into()));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// What ffmpeg reports about a file.
#[derive(Debug, PartialEq)]
struct Probe {
    width: u32,
    height: u32,
    /// Frame rate as given to ffmpeg's `-r` (exact fractions for NTSC rates).
    rate: String,
    fps: f32,
    duration: f32,
    audio: bool,
}

fn probe(input: &str) -> anyhow::Result<Probe> {
    let out = tool("ffmpeg").args(["-hide_banner", "-i", input]).output().context("run ffmpeg (is it installed?)")?;
    parse_probe(&String::from_utf8_lossy(&out.stderr)).with_context(|| format!("can't read video details of {input}"))
}

/// Parse the stream summary `ffmpeg -i` prints, e.g.
/// `Duration: 02:16:26.56, …` and `Stream #0:0: Video: h264 …, 1920x832 [SAR 1:1], 30 fps, …`.
fn parse_probe(text: &str) -> Option<Probe> {
    let duration = text.lines().find_map(|l| {
        let d = l.trim().strip_prefix("Duration: ")?.split(',').next()?;
        let mut p = d.split(':').map(|x| x.parse::<f32>());
        Some(p.next()?.ok()? * 3600.0 + p.next()?.ok()? * 60.0 + p.next()?.ok()?)
    })?;
    let video = text.lines().find(|l| l.contains("Stream #") && l.contains("Video:"))?;
    let (width, height) = video.split([' ', ',']).find_map(|t| {
        let (a, b) = t.split_once('x')?;
        if a.starts_with('0') {
            return None; // hex codec tags like 0x31637661
        }
        Some((a.parse().ok()?, b.parse().ok()?))
    })?;
    let fps: f32 = video.split(',').find_map(|t| t.trim().strip_suffix(" fps")?.parse().ok()).unwrap_or(30.0);
    let rate = match (fps * 100.0).round() as u32 {
        2398 => "24000/1001".into(),
        2997 => "30000/1001".into(),
        5994 => "60000/1001".into(),
        _ => format!("{fps}"),
    };
    let audio = text.lines().any(|l| l.contains("Stream #") && l.contains("Audio:"));
    Some(Probe { width, height, rate, fps, duration, audio })
}

#[cfg(feature = "dev-tools")]
/// Grain: average frame-to-frame change of pixels that are *not* moving (|Δ| < 6/255
/// after a 4x4 block average says the area is static). Lower = calmer picture.
fn grain(prev: &[u8], cur: &[u8], w: usize, h: usize) -> f32 {
    let (mut sum, mut n) = (0f64, 0f64);
    for by in (0..h - 4).step_by(8) {
        for bx in (0..w - 4).step_by(8) {
            let (mut mp, mut mc) = (0f32, 0f32);
            for y in by..by + 4 {
                for x in bx..bx + 4 {
                    let i = (y * w + x) * 4 + 1;
                    mp += prev[i] as f32;
                    mc += cur[i] as f32;
                }
            }
            if (mp - mc).abs() / 16.0 > 6.0 {
                continue; // moving area
            }
            for y in by..by + 4 {
                for x in bx..bx + 4 {
                    let i = (y * w + x) * 4 + 1;
                    sum += (prev[i] as f64 - cur[i] as f64).abs();
                    n += 1.0;
                }
            }
        }
    }
    (sum / n.max(1.0)) as f32
}

/// Quick before/after tool: enhanced video + original audio, with grain and flicker
/// measurements. `CLEARVIEW_OLD=1` runs without denoise/deflicker for comparison.
#[cfg(feature = "dev-tools")]
pub fn run(input: &str, output: &str, start: f32, dur: f32, split: bool) -> anyhow::Result<()> {
    let p = probe(input)?;
    let (w, h, rate) = (p.width, p.height, p.rate);
    println!("{input}: {w}x{h} @ {rate}, {start}s + {dur}s");
    let enc = tool("ffmpeg")
        .args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "bgra", "-s", &format!("{w}x{h}"), "-r", &rate, "-i", "-"])
        .args(["-ss", &start.to_string(), "-t", &dur.to_string(), "-i", input])
        .args(["-map", "0:v", "-map", "1:a?", "-c:v", "libx264", "-crf", "16", "-preset", "fast", "-pix_fmt", "yuv420p"])
        .args(["-c:a", "aac", "-shortest", output])
        .stdin(Stdio::piped())
        .spawn()
        .context("run ffmpeg encoder")?;
    let (wu, hu) = (w as usize, h as usize);
    let rect = [0.0, 0.0, 1.0, 1.0];
    let (mut prev_in, mut prev_out) = (Vec::new(), Vec::new());
    let (mut g_in, mut g_out, mut n) = (0f32, 0f32, 0f32);
    let (mut bands_in, mut bands_out) = (vec![], vec![]);
    let mut observe = |frame: &[u8], out: &[u8], cut: bool| {
        if !split && !prev_in.is_empty() && !cut {
            g_in += grain(&prev_in, frame, wu, hu);
            g_out += grain(&prev_out, out, wu, hu);
            n += 1.0;
        }
        bands_in.push(flicker::band_means(frame, w, h, w * 4, rect));
        bands_out.push(flicker::band_means(out, w, h, w * 4, rect));
        prev_in = frame.to_vec();
        prev_out = out.to_vec();
    };
    let old = std::env::var("CLEARVIEW_OLD").is_ok();
    let t0 = std::time::Instant::now();
    let count = process(input, enc, w, h, start, Some(dur), split, !old, None, Some(&mut observe))?;
    println!("{count} frames ({:.0} fps incl. decode/encode) → {output}", count as f32 / t0.elapsed().as_secs_f32());
    if n > 0.0 {
        println!(
            "grain (frame-to-frame jitter in still areas): original {:.2}, ClearView {:.2}  ({:+.0}%)",
            g_in / n,
            g_out / n,
            100.0 * (g_out / g_in - 1.0)
        );
    }
    println!(
        "flicker score: original {:.2}%, ClearView {:.2}%",
        flicker::flicker_score(&bands_in),
        flicker::flicker_score(&bands_out)
    );
    Ok(())
}

/// Decode `input` from `start` (for `dur` seconds, or to the end), enhance every frame on
/// the GPU and feed raw BGRA frames to the `enc` process's stdin.
#[allow(clippy::too_many_arguments)]
fn process(
    input: &str,
    mut enc: std::process::Child,
    w: u32,
    h: u32,
    start: f32,
    dur: Option<f32>,
    split: bool,
    denoise: bool,
    progress: Option<&Progress>,
    mut observe: Option<&mut dyn FnMut(&[u8], &[u8], bool)>,
) -> anyhow::Result<u64> {
    let (wu, hu) = (w as usize, h as usize);
    let mut cmd = tool("ffmpeg");
    cmd.args(["-v", "error", "-ss", &start.to_string()]);
    if let Some(d) = dur {
        cmd.args(["-t", &d.to_string()]);
    }
    let mut dec = cmd
        .args(["-i", input, "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "bgra", "-"])
        .stdout(Stdio::piped())
        .spawn()
        .context("run ffmpeg")?;
    let mut rd = dec.stdout.take().unwrap();
    let mut wr = enc.stdin.take().unwrap();

    let (device, queue) = gpu::headless_device()?;
    let format = wgpu::TextureFormat::Bgra8Unorm;
    let mut enh = Enhancer::new(&device, format);
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("out"),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target.create_view(&Default::default());
    let padded = (w * 4).div_ceil(256) * 256;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: (padded * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let rect = [0.0, 0.0, 1.0, 1.0];
    let mut frame = vec![0u8; wu * hu * 4];
    let mut out = vec![0u8; wu * hu * 4];
    let mut params = Params::default();
    let mut defl = flicker::Deflicker::new();
    let mut last_mean = 0f32;
    let mut count = 0u64;
    while rd.read_exact(&mut frame).is_ok() {
        let bands = flicker::band_means(&frame, w, h, w * 4, rect);
        let mean = bands.iter().sum::<f32>() / BANDS as f32;
        let cut = count == 0 || (mean - last_mean).abs() > 0.06 + 0.15 * last_mean;
        last_mean = mean;
        defl.update(&bands);
        let gains: Vec<f32> = defl.gains.iter().map(|g| g.clamp(0.95, 1.05)).collect();
        if count % 3 == 0 || cut {
            let mut next = analysis::analyze_region(&frame, w, h, w * 4, Tuning::default(), rect);
            next.rect = rect;
            let a = if cut { 1.0 } else { 0.12 };
            params = if count == 0 { next } else { analysis::smooth(&params, &next, a) };
            params.strength = 1.0;
            params.mode = if split { 2.0 } else { 0.0 };
        }
        let ones = [1f32; BANDS];
        let pre = if denoise {
            Prepass { denoise: 1.0, gains: &gains, cut, rect }
        } else {
            Prepass { denoise: 0.0, gains: &ones, cut, rect }
        };
        enh.upload(&device, &queue, &frame, w, h, w * 4, &pre);
        let mut e = device.create_command_encoder(&Default::default());
        enh.draw(&queue, &mut e, &target_view, &params);
        e.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded), rows_per_image: Some(h) },
            },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        queue.submit([e.finish()]);
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |r| r.expect("map readback"));
        device.poll(wgpu::PollType::wait_indefinitely())?;
        {
            let data = slice.get_mapped_range()?;
            for (y, row) in data.chunks_exact(padded as usize).enumerate() {
                out[y * wu * 4..(y + 1) * wu * 4].copy_from_slice(&row[..wu * 4]);
            }
        }
        readback.unmap();
        wr.write_all(&out)?;
        if let Some(f) = observe.as_mut() {
            f(&frame, &out, cut);
        }
        count += 1;
        if let Some(p) = progress {
            p.video_done.store(count, Ordering::Relaxed);
            if p.cancel.load(Ordering::Relaxed) {
                drop(wr);
                dec.kill().ok();
                enc.kill().ok();
                anyhow::bail!("cancelled");
            }
        }
    }
    drop(wr);
    enc.wait()?;
    dec.wait()?;
    Ok(count)
}

/// Audio delay of the cleaning chain (STFT + DeepFilterNet), measured by
/// cross-correlation: trimmed from the export so lips stay in sync.
const AUDIO_LATENCY: usize = 2432;

/// Clean the audio track with the full chain (speaker profile off: stereo, limiter) and
/// encode it to AAC at streaming loudness (-16 LUFS, peaks ≤ -1.5 dBTP).
fn export_audio(input: &str, out: &str, start: f32, dur: Option<f32>, preset: u32, progress: &Progress) -> anyhow::Result<()> {
    use crate::audio::HOP;
    use crate::dsp::{Chain, Controls};
    let mut cmd = tool("ffmpeg");
    cmd.args(["-v", "error", "-ss", &start.to_string()]);
    if let Some(d) = dur {
        cmd.args(["-t", &d.to_string()]);
    }
    let mut dec = cmd
        .args(["-i", input, "-map", "0:a:0", "-ac", "2", "-ar", "48000", "-f", "f32le", "-"])
        .stdout(Stdio::piped())
        .spawn()
        .context("run ffmpeg (audio decode)")?;
    let mut enc = tool("ffmpeg")
        .args(["-v", "error", "-y", "-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "-"])
        .args(["-af", "loudnorm=I=-16:TP=-1.5:LRA=11,aresample=48000", "-c:a", "aac", "-b:a", "192k", out])
        .stdin(Stdio::piped())
        .spawn()
        .context("run ffmpeg (audio encode)")?;
    let controls = Controls::defaults(false);
    controls.preset(preset);
    controls.speaker.store(0, Ordering::Relaxed);
    let mut chain = Chain::new(controls)?;
    let mut rd = dec.stdout.take().unwrap();
    let mut wr = enc.stdin.take().unwrap();
    let mut bytes = vec![0u8; HOP * 2 * 4];
    let mut block = vec![0f32; HOP * 2];
    let mut skip = AUDIO_LATENCY * 2;
    let mut done = 0usize;
    let mut out_bytes = Vec::with_capacity(HOP * 8);
    let mut write = |block: &[f32], skip: &mut usize, wr: &mut std::process::ChildStdin| -> anyhow::Result<()> {
        let s = (*skip).min(block.len());
        *skip -= s;
        out_bytes.clear();
        for v in &block[s..] {
            out_bytes.extend_from_slice(&v.to_le_bytes());
        }
        wr.write_all(&out_bytes)?;
        Ok(())
    };
    loop {
        // Read a whole hop (the last one may be partial: pad with silence).
        let mut got = 0;
        while got < bytes.len() {
            match rd.read(&mut bytes[got..])? {
                0 => break,
                n => got += n,
            }
        }
        if got == 0 {
            break;
        }
        bytes[got..].fill(0);
        for (v, c) in block.iter_mut().zip(bytes.chunks_exact(4)) {
            *v = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        }
        crate::audio::Processor::process(&mut chain, &mut block);
        write(&block, &mut skip, &mut wr)?;
        done += HOP;
        if done % (HOP * 100) == 0 {
            progress.audio_done.store((done / 48000) as u64, Ordering::Relaxed);
            if progress.cancel.load(Ordering::Relaxed) {
                drop(wr);
                dec.kill().ok();
                enc.kill().ok();
                anyhow::bail!("cancelled");
            }
        }
        if got < bytes.len() {
            break;
        }
    }
    // Flush the chain's delay line so the very end isn't cut off.
    for _ in 0..AUDIO_LATENCY.div_ceil(HOP) {
        block.fill(0.0);
        crate::audio::Processor::process(&mut chain, &mut block);
        write(&block, &mut skip, &mut wr)?;
    }
    drop(wr);
    dec.wait()?;
    anyhow::ensure!(enc.wait()?.success(), "audio encode failed");
    Ok(())
}

/// What to export.
#[derive(Clone, Debug)]
pub struct ExportJob {
    pub input: String,
    pub output: String,
    pub start: f32,
    pub dur: Option<f32>,
    /// Audio preset: 0 light, 1 balanced, 2 max crowd removal.
    pub preset: u32,
    /// None = same size as the original; Some(crf) = constant quality (bigger).
    pub crf: Option<u32>,
}

/// `movie.mkv` → `movie.clearview.mp4` in the same folder.
pub fn default_output(input: &str) -> String {
    let p = std::path::Path::new(input);
    p.with_file_name(format!("{}.clearview.mp4", p.file_stem().unwrap_or_default().to_string_lossy()))
        .to_string_lossy()
        .into_owned()
}

/// Remove temp folders left by exports that were interrupted (Ctrl-C, crash, power cut).
/// A running export writes its files constantly, so anything untouched for 10 minutes is
/// abandoned.
fn clean_stale_temp() {
    let Ok(dir) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for e in dir.flatten() {
        if !e.file_name().to_string_lossy().starts_with("clearview-export-") {
            continue;
        }
        let newest = std::fs::read_dir(e.path())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|f| f.metadata().ok()?.modified().ok())
            .max();
        let idle = newest.and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()).unwrap_or(u64::MAX);
        if idle > 600 {
            std::fs::remove_dir_all(e.path()).ok();
        }
    }
}

/// Run an export. Progress and cancellation go through `progress`.
pub fn run_export(job: &ExportJob, progress: &Progress) -> anyhow::Result<()> {
    clean_stale_temp();
    let input = &job.input;
    let pr = probe(input)?;
    let (w, h, rate, full) = (pr.width, pr.height, pr.rate.clone(), pr.duration);
    let length = job.dur.unwrap_or(full - job.start).clamp(0.0, (full - job.start).max(0.0));
    let fps = pr.fps;
    progress.video_total.store(((length * fps) as u64).max(1), Ordering::Relaxed);
    progress.audio_total.store(length as u64, Ordering::Relaxed);
    // Default: same video bitrate as the source, so the file stays about the same size.
    let src_kbps = (std::fs::metadata(input)?.len() as f32 * 8.0 / full.max(1.0) / 1000.0 - 192.0).max(800.0);
    let rate_args: Vec<String> = match job.crf {
        Some(c) => vec!["-crf".into(), c.to_string()],
        None => {
            let k = src_kbps as u32;
            vec!["-b:v".into(), format!("{k}k"), "-maxrate".into(), format!("{}k", k * 3 / 2), "-bufsize".into(), format!("{}k", k * 3)]
        }
    };
    log::info!("export {input}: {w}x{h} @ {fps:.2} fps, {length:.0}s, preset {}, {rate_args:?}", job.preset);

    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("clearview-export-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    let (tmp_v, tmp_a) = (tmp.join("video.mp4"), tmp.join("audio.m4a"));
    let with_audio = pr.audio;
    let result = std::thread::scope(|sc| {
        let audio = with_audio.then(|| {
            let ta = tmp_a.to_string_lossy().into_owned();
            sc.spawn(move || export_audio(input, &ta, job.start, job.dur, job.preset, progress))
        });
        let enc = tool("ffmpeg")
            .args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "bgra", "-s", &format!("{w}x{h}"), "-r", &rate, "-i", "-"])
            // H.264 High@4.1, yuv420p: the profile every phone, TV and browser decodes in hardware.
            .args(["-c:v", "libx264", "-preset", "medium"])
            .args(&rate_args)
            .args(["-profile:v", "high", "-level", "4.1", "-pix_fmt", "yuv420p"])
            .arg(&tmp_v)
            .stdin(Stdio::piped())
            .spawn()
            .context("run ffmpeg (video encode)");
        let video = enc.and_then(|enc| process(input, enc, w, h, job.start, job.dur, false, true, Some(progress), None).map(|_| ()));
        if video.is_err() {
            progress.cancel.store(true, Ordering::Relaxed); // stop the audio thread too
        }
        let audio = match audio {
            Some(t) => t.join().map_err(|_| anyhow::anyhow!("audio thread panicked"))?,
            None => Ok(()),
        };
        video.and(audio)
    });
    let result = result.and_then(|_| {
        let mut mux = tool("ffmpeg");
        mux.args(["-v", "error", "-y", "-i"]).arg(&tmp_v);
        if with_audio {
            mux.arg("-i").arg(&tmp_a).args(["-map", "0:v:0", "-map", "1:a:0", "-shortest"]);
        }
        let st = mux.args(["-c", "copy", "-movflags", "+faststart", &job.output]).status()?;
        anyhow::ensure!(st.success(), "mux failed");
        Ok(())
    });
    std::fs::remove_dir_all(&tmp).ok();
    result?;
    progress.finished_bytes.store(std::fs::metadata(&job.output).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
    Ok(())
}

/// `clearview export <in> [out.mp4] [--start s] [--dur s] [--preset 0|1|2] [--crf n]`:
/// write a normal H.264 + AAC MP4 with the enhanced picture and cleaned audio, playable
/// on any phone, TV, browser or player without ClearView.
pub fn export(args: &[String]) -> anyhow::Result<()> {
    let input = args.first().context("usage: clearview export <in> [out.mp4] [--start s] [--dur s] [--preset 0|1|2] [--crf n]")?;
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|v| v.parse::<f32>().ok());
    let job = ExportJob {
        input: input.clone(),
        output: args.get(1).filter(|a| !a.starts_with("--")).cloned().unwrap_or_else(|| default_output(input)),
        start: opt("--start").unwrap_or(0.0),
        dur: opt("--dur"),
        preset: opt("--preset").unwrap_or(1.0) as u32,
        crf: opt("--crf").map(|c| c as u32),
    };
    println!("exporting {} → {}", job.input, job.output);
    let progress = std::sync::Arc::new(Progress::default());
    let t0 = std::time::Instant::now();
    let p2 = progress.clone();
    let printer = std::thread::spawn(move || {
        while p2.finished_bytes.load(Ordering::Relaxed) == 0 && !p2.cancel.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let (d, t) = (p2.video_done.load(Ordering::Relaxed), p2.video_total.load(Ordering::Relaxed));
            if d > 0 && t > 0 {
                let el = t0.elapsed().as_secs_f32();
                let left = el / d as f32 * t.saturating_sub(d) as f32;
                print!("\r  {:5.1}%  ~{}m{:02}s left   ", 100.0 * d as f32 / t as f32, left as u32 / 60, left as u32 % 60);
                std::io::stdout().flush().ok();
            }
        }
    });
    let r = run_export(&job, &progress);
    progress.cancel.store(true, Ordering::Relaxed);
    printer.join().ok();
    r?;
    let size = progress.finished_bytes.load(Ordering::Relaxed) as f64 / 1e6;
    println!("\ndone in {:.0}s: {} ({size:.0} MB)", t0.elapsed().as_secs_f32(), job.output);
    Ok(())
}

/// Basic facts about a video file for the GUI.
pub struct Info {
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub duration: f32,
    pub audio: bool,
}

pub fn info(input: &str) -> anyhow::Result<Info> {
    let p = probe(input)?;
    Ok(Info { width: p.width, height: p.height, fps: p.fps, duration: p.duration, audio: p.audio })
}

/// Render the frame at `t` seconds both as-is and through the full pipeline (the few
/// frames before it warm up the denoiser, as in a real export). Returns RGBA images.
pub fn preview(input: &str, t: f32) -> anyhow::Result<(u32, u32, Vec<u8>, Vec<u8>)> {
    const WARM: usize = 8;
    let p = probe(input)?;
    let (w, h, fps) = (p.width, p.height, p.fps);
    let start = (t - WARM as f32 / fps.max(1.0)).max(0.0);
    let out = tool("ffmpeg")
        .args(["-v", "error", "-ss", &start.to_string(), "-i", input, "-map", "0:v:0", "-frames:v", &WARM.to_string()])
        .args(["-f", "rawvideo", "-pix_fmt", "bgra", "-"])
        .output()
        .context("run ffmpeg")?;
    let size = (w * h * 4) as usize;
    let frames: Vec<&[u8]> = out.stdout.chunks_exact(size).collect();
    let last = *frames.last().context("could not read a frame at that time")?;

    let (device, queue) = gpu::headless_device()?;
    let format = wgpu::TextureFormat::Bgra8Unorm;
    let mut enh = Enhancer::new(&device, format);
    let rect = [0.0, 0.0, 1.0, 1.0];
    let ones = [1f32; BANDS];
    for (i, f) in frames.iter().enumerate() {
        enh.upload(&device, &queue, f, w, h, w * 4, &Prepass { denoise: 1.0, gains: &ones, cut: i == 0, rect });
    }
    let mut params = analysis::analyze_region(last, w, h, w * 4, Tuning::default(), rect);
    params.rect = rect;
    params.strength = 1.0;
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("out"),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let padded = (w * 4).div_ceil(256) * 256;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: (padded * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut e = device.create_command_encoder(&Default::default());
    enh.draw(&queue, &mut e, &target.create_view(&Default::default()), &params);
    e.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded), rows_per_image: Some(h) },
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    queue.submit([e.finish()]);
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, |r| r.expect("map readback"));
    device.poll(wgpu::PollType::wait_indefinitely())?;
    let to_rgba = |bgra: &[u8]| -> Vec<u8> { bgra.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], 255]).collect() };
    let data = slice.get_mapped_range()?;
    let mut enhanced = Vec::with_capacity(size);
    for row in data.chunks_exact(padded as usize) {
        enhanced.extend(to_rgba(&row[..(w * 4) as usize]));
    }
    Ok((w, h, to_rgba(last), enhanced))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ffmpeg_stream_summary() {
        let text = "Input #0, matroska,webm, from 'a.mkv':
  Duration: 02:16:26.56, start: 0.000000, bitrate: 2768 kb/s
  Stream #0:0: Video: h264 (High) (avc1 / 0x31637661), yuv420p(progressive), 1920x832 [SAR 1:1 DAR 30:13], 29.97 fps, 30 tbr, 1k tbn (default)
  Stream #0:1: Audio: aac (LC), 48000 Hz, stereo, fltp (default)";
        let p = parse_probe(text).unwrap();
        assert_eq!((p.width, p.height, p.rate.as_str(), p.audio), (1920, 832, "30000/1001", true));
        assert!((p.duration - 8186.56).abs() < 0.01);
        let silent = text.lines().filter(|l| !l.contains("Audio:")).collect::<Vec<_>>().join("\n");
        assert!(!parse_probe(&silent).unwrap().audio);
    }
}
