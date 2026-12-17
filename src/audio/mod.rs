//! Audio: the portable pieces (block size, processor trait, meters) plus the
//! platform's live capture path (macOS: Core Audio process tap).

#[cfg(feature = "dev-tools")]
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::*;

/// Frames per DSP block (10 ms at 48 kHz, DeepFilterNet's hop).
pub const HOP: usize = 480;

/// Processes interleaved stereo blocks of `HOP` frames in place.
pub trait Processor: 'static {
    fn process(&mut self, block: &mut [f32]);
}

#[cfg(feature = "dev-tools")]
#[derive(Default)]
pub struct Meters {
    /// RMS of input/output, stored as f32 bits.
    pub in_rms: AtomicU32,
    pub out_rms: AtomicU32,
    pub callbacks: AtomicU64,
    pub underruns: AtomicU64,
    pub overruns: AtomicU64,
}

#[cfg(feature = "dev-tools")]
impl Meters {
    pub fn get(a: &AtomicU32) -> f32 {
        f32::from_bits(a.load(Ordering::Relaxed))
    }
}

