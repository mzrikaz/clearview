// Release builds on Windows are GUI apps (no console window); the CLI still works when
// started from a terminal.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// Live-mode helpers are only wired up on macOS so far.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod analysis;
mod audio;
#[cfg(target_os = "macos")]
mod capture;
mod dsp;
mod flicker;
mod gpu;
mod gui;
#[cfg(feature = "dev-tools")]
mod offline;
#[cfg(target_os = "macos")]
mod overlay;
mod video;

const USAGE: &str = "ClearView — live enhancer for camcorded / dull video

usage:
  clearview                            open the app window
  clearview export <in> [out.mp4] [--start s] [--dur s] [--preset 0|1|2] [--crf n]
                                       write an enhanced, playable-anywhere MP4
  clearview list                       list windows you can enhance
  clearview <window-id | app | title>  enhance that window live (e.g. `clearview VLC`)
      --pin                            keep the overlay up even when the player isn't in front
      --no-audio                       video only";

#[cfg(feature = "dev-tools")]
const DEV_USAGE: &str = "
developer tools:
  clearview audiotest <app> [--record] clean the app's audio for 15 s (save before/after WAVs)
  clearview audiofile <in.wav> <out.wav>  run the audio clean-up on a recording
  clearview videofile <in> <out> [start] [dur] [--split]  enhance a clip and measure grain/flicker
  clearview image <in> <out> [--split] run the filter on a still image
  clearview probe <app> | replay <csv> measure / replay flicker";

fn main() -> anyhow::Result<()> {
    #[cfg(feature = "dev-tools")]
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => gui::run(None),
        Some(p) if args.len() == 1 && gui::is_video_file(p) => gui::run(Some(p.to_string())),
        Some("-h" | "--help") => {
            println!("{USAGE}");
            #[cfg(feature = "dev-tools")]
            println!("{DEV_USAGE}");
            Ok(())
        }
        #[cfg(target_os = "macos")]
        Some("list") => {
            for t in capture::list()? {
                println!("{:>6}  {:<20} {}  ({}x{})", t.id, t.app, t.title, t.w, t.h);
            }
            Ok(())
        }
        #[cfg(feature = "dev-tools")]
        Some("audiofile") if args.len() >= 3 => dsp::process_file(&args[1], &args[2]),
        Some("export") if args.len() >= 2 => video::export(&args[1..]),
        #[cfg(feature = "dev-tools")]
        Some("videofile") if args.len() >= 3 => {
            let num = |i: usize, d: f32| args.get(i).and_then(|v| v.parse().ok()).unwrap_or(d);
            video::run(&args[1], &args[2], num(3, 0.0), num(4, 10.0), args.iter().any(|a| a == "--split"))
        }
        #[cfg(all(target_os = "macos", feature = "dev-tools"))]
        Some("audiotest") if args.len() >= 2 => audio_test(&args[1], args.iter().any(|a| a == "--record")),
        #[cfg(feature = "dev-tools")]
        Some("replay") if args.len() >= 2 => flicker::replay(&args[1]),
        #[cfg(all(target_os = "macos", feature = "dev-tools"))]
        Some("probe") if args.len() >= 2 => flicker::probe(&args[1]),
        #[cfg(feature = "dev-tools")]
        Some("image") if args.len() >= 3 => {
            let split = args.iter().any(|a| a == "--split");
            offline::run(&args[1], &args[2], split, 1.0)
        }
        #[cfg(not(target_os = "macos"))]
        Some(other) => anyhow::bail!("unknown command '{other}' (live mode is macOS-only for now)\n\n{USAGE}"),
        #[cfg(target_os = "macos")]
        Some(query) => overlay::run(query, args.iter().any(|a| a == "--pin"), !args.iter().any(|a| a == "--no-audio")),
    }
}

#[cfg(all(target_os = "macos", feature = "dev-tools"))]
/// `clearview audiotest <app> [--record]`: run the audio clean-up on the app for 15 s and
/// print levels; with --record, save before/after WAVs to samples/ for listening.
fn audio_test(query: &str, record: bool) -> anyhow::Result<()> {
    use std::sync::{Arc, Mutex};
    let target = capture::find(query)?;
    let info = capture::target_info(&target);
    let controls = dsp::Controls::defaults(false);
    let (rin, rout): (Arc<Mutex<Vec<f32>>>, Arc<Mutex<Vec<f32>>>) = Default::default();
    let (c2, i2, o2) = (controls.clone(), rin.clone(), rout.clone());
    let s = audio::Session::start(
        info.pid,
        Box::new(move || {
            let chain = Box::new(dsp::Chain::new(c2)?) as Box<dyn audio::Processor>;
            Ok(if record {
                Box::new(dsp::Recorder { inner: chain, input: i2, output: o2 }) as Box<dyn audio::Processor>
            } else {
                chain
            })
        }),
    )?;
    if dsp::is_builtin_speaker(&s.output_name) {
        controls.speaker.store(1, std::sync::atomic::Ordering::Relaxed);
    }
    println!("audio: {} → {} ({} Hz)\n{}", info.app, s.output_name, s.sample_rate, controls.describe());
    for _ in 0..15 {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let m = &s.meters;
        println!(
            "  in {:.4}  out {:.4}  underruns {}  overruns {}",
            audio::Meters::get(&m.in_rms),
            audio::Meters::get(&m.out_rms),
            m.underruns.load(std::sync::atomic::Ordering::Relaxed),
            m.overruns.load(std::sync::atomic::Ordering::Relaxed)
        );
    }
    drop(s);
    if record {
        dsp::write_wav("samples/audio_before.wav", &rin.lock().unwrap())?;
        dsp::write_wav("samples/audio_after.wav", &rout.lock().unwrap())?;
        println!("saved samples/audio_before.wav and samples/audio_after.wav");
    }
    Ok(())
}
