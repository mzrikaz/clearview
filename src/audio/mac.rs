//! Live audio path: Core Audio process tap on the player → our DSP → speakers.
//!
//! * A process tap (macOS 14.2+) receives the player's audio. With
//!   `MutedWhenTapped`, macOS silences the player's own output only while we're
//!   reading the tap, so you never hear the original and the cleaned version at once,
//!   and the player is back to normal the moment ClearView stops.
//! * A private aggregate device = [default output device] + [tap]. Its IO callback
//!   gets the tap as input and writes our processed audio to the real speakers, on
//!   one clock (no drift between capture and playback).
//! * The callback only moves samples through lock-free ring buffers; the heavy DSP
//!   (AI noise suppression etc.) runs on a worker thread, `HOP` frames at a time.

use anyhow::{bail, Context, Result};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AnyThread;
use objc2_core_audio::*;
use objc2_core_audio_types::{AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp};
use objc2_foundation::{NSArray, NSDictionary, NSMutableDictionary, NSNumber, NSString};
use std::cell::RefCell;
use std::ffi::{c_void, CStr};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[cfg(feature = "dev-tools")]
use super::Meters;
use super::{Processor, HOP};

fn addr(sel: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress { mSelector: sel, mScope: scope, mElement: kAudioObjectPropertyElementMain }
}

unsafe fn get_prop<T: Copy>(obj: AudioObjectID, sel: u32, scope: u32, qualifier: Option<&[u8]>) -> Result<T> {
    let a = addr(sel, scope);
    let mut size = std::mem::size_of::<T>() as u32;
    let mut out = std::mem::MaybeUninit::<T>::zeroed();
    let (qs, qp) = qualifier.map_or((0, std::ptr::null()), |q| (q.len() as u32, q.as_ptr() as *const c_void));
    let st = unsafe {
        AudioObjectGetPropertyData(
            obj,
            NonNull::from(&a),
            qs,
            qp,
            NonNull::from(&mut size),
            NonNull::new(out.as_mut_ptr() as *mut c_void).unwrap(),
        )
    };
    if st != 0 {
        bail!("AudioObjectGetPropertyData('{}') failed: {}", fourcc(sel), st);
    }
    Ok(unsafe { out.assume_init() })
}

unsafe fn get_string(obj: AudioObjectID, sel: u32) -> Result<Retained<NSString>> {
    // CFStringRef is toll-free bridged to NSString; Core Audio hands us a +1 reference.
    let p: *mut NSString = unsafe { get_prop(obj, sel, kAudioObjectPropertyScopeGlobal, None)? };
    unsafe { Retained::from_raw(p) }.context("null string property")
}

fn fourcc(v: u32) -> String {
    v.to_be_bytes().iter().map(|&b| b as char).collect()
}

fn ns(s: &CStr) -> Retained<NSString> {
    NSString::from_str(s.to_str().unwrap())
}

fn any<T: objc2::Message>(r: &Retained<T>) -> &AnyObject {
    // Every Objective-C object can be put in a dictionary.
    unsafe { &*(Retained::as_ptr(r) as *const AnyObject) }
}

/// Copy interleaved stereo out of an AudioBufferList (interleaved or planar float32).
unsafe fn read_stereo(list: *const AudioBufferList, out: &mut Vec<f32>) -> usize {
    out.clear();
    let n = unsafe { (*list).mNumberBuffers } as usize;
    if n == 0 {
        return 0;
    }
    let bufs = unsafe { std::slice::from_raw_parts((*list).mBuffers.as_ptr(), n) };
    let b0 = &bufs[0];
    if b0.mData.is_null() {
        return 0;
    }
    let ch0 = b0.mNumberChannels.max(1) as usize;
    let frames = b0.mDataByteSize as usize / 4 / ch0;
    let s0 = unsafe { std::slice::from_raw_parts(b0.mData as *const f32, frames * ch0) };
    if ch0 >= 2 {
        for f in 0..frames {
            out.push(s0[f * ch0]);
            out.push(s0[f * ch0 + 1]);
        }
    } else {
        let s1 = if n > 1 && !bufs[1].mData.is_null() {
            unsafe { std::slice::from_raw_parts(bufs[1].mData as *const f32, frames) }
        } else {
            s0
        };
        for f in 0..frames {
            out.push(s0[f]);
            out.push(s1[f]);
        }
    }
    frames
}

