<p align="center">
  <img src="assets/icon.png" width="128" alt="ClearView icon">
</p>

<h1 align="center">ClearView</h1>

<p align="center">
  <b>Make dull, camcorded videos look clear and sound clean.</b><br>
  Fixes colour and light, removes grain and flicker, cuts crowd noise and lifts quiet dialogue.<br>
  Export a normal MP4 that plays anywhere, or enhance a player window live.
</p>

<p align="center">
  <a href="https://github.com/mzrikaz/clearview/actions/workflows/ci.yml"><img src="https://github.com/mzrikaz/clearview/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/mzrikaz/clearview/releases/latest"><img src="https://img.shields.io/github/v/release/mzrikaz/clearview?label=download&color=0e96aa" alt="Latest release"></a>
  <a href="https://github.com/mzrikaz/clearview/releases"><img src="https://img.shields.io/github/downloads/mzrikaz/clearview/total?color=1b2a5c" alt="Downloads"></a>
  <img src="https://img.shields.io/badge/macOS-14.2%2B-black?logo=apple" alt="macOS 14.2+">
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078D6?logo=windows" alt="Windows 10 | 11">
  <img src="https://img.shields.io/badge/made%20with-Rust-b7410e?logo=rust" alt="Made with Rust">
</p>

<p align="center">
  <img src="docs/screenshots/before-after.png" alt="Before and after: a washed-out, blue-tinted, grainy frame next to the corrected ClearView frame">
  <br><sub>Left: a camcorded-looking copy of <i>Big Buck Bunny</i>. Right: the same frame after ClearView.</sub>
</p>

## Download

