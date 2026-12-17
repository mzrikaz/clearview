//! Audio clean-up chain for camcorded cinema audio, run on 10 ms stereo blocks:
//!
//! 1. `WhistleRemover` — audience whistles are loud, narrow, sustained tones. Find them
//!    in the spectrum and pull just those bins (and their harmonics) down to the
//!    surrounding level. Everything else passes untouched.
//! 2. DeepFilterNet — AI noise suppression for cheering, chatter, hiss, hum. Its
//!    attenuation is limited so the film's music and effects survive.
//! 3. `Leveler` — slowly raises quiet passages (soft dialogue) toward a target loudness,
//!    never lifts silence, and backs off quickly on loud parts.
//! 4. `SpeakerProfile` — for the Mac mini's single small speaker: mono-safe, cut the
//!    bass it can't play, add harmonics so the bass is still *heard*, add dialogue
//!    presence, and a look-ahead-free limiter so nothing distorts.

use crate::audio::{Processor, HOP};
use realfft::num_complex::Complex32;
use realfft::{RealFftPlanner, RealToComplex, ComplexToReal};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

const SR: f32 = 48_000.0;

// ---------------------------------------------------------------- biquad

#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn new(b0: f32, b1: f32, b2: f32, a0: f32, a1: f32, a2: f32) -> Self {
        Self { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0, z1: 0.0, z2: 0.0 }
    }
    fn highpass(f: f32, q: f32) -> Self {
        let w = std::f32::consts::TAU * f / SR;
        let (s, c) = w.sin_cos();
        let a = s / (2.0 * q);
        Self::new((1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0, 1.0 + a, -2.0 * c, 1.0 - a)
    }
    fn lowpass(f: f32, q: f32) -> Self {
        let w = std::f32::consts::TAU * f / SR;
        let (s, c) = w.sin_cos();
        let a = s / (2.0 * q);
        Self::new((1.0 - c) / 2.0, 1.0 - c, (1.0 - c) / 2.0, 1.0 + a, -2.0 * c, 1.0 - a)
    }
    fn peak(f: f32, q: f32, db: f32) -> Self {
        let w = std::f32::consts::TAU * f / SR;
        let (s, c) = w.sin_cos();
        let a = s / (2.0 * q);
        let g = 10f32.powf(db / 40.0);
        Self::new(1.0 + a * g, -2.0 * c, 1.0 - a * g, 1.0 + a / g, -2.0 * c, 1.0 - a / g)
    }
    #[inline]
    fn run(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

// ---------------------------------------------------------------- whistle remover

const N: usize = 1024;
const STEP: usize = 256;

pub struct WhistleRemover {
    fft: Arc<dyn RealToComplex<f32>>,
    ifft: Arc<dyn ComplexToReal<f32>>,
    window: Vec<f32>,
    inbuf: [Vec<f32>; 2],
    outbuf: [Vec<f32>; 2],
    pending: [std::collections::VecDeque<f32>; 2],
    score: Vec<f32>,
    pub gain: Vec<f32>,
    pub active_bins: usize,
    /// Crowd-roar gate: 0 off, 1 medium, 2 strong.
    pub crowd: u32,
    smooth_pow: Vec<f32>,
    sub_min: Vec<f32>,
    mins: std::collections::VecDeque<Vec<f32>>,
    sub_count: usize,
    noise: Vec<f32>,
    crowd_gain: Vec<f32>,
    /// Average dB removed by the crowd gate in the last frame (for status/tests).
    pub crowd_cut_db: f32,
    /// Crowd-scream ("keesuthal") suppressor on/off.
    pub shriek: bool,
    shriek_score: Vec<f32>,
    /// Number of scream lines suppressed in the last frame.
    pub shriek_bins: usize,
}

impl WhistleRemover {
    pub fn new() -> Self {
        let mut p = RealFftPlanner::<f32>::new();
        // sqrt-Hann analysis+synthesis windows at 75% overlap sum to a constant (1.5).
        let window = (0..N).map(|i| (0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / N as f32).cos()).sqrt()).collect();
        Self {
            fft: p.plan_fft_forward(N),
            ifft: p.plan_fft_inverse(N),
            window,
            inbuf: [vec![0.0; N], vec![0.0; N]],
            outbuf: [vec![0.0; N], vec![0.0; N]],
            pending: [Default::default(), Default::default()],
            score: vec![0.0; N / 2 + 1],
            gain: vec![1.0; N / 2 + 1],
            active_bins: 0,
            crowd: 1,
            smooth_pow: vec![0.0; N / 2 + 1],
            sub_min: vec![f32::MAX; N / 2 + 1],
            mins: Default::default(),
            sub_count: 0,
            noise: vec![0.0; N / 2 + 1],
            crowd_gain: vec![1.0; N / 2 + 1],
            crowd_cut_db: 0.0,
            shriek: true,
            shriek_score: vec![0.0; N / 2 + 1],
            shriek_bins: 0,
        }
    }

    fn frame(&mut self) {
        let nb = N / 2 + 1;
        let mut specs = [vec![Complex32::default(); nb], vec![Complex32::default(); nb]];
        for c in 0..2 {
            let mut x: Vec<f32> = self.inbuf[c].iter().zip(&self.window).map(|(a, w)| a * w).collect();
            self.fft.process(&mut x, &mut specs[c]).ok();
        }
        // Detect on the mono magnitude spectrum.
        let mag: Vec<f32> = (0..nb).map(|k| (specs[0][k].norm() + specs[1][k].norm()) * 0.5).collect();
        let bin_hz = SR / N as f32;
        let (lo, hi) = ((1000.0 / bin_hz) as usize, (7000.0 / bin_hz) as usize);
        let mut cand = vec![false; nb];
        let mut sorted = Vec::with_capacity(32);
        for k in lo..hi {
            if mag[k] < mag[k - 1] || mag[k] < mag[k + 1] {
                continue;
            }
            sorted.clear();
            sorted.extend((k - 12..=k + 12).filter(|&j| j.abs_diff(k) > 2).map(|j| mag[j]));
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let floor = sorted[sorted.len() / 2].max(1e-6);
            // A whistle towers ~20 dB above its neighbourhood and is loud in absolute terms.
            if mag[k] > 10.0 * floor && mag[k] > 0.02 {
                cand[k] = true;
            }
        }
        // Persistence: a whistle lasts; transient clicks and most music notes with rich
        // harmonics don't stay this peaky. Allow ±2 bins of pitch glide.
        let mut active = 0;
        for k in lo..hi {
            let hit = (k.saturating_sub(2)..=k + 2).any(|j| cand.get(j).copied().unwrap_or(false));
            self.score[k] = self.score[k] * 0.8 + if hit { 1.0 } else { 0.0 };
        }
        let mut target = vec![1f32; nb];
        for k in lo..hi {
            if self.score[k] > 2.8 && cand[k] {
                active += 1;
                // Pull the peak and its harmonics down to the local floor.
                for h in 1..=3 {
                    let kh = k * h;
                    if kh + 3 >= nb {
                        break;
                    }
                    let local = (mag[kh - 6] + mag[kh + 6]) * 0.5;
                    for j in kh - 2..=kh + 2 {
                        let g = (local / mag[j].max(1e-6)).clamp(0.03, 1.0);
                        target[j] = target[j].min(g);
                    }
                }
            }
        }
        self.active_bins = active;
        if self.shriek {
            self.shrieks(&mag, &mut target);
        } else {
            self.shriek_bins = 0;
        }
        for k in 0..nb {
            // Fast attack, ~100 ms release.
            let a = if target[k] < self.gain[k] { 0.6 } else { 0.1 };
            self.gain[k] += (target[k] - self.gain[k]) * a;
        }
        self.crowd_gate(&mag);
        for c in 0..2 {
            for k in 0..nb {
                specs[c][k] *= self.gain[k] * self.crowd_gain[k];
            }
            specs[c][0].im = 0.0;
            specs[c][nb - 1].im = 0.0;
            let mut y = vec![0f32; N];
            self.ifft.process(&mut specs[c], &mut y).ok();
            let norm = 1.0 / (N as f32 * 1.5);
            for i in 0..N {
                self.outbuf[c][i] += y[i] * self.window[i] * norm;
            }
            // First STEP samples are complete.
            self.pending[c].extend(self.outbuf[c][..STEP].iter().copied());
            self.outbuf[c].copy_within(STEP.., 0);
            for v in &mut self.outbuf[c][N - STEP..] {
                *v = 0.0;
            }
        }
    }

    /// Crowd screams ("keesuthal"): high-pitched, gliding, near-pure tones from many
    /// people, 0.8–7 kHz. Unlike speech, whose harmonics sit in a dense comb only
    /// 100–400 Hz apart, a scream is an isolated narrow line. Find lines that stand
    /// out from their neighbourhood, skip those flanked by a harmonic comb (voice,
    /// instruments), require them to last a few frames, then pull each line and its
    /// overtones down to the surrounding level.
    fn shrieks(&mut self, mag: &[f32], target: &mut [f32]) {
        let nb = mag.len();
        let bin_hz = SR / N as f32;
        let (lo, hi) = ((800.0 / bin_hz) as usize, (7000.0 / bin_hz) as usize);
        let comb_hi = (2500.0 / bin_hz) as usize;
        let mut floor = vec![0f32; nb];
        let mut tmp = [0f32; 25];
        for k in lo..(hi * 3).min(nb - 13) {
            tmp.copy_from_slice(&mag[k - 12..=k + 12]);
            tmp.sort_unstable_by(|a, b| a.total_cmp(b));
            floor[k] = tmp[12];
        }
        let peak: Vec<bool> = (0..nb)
            .map(|k| k >= lo && k < hi && mag[k] >= mag[k - 1] && mag[k] >= mag[k + 1] && mag[k] > 4.0 * floor[k].max(1e-9))
            .collect();
        let mut cand = vec![false; nb];
        for k in lo..hi {
            if !peak[k] {
                continue;
            }
            // A comb neighbour only counts if it's of comparable strength (within
            // ~12 dB): a loud scream over quieter voice harmonics is still a scream.
            let near = |j: usize| peak[j] && mag[j] * 4.0 > mag[k];
            let left = (2..=8).any(|d| k >= lo + d && near(k - d));
            let right = (2..=8).any(|d| k + d < hi && near(k + d));
            cand[k] = !(left && right && k < comb_hi);
        }
        let mut n = 0;
        for k in lo..hi {
            // Screams glide in pitch: allow ±3 bins between frames.
            let hit = (k - 3..=k + 3).any(|j| cand[j]);
            self.shriek_score[k] = self.shriek_score[k] * 0.8 + if hit { 1.0 } else { 0.0 };
            if !(cand[k] && self.shriek_score[k] > 2.0) {
                continue;
            }
            n += 1;
            for h in 1..=3 {
                let kh = k * h;
                if kh + 4 >= nb || floor[kh] == 0.0 {
                    break;
                }
                for j in kh - 3..=kh + 3 {
                    let g = (floor[kh] / mag[j].max(1e-9)).clamp(0.05, 1.0);
                    target[j] = target[j].min(g);
                }
            }
        }
        self.shriek_bins = n;
    }

    /// Crowd roar ("keesuthal"/cheering) is a dense, fairly steady wash under the film's
    /// sound. Track each frequency's floor with minimum statistics over ~1.5 s and
    /// subtract it (Wiener-style), keeping whatever rises above it: dialogue, music
    /// notes, effects.
    fn crowd_gate(&mut self, mag: &[f32]) {
        let nb = mag.len();
        // ~1.5 s window as 8 sub-windows of 35 frames (256-sample hops).
        const SUB: usize = 35;
        const SUBS: usize = 8;
        for k in 0..nb {
            let p = mag[k] * mag[k];
            self.smooth_pow[k] = 0.7 * self.smooth_pow[k] + 0.3 * p;
            self.sub_min[k] = self.sub_min[k].min(self.smooth_pow[k]);
        }
        self.sub_count += 1;
        if self.sub_count == SUB {
            self.sub_count = 0;
            self.mins.push_back(std::mem::replace(&mut self.sub_min, vec![f32::MAX; nb]));
            if self.mins.len() > SUBS {
                self.mins.pop_front();
            }
            for k in 0..nb {
                // Minimum of a noisy power estimate sits below the true mean: scale up.
                self.noise[k] = self.mins.iter().map(|m| m[k]).fold(f32::MAX, f32::min) * 2.0;
            }
        }
        if self.crowd == 0 || self.mins.is_empty() {
            self.crowd_gain.iter_mut().for_each(|g| *g = 1.0);
            self.crowd_cut_db = 0.0;
            return;
        }
        let (over, floor) = if self.crowd >= 2 { (2.5, 0.1) } else { (1.4, 0.25) };
        let bin_hz = SR / N as f32;
        let mut raw = vec![1f32; nb];
        for k in 0..nb {
            if (k as f32) * bin_hz < 200.0 {
                continue; // leave the bass (music, effects) alone
            }
            let snr = self.smooth_pow[k] / self.noise[k].max(1e-12);
            raw[k] = (1.0 - over / snr).max(0.0).sqrt().max(floor);
        }
        let mut cut = 0f32;
        for k in 0..nb {
            // Smooth across neighbouring bins and over time: avoids "musical noise" chirps.
            let f = (raw[k.saturating_sub(1)] + 2.0 * raw[k] + raw[(k + 1).min(nb - 1)]) * 0.25;
            self.crowd_gain[k] = 0.5 * self.crowd_gain[k] + 0.5 * f;
            cut += -20.0 * self.crowd_gain[k].max(1e-3).log10();
        }
        self.crowd_cut_db = cut / nb as f32;
    }

    /// Process interleaved stereo in place (adds N samples of latency).
    pub fn process(&mut self, block: &mut [f32]) {
        let frames = block.len() / 2;
        let mut fed = 0;
        while fed < frames {
            // How many samples until the next hop is due.
            let take = (STEP - self.inbuf_fill()).min(frames - fed);
            for c in 0..2 {
                for f in 0..take {
                    self.inbuf[c].push(block[(fed + f) * 2 + c]);
                }
            }
            fed += take;
            if self.inbuf_fill() == STEP {
                for c in 0..2 {
                    let len = self.inbuf[c].len();
                    self.inbuf[c].drain(..len - N);
                }
                self.frame();
            }
        }
        for f in 0..frames {
            for c in 0..2 {
                block[f * 2 + c] = self.pending[c].pop_front().unwrap_or(0.0);
            }
        }
    }

    fn inbuf_fill(&self) -> usize {
        self.inbuf[0].len() - N
    }
}

// ---------------------------------------------------------------- leveler

pub struct Leveler {
    voice_band: [Biquad; 2],
    env: f32,
    gain_db: f32,
    pub target_db: f32,
    pub max_boost_db: f32,
    /// 0..1: how sure we are that what's playing is speech (from DeepFilterNet's SNR).
    /// Crowd screaming sounds voice-like, so without this the leveller would lift it
    /// right back to dialogue level.
    pub speech: f32,
}

impl Leveler {
    pub fn new() -> Self {
        Self {
            voice_band: [Biquad::highpass(250.0, 0.7), Biquad::lowpass(4000.0, 0.7)],
            env: 0.0,
            gain_db: 0.0,
            // Voice-band target. Loud enough for a small speaker; the limiter after the
            // speaker profile catches peaks.
            target_db: -12.0,
            max_boost_db: 15.0,
            speech: 1.0,
        }
    }

    pub fn process(&mut self, block: &mut [f32]) {
        // Level of the voice band over ~300 ms.
        let mut e = 0f32;
        for f in block.chunks_exact(2) {
            let m = 0.5 * (f[0] + f[1]);
            let v0 = self.voice_band[0].run(m);
            let v = self.voice_band[1].run(v0);
            e += v * v;
        }
        e /= (block.len() / 2) as f32;
        // Track loudness in dB (~70 ms): reacts as fast to a sudden drop as to a rise.
        let block_db = 10.0 * e.max(1e-12).log10();
        if self.env == 0.0 {
            self.env = block_db;
        }
        self.env += (block_db - self.env) * 0.15;
        let level_db = self.env;
        // Below -55 dB it's silence or room tone: don't pump it up.
        let want = if level_db < -55.0 { 0.0 } else { (self.target_db - level_db).clamp(-3.0, self.max_boost_db) };
        // No speech (crowd, roar): don't boost, and duck by up to 6 dB.
        let w = self.speech.clamp(0.0, 1.0);
        let want = if want > 0.0 { want * w } else { want } - 6.0 * (1.0 - w);
        // Rise in ~0.3 s so a line that suddenly drops is lifted while it's still being
        // spoken; fall in ~0.1 s on loud moments so nothing booms.
        let rate = if want > self.gain_db { 0.05 } else { 0.12 };
        self.gain_db += (want - self.gain_db) * rate;
        let g = 10f32.powf(self.gain_db / 20.0);
        for s in block.iter_mut() {
            *s *= g;
        }
    }
}

// ---------------------------------------------------------------- speaker profile

pub struct SpeakerProfile {
    hp: Biquad,
    bass_src: [Biquad; 2],
    bass_out: [Biquad; 2],
    presence: Biquad,
    limiter_gain: f32,
}

impl SpeakerProfile {
    pub fn mac_mini() -> Self {
        Self {
            // The built-in speaker can't move air below ~150 Hz: cutting it frees headroom.
            hp: Biquad::highpass(140.0, 0.7),
            bass_src: [Biquad::highpass(40.0, 0.7), Biquad::lowpass(140.0, 0.7)],
            bass_out: [Biquad::highpass(160.0, 0.7), Biquad::lowpass(500.0, 0.7)],
            presence: Biquad::peak(3000.0, 0.9, 3.0),
            limiter_gain: 1.0,
        }
    }

    pub fn process(&mut self, block: &mut [f32]) {
        for f in block.chunks_exact_mut(2) {
            // Mono first: one speaker, and stereo tricks would cancel when folded.
            let x = 0.5 * (f[0] + f[1]);
            // Psychoacoustic bass: harmonics of the 40–140 Hz content, placed where the
            // speaker can play them; the ear fills in the missing fundamental.
            let b0 = self.bass_src[0].run(x);
            let b = self.bass_src[1].run(b0);
            let harm = (b * 4.0).tanh() * 0.25 + b.abs() * 0.6;
            let h0 = self.bass_out[0].run(harm);
            let harm = self.bass_out[1].run(h0);
            let y = self.presence.run(self.hp.run(x)) + harm * 0.8;
            // Peak limiter: instant attack, ~50 ms release, ceiling -1 dBFS.
            let peak = y.abs() * self.limiter_gain;
            if peak > 0.89 {
                self.limiter_gain = 0.89 / y.abs();
            } else {
                self.limiter_gain += (1.0 - self.limiter_gain) * 0.0004;
            }
            let out = y * self.limiter_gain;
            f[0] = out;
            f[1] = out;
        }
    }
}

/// Stereo peak limiter (linked, -1 dBFS ceiling) for normal speakers/headphones and
/// exported files, where the Mac mini speaker profile is off.
pub struct Limiter {
    gain: f32,
}

impl Limiter {
    pub fn new() -> Self {
        Self { gain: 1.0 }
    }

    pub fn process(&mut self, block: &mut [f32]) {
        for f in block.chunks_exact_mut(2) {
            let peak = f[0].abs().max(f[1].abs());
            if peak * self.gain > 0.89 {
                self.gain = 0.89 / peak;
            } else {
                self.gain += (1.0 - self.gain) * 0.0004;
            }
            f[0] *= self.gain;
            f[1] *= self.gain;
        }
    }
}

// ---------------------------------------------------------------- the chain

/// Live-tunable settings shared with the UI thread.
#[derive(Default)]
pub struct Controls {
    /// 0 = off, else max dB of noise suppression.
    pub denoise_db: AtomicU32,
    pub whistle: AtomicU32,
    /// Crowd-roar gate: 0 off, 1 medium, 2 strong.
    pub crowd: AtomicU32,
    /// Crowd-scream suppressor.
    pub shriek: AtomicU32,
    pub level: AtomicU32,
    pub speaker: AtomicU32,
    pub bypass: AtomicU32,
}

pub fn flag(a: &AtomicU32) -> bool {
    a.load(Ordering::Relaxed) != 0
}

pub struct Chain {
    pub whistle: WhistleRemover,
    df: df::tract::DfTract,
    df_lim: f32,
    leveler: Leveler,
    speaker: SpeakerProfile,
    limiter: Limiter,
    pub controls: Arc<Controls>,
    noisy: ndarray::Array2<f32>,
    enh: ndarray::Array2<f32>,
    /// DeepFilterNet's local speech-to-noise estimate (dB), smoothed.
    pub speech_snr: f32,
}

impl Chain {
    pub fn new(controls: Arc<Controls>) -> anyhow::Result<Self> {
        let lim = controls.denoise_db.load(Ordering::Relaxed) as f32;
        let df = df::tract::DfTract::new(
            df::tract::DfParams::default(),
            &df::tract::RuntimeParams::default_with_ch(2).with_atten_lim(lim.max(1.0)),
        )?;
        anyhow::ensure!(df.hop_size == HOP, "unexpected DeepFilterNet hop {}", df.hop_size);
        Ok(Self {
            whistle: WhistleRemover::new(),
            df,
            df_lim: lim,
            leveler: Leveler::new(),
            speaker: SpeakerProfile::mac_mini(),
            limiter: Limiter::new(),
            controls,
            noisy: ndarray::Array2::zeros((2, HOP)),
            enh: ndarray::Array2::zeros((2, HOP)),
            speech_snr: 20.0,
        })
    }
}

impl Processor for Chain {
    fn process(&mut self, block: &mut [f32]) {
        let c = &self.controls;
        if flag(&c.bypass) {
            return;
        }
        self.whistle.crowd = c.crowd.load(Ordering::Relaxed);
        self.whistle.shriek = flag(&c.shriek);
        if flag(&c.whistle) || self.whistle.crowd > 0 || self.whistle.shriek {
            // Whistle detection always runs inside; only its gains are skipped when off.
            if !flag(&c.whistle) {
                self.whistle.gain.iter_mut().for_each(|g| *g = 1.0);
            }
            self.whistle.process(block);
        }
        let lim = c.denoise_db.load(Ordering::Relaxed) as f32;
        if lim > 0.0 {
            if lim != self.df_lim {
                self.df.set_atten_lim(lim);
                self.df_lim = lim;
            }
            for f in 0..HOP {
                self.noisy[[0, f]] = block[f * 2];
                self.noisy[[1, f]] = block[f * 2 + 1];
            }
            if let Ok(lsnr) = self.df.process(self.noisy.view(), self.enh.view_mut()) {
                self.speech_snr += (lsnr - self.speech_snr) * 0.05;
                for f in 0..HOP {
                    block[f * 2] = self.enh[[0, f]];
                    block[f * 2 + 1] = self.enh[[1, f]];
                }
            }
        }
        if flag(&c.level) {
            // SNR pinned at DeepFilterNet's floor (-15 dB) = noise/crowd only.
            self.leveler.speech = if lim > 0.0 { (self.speech_snr + 14.6) / 2.5 } else { 1.0 };
            self.leveler.process(block);
        }
        if flag(&c.speaker) {
            self.speaker.process(block);
        } else {
            self.limiter.process(block);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(f: f32, amp: f32, n: usize, offset: usize) -> Vec<f32> {
        (0..n).flat_map(|i| {
            let v = amp * (std::f32::consts::TAU * f * (i + offset) as f32 / SR).sin();
            [v, v]
        }).collect()
    }

    fn band_energy(x: &[f32], f: f32) -> f32 {
        // Goertzel on the left channel.
        let k = std::f32::consts::TAU * f / SR;
        let (mut s1, mut s2) = (0f32, 0f32);
        for v in x.iter().step_by(2) {
            let s = v + 2.0 * k.cos() * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        s1 * s1 + s2 * s2 - 2.0 * k.cos() * s1 * s2
    }

    #[test]
    fn whistle_is_removed_but_speechlike_noise_kept() {
        let mut w = WhistleRemover::new();
        w.crowd = 0; // this test is about whistles only; the steady hiss here *is* what the crowd gate removes
        let mut seed = 7u32;
        let mut before = vec![];
        let mut after = vec![];
        for blk in 0..300 {
            let mut b = tone(2800.0, 0.3, HOP, blk * HOP); // whistle
            for s in b.iter_mut() {
                seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                *s += 0.05 * ((seed >> 16) as f32 / 32768.0 - 1.0); // broadband "film" sound
            }
            before.extend_from_slice(&b);
            w.process(&mut b);
            after.extend_from_slice(&b);
        }
        let tail = before.len() / 2; // after detection settled
        let wb = band_energy(&before[tail..], 2800.0);
        let wa = band_energy(&after[tail - N * 2..after.len() - N * 2], 2800.0);
        let nb = band_energy(&before[tail..], 1700.0);
        let na = band_energy(&after[tail - N * 2..after.len() - N * 2], 1700.0);
        assert!(wa < wb * 0.05, "whistle should drop >13 dB: {}", 10.0 * (wa / wb).log10());
        assert!(na > nb * 0.5, "other content should stay: {}", 10.0 * (na / nb).log10());
    }

    /// A crowd scream (isolated gliding 1.9–2.3 kHz line) is cut, while a voice-like
    /// harmonic comb (f0 150 Hz) right under it keeps its level.
    #[test]
    fn crowd_scream_cut_but_voice_comb_kept() {
        let mut w = WhistleRemover::new();
        w.crowd = 0;
        let sr = SR;
        let (mut before, mut after) = (vec![], vec![]);
        let mut ph = 0f32;
        for blk in 0..400 {
            let mut b = vec![0f32; HOP * 2];
            for i in 0..HOP {
                let t = (blk * HOP + i) as f32 / sr;
                let mut v = 0.0;
                for h in 1..=26 {
                    v += 0.04 / h as f32 * (std::f32::consts::TAU * 150.0 * h as f32 * t).sin();
                }
                // Scream gliding up and down by ±200 Hz, twice a second.
                let f = 2100.0 + 200.0 * (std::f32::consts::TAU * 2.0 * t).sin();
                ph += std::f32::consts::TAU * f / sr;
                v += 0.1 * ph.sin();
                b[i * 2] = v;
                b[i * 2 + 1] = v;
            }
            before.extend_from_slice(&b);
            w.process(&mut b);
            after.extend_from_slice(&b);
        }
        let tail = before.len() / 2;
        let a = &after[tail - N * 2..after.len() - N * 2];
        let b = &before[tail..];
        let scream = |x: &[f32]| (1900..=2300).step_by(50).map(|f| band_energy(x, f as f32)).sum::<f32>();
        let voice = |x: &[f32]| [300.0, 450.0, 600.0, 750.0].iter().map(|&f| band_energy(x, f)).sum::<f32>();
        let s_db = 10.0 * (scream(a) / scream(b)).log10();
        let v_db = 10.0 * (voice(a) / voice(b)).log10();
        assert!(s_db < -7.0, "scream should drop: {s_db:.1} dB");
        assert!(v_db > -1.5, "voice should stay: {v_db:.1} dB");
    }

    #[test]
    fn leveler_lifts_quiet_dialogue_not_silence() {
        let mut l = Leveler::new();
        let mut quiet = vec![];
        for blk in 0..500 {
            let mut b = tone(800.0, 0.01, HOP, blk * HOP); // -40 dBFS "speech"
            l.process(&mut b);
            quiet = b;
        }
        let rms = (quiet.iter().map(|v| v * v).sum::<f32>() / quiet.len() as f32).sqrt();
        let in_rms = 0.01 / 2f32.sqrt();
        let boost_db = 20.0 * (rms / in_rms).log10();
        assert!(boost_db > 10.0, "quiet speech should be boosted ~+12 dB, got {boost_db:.1} dB");
        let mut l = Leveler::new();
        for blk in 0..500 {
            let mut b = tone(800.0, 0.0005, HOP, blk * HOP); // -66 dBFS: silence/room tone
            l.process(&mut b);
        }
        assert!(l.gain_db.abs() < 0.5, "silence must not be lifted, gain {}", l.gain_db);
    }

    #[test]
    fn sudden_quiet_dialogue_is_lifted_fast() {
        let mut l = Leveler::new();
        // 3 s of normal dialogue at the target level, then it suddenly drops by 15 dB.
        let normal = 10f32.powf(-12.0 / 20.0) * 2f32.sqrt();
        for blk in 0..300 {
            let mut b = tone(800.0, normal, HOP, blk * HOP);
            l.process(&mut b);
        }
        let quiet = normal * 10f32.powf(-15.0 / 20.0);
        let mut out = vec![];
        for blk in 300..350 {
            // 0.5 s after the drop
            let mut b = tone(800.0, quiet, HOP, blk * HOP);
            l.process(&mut b);
            out = b;
        }
        let rms = (out.iter().map(|v| v * v).sum::<f32>() / out.len() as f32).sqrt();
        let in_rms = quiet / 2f32.sqrt();
        let lifted = 20.0 * (rms / in_rms).log10();
        assert!(lifted > 11.0, "within 0.5 s the quiet line should be lifted >11 dB, got {lifted:.1}");
    }

    #[test]
    fn speaker_profile_never_clips() {
        let mut s = SpeakerProfile::mac_mini();
        let mut peak = 0f32;
        for blk in 0..200 {
            let mut b = tone(80.0, 1.0, HOP, blk * HOP);
            let t = tone(3000.0, 0.9, HOP, blk * HOP);
            for (x, y) in b.iter_mut().zip(t) {
                *x += y;
            }
            s.process(&mut b);
            peak = b.iter().fold(peak, |p, v| p.max(v.abs()));
        }
        assert!(peak <= 0.9, "peak {peak}");
    }
}

/// Wraps a processor and keeps a copy of what went in and came out (for A/B listening).
#[cfg(all(target_os = "macos", feature = "dev-tools"))]
pub struct Recorder {
    pub inner: Box<dyn Processor>,
    pub input: Arc<std::sync::Mutex<Vec<f32>>>,
    pub output: Arc<std::sync::Mutex<Vec<f32>>>,
}

#[cfg(all(target_os = "macos", feature = "dev-tools"))]
impl Processor for Recorder {
    fn process(&mut self, block: &mut [f32]) {
        self.input.lock().unwrap().extend_from_slice(block);
        self.inner.process(block);
        self.output.lock().unwrap().extend_from_slice(block);
    }
}

/// Minimal 32-bit float stereo WAV writer.
#[cfg(any(test, feature = "dev-tools"))]
pub fn write_wav(path: &str, samples: &[f32]) -> std::io::Result<()> {
    let data_len = (samples.len() * 4) as u32;
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&48_000u32.to_le_bytes());
    b.extend_from_slice(&(48_000u32 * 8).to_le_bytes());
    b.extend_from_slice(&8u16.to_le_bytes());
    b.extend_from_slice(&32u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        b.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, b)
}

impl Controls {
    pub fn defaults(builtin_speaker: bool) -> Arc<Self> {
        let c = Self::default();
        c.denoise_db.store(15, Ordering::Relaxed);
        c.whistle.store(1, Ordering::Relaxed);
        c.crowd.store(1, Ordering::Relaxed);
        c.shriek.store(1, Ordering::Relaxed);
        c.level.store(1, Ordering::Relaxed);
        c.speaker.store(builtin_speaker as u32, Ordering::Relaxed);
        Arc::new(c)
    }

    pub fn describe(&self) -> String {
        if flag(&self.bypass) {
            return "audio: original".into();
        }
        let dn = self.denoise_db.load(Ordering::Relaxed);
        format!(
            "audio [{}]: crowd gate {} | screams {} | AI noise cut {} | whistles {} | voice leveller {} | Mac mini speaker {}",
            self.preset_name(),
            ["off", "medium", "strong"][self.crowd.load(Ordering::Relaxed).min(2) as usize],
            if flag(&self.shriek) { "cut" } else { "off" },
            if dn == 0 { "off".to_string() } else { format!("{dn} dB") },
            if flag(&self.whistle) { "on" } else { "off" },
            if flag(&self.level) { "on" } else { "off" },
            if flag(&self.speaker) { "on" } else { "off" },
        )
    }

    /// Presets: 0 light, 1 balanced, 2 max crowd removal.
    pub fn preset(&self, p: u32) {
        let (crowd, dn) = match p {
            0 => (0, 8),
            1 => (1, 15),
            _ => (2, 30),
        };
        self.crowd.store(crowd, Ordering::Relaxed);
        self.denoise_db.store(dn, Ordering::Relaxed);
        self.whistle.store(1, Ordering::Relaxed);
        self.shriek.store((p > 0) as u32, Ordering::Relaxed);
    }

    pub fn preset_name(&self) -> &'static str {
        match (self.crowd.load(Ordering::Relaxed), self.denoise_db.load(Ordering::Relaxed)) {
            (0, 8) => "LIGHT",
            (1, 15) => "BALANCED",
            (2, 30) => "MAX CROWD REMOVAL",
            _ => "custom",
        }
    }

    /// Handle an audio key. Returns true if it was one.
    pub fn key(&self, k: &str) -> bool {
        let toggle = |a: &AtomicU32| a.store(!flag(a) as u32, Ordering::Relaxed);
        match k {
            "a" => toggle(&self.bypass),
            "w" => toggle(&self.whistle),
            "k" => toggle(&self.shriek),
            "p" => {
                let next = match self.preset_name() {
                    "LIGHT" => 1,
                    "BALANCED" => 2,
                    _ => 0,
                };
                self.preset(next);
            }
            "p0" => self.preset(0),
            "p1" => self.preset(1),
            "p2" => self.preset(2),
            "g" => self.crowd.store((self.crowd.load(Ordering::Relaxed) + 1) % 3, Ordering::Relaxed),
            "l" => toggle(&self.level),
            "m" => toggle(&self.speaker),
            "n" => {
                // off → light (8 dB) → balanced (15) → strong (30) → off
                let next = match self.denoise_db.load(Ordering::Relaxed) {
                    0 => 8,
                    8 => 15,
                    15 => 30,
                    _ => 0,
                };
                self.denoise_db.store(next, Ordering::Relaxed);
            }
            _ => return false,
        }
        true
    }
}

/// Is this output the Mac's own small built-in speaker?
pub fn is_builtin_speaker(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("speaker") && (n.contains("mac mini") || n.contains("macbook") || n.contains("imac") || n.contains("built-in"))
}

#[cfg(any(test, feature = "dev-tools"))]
/// Read a WAV written by `write_wav` (float32 stereo 48 kHz).
pub fn read_wav(path: &str) -> anyhow::Result<Vec<f32>> {
    let b = std::fs::read(path)?;
    anyhow::ensure!(b.len() > 44 && &b[0..4] == b"RIFF", "not a WAV file");
    // Walk the chunks to find "data" (ffmpeg writes extra chunks before it).
    let mut i = 12;
    let mut start = 44;
    while i + 8 <= b.len() {
        let len = u32::from_le_bytes([b[i + 4], b[i + 5], b[i + 6], b[i + 7]]) as usize;
        if &b[i..i + 4] == b"data" {
            start = i + 8;
            break;
        }
        i += 8 + len + (len & 1);
    }
    Ok(b[start..].chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
}

#[cfg(feature = "dev-tools")]
/// `clearview audiofile <in.wav> <out.wav>`: run the full chain offline (for tuning).
pub fn process_file(input: &str, output: &str) -> anyhow::Result<()> {
    let x = read_wav(input)?;
    let controls = Controls::defaults(true);
    if let Some(db) = std::env::var("CLEARVIEW_DENOISE").ok().and_then(|v| v.parse().ok()) {
        controls.denoise_db.store(db, Ordering::Relaxed);
    }
    if let Some(p) = std::env::var("CLEARVIEW_PRESET").ok().and_then(|v| v.parse().ok()) {
        controls.preset(p);
    }
    if let Some(g) = std::env::var("CLEARVIEW_CROWD").ok().and_then(|v| v.parse().ok()) {
        controls.crowd.store(g, Ordering::Relaxed);
    }
    if let Some(k) = std::env::var("CLEARVIEW_SPEAKER").ok().and_then(|v| v.parse().ok()) {
        controls.speaker.store(k, Ordering::Relaxed);
    }
    if let Some(k) = std::env::var("CLEARVIEW_SHRIEK").ok().and_then(|v| v.parse().ok()) {
        controls.shriek.store(k, Ordering::Relaxed);
    }
    let mut chain = Chain::new(controls)?;
    let mut out = Vec::with_capacity(x.len());
    let (mut blocks, mut whistle_blocks, mut crowd_cut, mut shriek_blocks) = (0, 0, 0f32, 0);
    for blk in x.chunks_exact(HOP * 2) {
        let mut b = blk.to_vec();
        chain.process(&mut b);
        blocks += 1;
        if chain.whistle.active_bins > 0 {
            whistle_blocks += 1;
        }
        crowd_cut += chain.whistle.crowd_cut_db;
        if std::env::var("CLEARVIEW_LSNR").is_ok() && blocks % 100 == 0 {
            println!("{:5.1}s snr {:5.1}", blocks as f32 * HOP as f32 / SR, chain.speech_snr);
        }
        if chain.whistle.shriek_bins > 0 {
            shriek_blocks += 1;
        }
        out.extend_from_slice(&b);
    }
    println!("crowd gate: average {:.1} dB removed", crowd_cut / blocks.max(1) as f32);
    println!("scream suppressor active in {:.0}% of blocks", 100.0 * shriek_blocks as f32 / blocks.max(1) as f32);
    println!(
        "whistle remover active in {whistle_blocks} of {blocks} blocks ({:.1}%)",
        100.0 * whistle_blocks as f32 / blocks.max(1) as f32
    );
    write_wav(output, &out)?;
    Ok(())
}