/// Write interleaved stereo into every output buffer/channel (extra channels get L/R alternately).
unsafe fn write_stereo(list: *mut AudioBufferList, src: &[f32]) {
    let n = unsafe { (*list).mNumberBuffers } as usize;
    let bufs = unsafe { std::slice::from_raw_parts_mut((*list).mBuffers.as_mut_ptr(), n) };
    let mut ch_base = 0usize;
    for b in bufs.iter_mut() {
        if b.mData.is_null() {
            continue;
        }
        let ch = b.mNumberChannels.max(1) as usize;
        let frames = b.mDataByteSize as usize / 4 / ch;
        let d = unsafe { std::slice::from_raw_parts_mut(b.mData as *mut f32, frames * ch) };
        for f in 0..frames {
            for c in 0..ch {
                let lr = (ch_base + c) % 2;
                d[f * ch + c] = src.get(f * 2 + lr).copied().unwrap_or(0.0);
            }
        }
        ch_base += ch;
    }
}

#[cfg(feature = "dev-tools")]
fn rms(x: &[f32]) -> f32 {
    if x.is_empty() {
        return 0.0;
    }
    (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
}

pub struct Session {
    tap: AudioObjectID,
    agg: AudioObjectID,
    proc_id: AudioDeviceIOProcID,
    _block: block2::RcBlock<
        dyn Fn(NonNull<AudioTimeStamp>, NonNull<AudioBufferList>, NonNull<AudioTimeStamp>, NonNull<AudioBufferList>, NonNull<AudioTimeStamp>),
    >,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    #[cfg(feature = "dev-tools")]
    pub meters: Arc<Meters>,
    #[cfg(feature = "dev-tools")]
    pub sample_rate: f64,
    pub output_name: String,
}

impl Session {
    /// Tap `pid`'s audio, run it through `processor`, play it on the default output.
    /// `make` builds the processor on the DSP thread (AI models can't move threads).
    pub fn start(pid: i32, make: Box<dyn FnOnce() -> Result<Box<dyn Processor>> + Send>) -> Result<Self> {
        unsafe { Self::start_inner(pid, make) }
    }

    unsafe fn start_inner(pid: i32, make: Box<dyn FnOnce() -> Result<Box<dyn Processor>> + Send>) -> Result<Self> {
        let sys = kAudioObjectSystemObject as AudioObjectID;
        // 1. The player's Core Audio process object.
        let proc_obj: AudioObjectID = unsafe {
            get_prop(sys, kAudioHardwarePropertyTranslatePIDToProcessObject, kAudioObjectPropertyScopeGlobal, Some(&pid.to_ne_bytes()))
        }?;
        if proc_obj == 0 {
            bail!("the player (pid {pid}) isn't playing any audio yet — press play first");
        }

        // 2. A private, stereo, muted-when-tapped tap on just that process.
        let procs = NSArray::from_retained_slice(&[NSNumber::new_u32(proc_obj)]);
        let desc = unsafe { CATapDescription::initStereoMixdownOfProcesses(CATapDescription::alloc(), &procs) };
        unsafe {
            desc.setName(&NSString::from_str("ClearView"));
            desc.setPrivate(true);
            desc.setMuteBehavior(CATapMuteBehavior::MutedWhenTapped);
        }
        let mut tap: AudioObjectID = 0;
        let st = unsafe { AudioHardwareCreateProcessTap(Some(&desc), &mut tap) };
        if st != 0 || tap == 0 {
            bail!("couldn't create the audio tap (OSStatus {st}). Allow ClearView/Terminal to capture system audio in System Settings → Privacy & Security → Screen & System Audio Recording.");
        }
        let tap_uid = unsafe { desc.UUID().UUIDString() };

        // 3. Default output device (e.g. "Mac mini Speakers").
        let out_dev: AudioObjectID =
            unsafe { get_prop(sys, kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyScopeGlobal, None) }?;
        let out_uid = unsafe { get_string(out_dev, kAudioDevicePropertyDeviceUID) }?;
        let output_name = unsafe { get_string(out_dev, kAudioObjectPropertyName) }.map(|s| s.to_string()).unwrap_or_default();

        // 4. Private aggregate device: speakers (clock master) + the tap.
        let sub = NSMutableDictionary::<NSString, AnyObject>::new();
        sub.insert(&*ns(kAudioSubDeviceUIDKey), any(&out_uid));
        let tapd = NSMutableDictionary::<NSString, AnyObject>::new();
        tapd.insert(&*ns(kAudioSubTapUIDKey), any(&tap_uid));
        tapd.insert(&*ns(kAudioSubTapDriftCompensationKey), any(&NSNumber::new_bool(true)));
        let agg_uid = NSString::from_str(&format!("clearview.agg.{}", std::process::id()));
        let d = NSMutableDictionary::<NSString, AnyObject>::new();
        d.insert(&*ns(kAudioAggregateDeviceNameKey), any(&NSString::from_str("ClearView")));
        d.insert(&*ns(kAudioAggregateDeviceUIDKey), any(&agg_uid));
        d.insert(&*ns(kAudioAggregateDeviceMainSubDeviceKey), any(&out_uid));
        d.insert(&*ns(kAudioAggregateDeviceIsPrivateKey), any(&NSNumber::new_bool(true)));
        d.insert(&*ns(kAudioAggregateDeviceIsStackedKey), any(&NSNumber::new_bool(false)));
        d.insert(&*ns(kAudioAggregateDeviceTapAutoStartKey), any(&NSNumber::new_bool(true)));
        d.insert(&*ns(kAudioAggregateDeviceSubDeviceListKey), any(&NSArray::from_retained_slice(&[sub])));
        d.insert(&*ns(kAudioAggregateDeviceTapListKey), any(&NSArray::from_retained_slice(&[tapd])));
        let dict: &NSDictionary<NSString, AnyObject> = &d;
        let cfdict = unsafe { &*(dict as *const _ as *const objc2_core_foundation::CFDictionary) };
        let mut agg: AudioObjectID = 0;
        let st = unsafe { AudioHardwareCreateAggregateDevice(cfdict, NonNull::from(&mut agg)) };
        if st != 0 || agg == 0 {
            unsafe { AudioHardwareDestroyProcessTap(tap) };
            bail!("couldn't create the aggregate audio device (OSStatus {st})");
        }

        let fmt: AudioStreamBasicDescription =
            unsafe { get_prop(tap, kAudioTapPropertyFormat, kAudioObjectPropertyScopeGlobal, None) }?;
        #[cfg(feature = "dev-tools")]
        let sample_rate = fmt.mSampleRate;
        log::info!(
            "tap format: {} Hz, {} ch, flags {:#x}; output: {output_name}",
            fmt.mSampleRate,
            fmt.mChannelsPerFrame,
            fmt.mFormatFlags
        );

        // 5. Ring buffers + DSP worker. Output ring is pre-filled with 30 ms of silence
        //    so the speakers never starve while the worker processes a block.
        let (in_tx, mut in_rx) = rtrb::RingBuffer::<f32>::new(48_000 * 2);
        let (mut out_tx, out_rx) = rtrb::RingBuffer::<f32>::new(48_000 * 2);
        for _ in 0..(HOP * 3 * 2) {
            let _ = out_tx.push(0.0);
        }
        // Level/underrun meters are only read by the developer `audiotest` command.
        #[cfg(feature = "dev-tools")]
        let meters = Arc::new(Meters::default());
        #[cfg(feature = "dev-tools")]
        let m2 = meters.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
        let worker = std::thread::Builder::new().name("clearview-dsp".into()).spawn(move || {
            let mut processor = match make() {
                Ok(p) => {
                    let _ = ready_tx.send(Ok(()));
                    p
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let mut block = vec![0f32; HOP * 2];
            while !stop2.load(Ordering::Relaxed) {
                if in_rx.slots() < HOP * 2 {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                if let Ok(chunk) = in_rx.read_chunk(HOP * 2) {
                    let (a, b) = chunk.as_slices();
                    block[..a.len()].copy_from_slice(a);
                    block[a.len()..].copy_from_slice(b);
                    chunk.commit_all();
                }
                #[cfg(feature = "dev-tools")]
                m2.in_rms.store(rms(&block).to_bits(), Ordering::Relaxed);
                processor.process(&mut block);
                #[cfg(feature = "dev-tools")]
                m2.out_rms.store(rms(&block).to_bits(), Ordering::Relaxed);
                if out_tx.slots() >= block.len() {
                    for &s in &block {
                        let _ = out_tx.push(s);
                    }
                } else {
                    #[cfg(feature = "dev-tools")]
                    m2.overruns.fetch_add(1, Ordering::Relaxed);
                }
            }
        })?;

        if let Err(e) = ready_rx.recv().unwrap_or_else(|_| Err(anyhow::anyhow!("DSP thread died"))) {
            unsafe {
                AudioHardwareDestroyAggregateDevice(agg);
                AudioHardwareDestroyProcessTap(tap);
            }
            return Err(e);
        }

        // 6. IO callback: tap → ring; ring → speakers. No allocation after warm-up, no locks.
        let state = RefCell::new((Vec::<f32>::with_capacity(8192), Vec::<f32>::with_capacity(8192), out_rx, in_tx));
        #[cfg(feature = "dev-tools")]
        let m3 = meters.clone();
        let block = block2::RcBlock::new(
            move |_now: NonNull<AudioTimeStamp>,
                  input: NonNull<AudioBufferList>,
                  _in_time: NonNull<AudioTimeStamp>,
                  output: NonNull<AudioBufferList>,
                  _out_time: NonNull<AudioTimeStamp>| {
                let mut st = state.borrow_mut();
                let (inbuf, outbuf, out_rx, in_tx) = &mut *st;
                #[cfg(feature = "dev-tools")]
                m3.callbacks.fetch_add(1, Ordering::Relaxed);
                let frames = unsafe { read_stereo(input.as_ptr(), inbuf) };
                for &s in inbuf.iter() {
                    if in_tx.push(s).is_err() {
                        #[cfg(feature = "dev-tools")]
                        m3.overruns.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                }
                outbuf.clear();
                let want = frames * 2;
                if out_rx.slots() >= want {
                    for _ in 0..want {
                        outbuf.push(out_rx.pop().unwrap_or(0.0));
                    }
                } else {
                    #[cfg(feature = "dev-tools")]
                    m3.underruns.fetch_add(1, Ordering::Relaxed);
                    outbuf.resize(want, 0.0);
                }
                unsafe { write_stereo(output.as_ptr(), outbuf) };
            },
        );
        let mut proc_id: AudioDeviceIOProcID = None;
        let st = unsafe {
            AudioDeviceCreateIOProcIDWithBlock(NonNull::from(&mut proc_id), agg, None, block2::RcBlock::as_ptr(&block))
        };
        if st != 0 {
            bail!("couldn't attach to the audio device (OSStatus {st})");
        }
        let st = unsafe { AudioDeviceStart(agg, proc_id) };
        if st != 0 {
            bail!("couldn't start audio (OSStatus {st})");
        }
        Ok(Self { tap, agg, proc_id, _block: block, stop, worker: Some(worker),
            #[cfg(feature = "dev-tools")]
            meters,
            #[cfg(feature = "dev-tools")]
            sample_rate,
            output_name,
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            AudioDeviceStop(self.agg, self.proc_id);
            AudioDeviceDestroyIOProcID(self.agg, self.proc_id);
            AudioHardwareDestroyAggregateDevice(self.agg);
            AudioHardwareDestroyProcessTap(self.tap);
        }
        self.stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}