| Platform | Download | Requirements |
|---|---|---|
| **macOS** (Apple Silicon & Intel) | [**ClearView-macOS.zip**](https://github.com/mzrikaz/clearview/releases/latest/download/ClearView-macOS.zip) | macOS 14.2 Sonoma or later |
| **Windows** (64-bit) | [**ClearView-Windows.zip**](https://github.com/mzrikaz/clearview/releases/latest/download/ClearView-Windows.zip) | Windows 10 or 11 |

Older versions and release notes: [Releases](https://github.com/mzrikaz/clearview/releases).
Both downloads include everything they need (ffmpeg included), so there's nothing else to install.

## What it does

<p align="center">
  <img src="docs/screenshots/app-export.png" width="760" alt="The ClearView window: a video loaded with a before/after preview and export settings">
</p>

**Picture**
- **Auto colour and light:** stretches washed-out blacks and whites, removes blue, green or yellow casts, and restores natural saturation. It adapts to every scene by itself.
- **Grain removal:** a motion-aware filter averages away camera grain where the picture is still and leaves moving things sharp, with no ghosting.
- **Flicker fix:** removes the brightness pulsing and rolling bands you get when a camera films a screen.
- **Smart sharpening:** sharpens soft detail without halos and without boosting the grain.

**Sound**
- **Crowd noise removal:** cuts cheering, whistles and high-pitched crowd screams, plus steady roar.
- **AI noise suppression:** [DeepFilterNet](https://github.com/Rikorose/DeepFilterNet) cleans hiss and room noise around voices.
- **Dialogue leveller:** lifts quiet lines within about a third of a second, and doesn't pump up the crowd.
- **Plays well everywhere:** loudness is set to the streaming standard (−16 LUFS) with no clipping, with no stereo tricks that cancel out on a single phone speaker.

**Two ways to use it**

| | macOS | Windows |
|---|:---:|:---:|
| **Export video**: save an enhanced MP4 that plays on any phone, TV or browser | ✅ | ✅ |
| **Live enhance**: improve a video while it plays in VLC, a browser or any player: picture | ✅ | ✅ (beta) |
| **Live enhance**: sound | ✅ | 🚧 planned |

## Install

### macOS
1. Download **ClearView-macOS.zip**, unzip it and drag **ClearView.app** into **Applications**.
2. The first time, **right-click the app → Open → Open**. The app isn't notarised by Apple yet, so a normal double-click is blocked the first time.
   If macOS says the app "is damaged", run this once in Terminal:
   ```sh
   xattr -dr com.apple.quarantine /Applications/ClearView.app
   ```
3. For **Live enhance**, allow ClearView under **System Settings → Privacy & Security → Screen & System Audio Recording** when asked, then restart the app.

### Windows
1. Download **ClearView-Windows.zip** and unzip it anywhere, e.g. `Documents\ClearView`.
2. Double-click **ClearView.exe**. If SmartScreen warns about an unknown app, click **More info → Run anyway**.
3. Keep `ffmpeg.exe` in the same folder as `ClearView.exe`.

## How to use

### Export an enhanced copy
1. Open ClearView and **drop a video** on the window, or click **Choose video…**.
2. Drag across the preview to compare **Original | ClearView**. Move the **Preview at** slider to check other scenes.
3. Pick the **crowd noise removal** strength: *Light*, *Balanced* (default) or *Maximum*.
4. Pick the **file size**: *Same as original* (default) or *Best quality* (about 2× bigger).
5. Click **Export 30 s sample** to try it quickly, or **Export video** for the whole file.
   The result is saved next to the original as `name.clearview.mp4`: H.264 + AAC, which plays on practically every device.

### Live enhance
1. Start playing your video in VLC, QuickTime, a browser, or any other player.
2. In ClearView open **Live enhance**, select the player window and click **Start on …**.
3. The enhanced picture is shown on top of the player, and on macOS its sound is replaced with the cleaned version. Clicks still go to the player.
   Fullscreen players work too.
4. Use the checkboxes to switch each improvement on or off. **Split compare** shows the original on the left half.

### Command line
The same app also works from a terminal:

```sh
clearview export movie.mkv                        # → movie.clearview.mp4
clearview export movie.mkv out.mp4 --start 600 --dur 60 --preset 2
clearview list                                    # windows you can enhance
clearview VLC                                     # live-enhance the VLC window
```

| Option | Meaning |
|---|---|
| `--preset 0/1/2` | Crowd noise removal: light / balanced (default) / maximum |
| `--crf 20` | Constant quality instead of "same size as original" (lower = better, bigger) |
| `--start s --dur s` | Export only part of the video |

On macOS the app binary is at `ClearView.app/Contents/MacOS/ClearView`.

## Build from source

Requirements: [Rust](https://rustup.rs) (stable) and [ffmpeg](https://ffmpeg.org) on your `PATH` (`brew install ffmpeg` / `winget install ffmpeg`).

```sh
git clone https://github.com/mzrikaz/clearview.git
cd clearview
cargo run --release                 # opens the app
cargo test                          # unit tests
./package.sh mac                    # → dist/ClearView.app
./package.sh windows                # → dist/ClearView-Windows.zip (cross-compiled with MinGW)
```

Developer tools for tuning (flicker probe, audio and video measurement commands) are left out of release builds. Enable them with `--features dev-tools`.

### Releasing
Bump `version` in `Cargo.toml`, commit, then push a matching tag. GitHub Actions builds both apps (universal macOS + Windows x64), bundles ffmpeg and publishes them on the Releases page:

```sh
git tag v0.1.1 && git push origin v0.1.1
```

The app checks the latest release when it starts and offers **Update and restart**, which downloads the zip for its platform and replaces itself. The release fails if the tag and `Cargo.toml` versions differ, since the app compares the two.

## How it works

```
video ─► ffmpeg decode ─► GPU (wgpu: Metal / DirectX 12)
                           ├─ deflicker (per-band brightness correction)
                           ├─ motion-adaptive temporal + edge-aware spatial denoise
                           ├─ auto levels · white balance · gamma · vibrance (per scene)
                           └─ contrast-adaptive sharpening ─► ffmpeg H.264 encode ─┐
audio ─► crowd-scream & whistle suppressor ─► crowd-roar gate ─► DeepFilterNet ─►  ├─► MP4
         dialogue leveller (speech-aware) ─► limiter ─► loudness −16 LUFS ─► AAC ──┘
```

Live mode captures the player window (macOS: ScreenCaptureKit; Windows: Windows.Graphics.Capture) and draws the enhanced picture in a click-through overlay that follows the window. On macOS a Core Audio process tap also takes over the player's sound, mutes the original, and plays the cleaned version in sync.

## Credits

- [DeepFilterNet](https://github.com/Rikorose/DeepFilterNet): AI speech enhancement (MIT / Apache-2.0)
- [FFmpeg](https://ffmpeg.org): video decoding and encoding. Release downloads bundle a GPL build, see [`packaging/THIRD_PARTY.txt`](packaging/THIRD_PARTY.txt).
- [egui](https://github.com/emilk/egui) and [wgpu](https://github.com/gfx-rs/wgpu): app window and GPU processing
- Demo footage: [*Big Buck Bunny*](https://peach.blender.org) © Blender Foundation, [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/). It was degraded on purpose for the "before" image.
