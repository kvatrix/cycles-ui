use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
#[derive(Clone, Debug, PartialEq)]
pub struct Order {
    /// The user's own file instead of the voice.
    pub file: String,
    /// Percent.
    pub level: f64,
    /// A sample the user listens to: it stops the one before and is exact.
    pub audition: bool,
}

const RATE: u32 = 48000;
/// One buffer: 10 ms.
const FRAMES: usize = 480;
const BUFFERS: usize = 4;
/// Amplitude of one percent.
const GAIN: f64 = 0.004;
/// The device stays open this many silent buffers.
const IDLE: usize = 500;

struct Playing {
    samples: Arc<Vec<[f32; 2]>>,
    at: f64,
    rate: f64,
    gain: f64,
    audition: bool,
    /// Samples since it was stopped.
    fading: Option<f64>,
}

#[derive(Default)]
struct Queue {
    voices: Vec<Playing>,
    stop: bool,
}

#[derive(Default)]
struct Mixer {
    queue: Mutex<Queue>,
    wake: Condvar,
}

impl Mixer {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, voice: Playing) {
        {
            let mut q = self.lock();
            if voice.audition {
                for v in q
                    .voices
                    .iter_mut()
                    .filter(|v| v.audition && v.fading.is_none())
                {
                    v.fading = Some(0.);
                }
            }
            // A stuck device must not collect sounds.
            if q.voices.len() < 32 {
                q.voices.push(voice);
            }
        }
        self.wake.notify_one();
    }
}

/// Add what sounds now to `out`; false if nothing does.
fn mix(voices: &mut Vec<Playing>, out: &mut [i16]) -> bool {
    let any = !voices.is_empty();
    let mut sum = vec![[0f64; 2]; out.len() / 2];
    for v in voices.iter_mut() {
        for s in &mut sum {
            let i = v.at as usize;
            let Some(a) = v.samples.get(i) else { break };
            let b = v.samples.get(i + 1).unwrap_or(&[0.; 2]);
            let k = v.at.fract();
            let mut gain = v.gain;
            if let Some(since) = &mut v.fading {
                // setTargetAtTime(0, now, .004), stop after 25 ms.
                let t = *since / RATE as f64;
                gain *= if t < 0.025 { (-t / 0.004).exp() } else { 0. };
                *since += 1.;
            }
            for c in 0..2 {
                s[c] += (a[c] as f64 * (1. - k) + b[c] as f64 * k) * gain;
            }
            v.at += v.rate;
        }
    }
    voices.retain(|v| {
        (v.at as usize) < v.samples.len() && v.fading.is_none_or(|s| s < RATE as f64 * 0.025)
    });
    for (o, s) in out.chunks_exact_mut(2).zip(&sum) {
        o[0] = (s[0].clamp(-1., 1.) * 32767.) as i16;
        o[1] = (s[1].clamp(-1., 1.) * 32767.) as i16;
    }
    any
}

/// The user's files by path; None: being read, or it cannot be.
type Files = Arc<Mutex<HashMap<String, Option<Arc<Vec<[f32; 2]>>>>>>;

/// The output: a thread that mixes while something sounds.
pub struct Player {
    mixer: Arc<Mixer>,
    thread: Option<JoinHandle<()>>,

    files: Files,
    /// Files being read: waited for at the end.
    readers: Vec<JoinHandle<()>>,
    random: u32,
}

impl Default for Player {
    fn default() -> Self {
        Player {
            mixer: Arc::default(),
            thread: None,
            files: Arc::default(),
            readers: Vec::new(),
            random: 0x9e37_79b9,
        }
    }
}

impl Player {
    pub fn play(&mut self, order: &Order) {
        if order.level <= 0. {
            return;
        }
        {
            let path = &order.file;
            let known = self
                .files
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(path)
                .cloned();
            match known {
                Some(Some(samples)) => self.start(order, samples),
                Some(None) => {}
                None => self.read(order, path.clone()),
            }
            return;
        }
    }

    /// Read a file away from the menu and play it once it is there.
    fn read(&mut self, order: &Order, path: String) {
        self.output();
        self.files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.clone(), None);
        let (files, mixer) = (self.files.clone(), self.mixer.clone());
        let (gain, audition) = (order.level * GAIN, order.audition);
        let read = move || {
            let Some(samples) = crate::audio::load(&path).map(Arc::new) else {
                return;
            };
            files
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(path, Some(samples.clone()));
            mixer.add(Playing {
                samples,
                at: 0.,
                rate: 1.,
                gain,
                audition,
                fading: None,
            });
        };
        self.readers.retain(|r| !r.is_finished());
        self.readers.extend(
            std::thread::Builder::new()
                .name("cycles-ui-sound".into())
                .spawn(read),
        );
    }

    fn start(&mut self, order: &Order, samples: Arc<Vec<[f32; 2]>>) {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 17;
        self.random ^= self.random << 5;
        let rate = if order.audition {
            1.
        } else {
            0.995 + self.random as f64 / u32::MAX as f64 * 0.01
        };
        self.output();
        self.mixer.add(Playing {
            samples,
            at: 0.,
            rate,
            gain: order.level * GAIN,
            audition: order.audition,
            fading: None,
        });
    }

    fn output(&mut self) {
        if self.thread.is_none() {
            let mixer = self.mixer.clone();
            self.thread = std::thread::Builder::new()
                .name("cycles-ui-sound".into())
                .spawn(move || output(&mixer))
                .ok();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        for r in self.readers.drain(..) {
            let _ = r.join();
        }
        self.mixer.lock().stop = true;
        self.mixer.wake.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[repr(C, packed(1))]
struct WaveFormat {
    tag: u16,
    channels: u16,
    rate: u32,
    bytes: u32,
    align: u16,
    bits: u16,
    extra: u16,
}

#[repr(C)]
struct WaveHeader {
    data: *mut i16,
    length: u32,
    recorded: u32,
    user: usize,
    flags: u32,
    loops: u32,
    next: usize,
    reserved: usize,
}

type Handle = *mut std::ffi::c_void;
const DONE: u32 = 1;

#[link(name = "winmm")]
unsafe extern "system" {
    fn waveOutOpen(
        out: *mut Handle,
        device: u32,
        format: *const WaveFormat,
        callback: usize,
        instance: usize,
        flags: u32,
    ) -> u32;
    fn waveOutPrepareHeader(device: Handle, header: *mut WaveHeader, size: u32) -> u32;
    fn waveOutUnprepareHeader(device: Handle, header: *mut WaveHeader, size: u32) -> u32;
    fn waveOutWrite(device: Handle, header: *mut WaveHeader, size: u32) -> u32;
    fn waveOutReset(device: Handle) -> u32;
    fn waveOutClose(device: Handle) -> u32;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(security: usize, manual: i32, initial: i32, name: usize) -> Handle;
    fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
}

fn output(mixer: &Mixer) {
    loop {
        {
            let mut q = mixer.lock();
            while q.voices.is_empty() && !q.stop {
                q = mixer.wake.wait(q).unwrap_or_else(PoisonError::into_inner);
            }
            if q.stop {
                return;
            }
        }
        if !stream(mixer) {
            // No device: what was asked for is over by now.
            mixer.lock().voices.clear();
        }
    }
}

/// Play until it is silent for a while. False: the device does not work.
fn stream(mixer: &Mixer) -> bool {
    const SIZE: u32 = size_of::<WaveHeader>() as u32;
    const EVENT: u32 = 0x50000;
    let format = WaveFormat {
        tag: 1,
        channels: 2,
        rate: RATE,
        bytes: RATE * 4,
        align: 4,
        bits: 16,
        extra: 0,
    };
    // Neither is touched by Rust while the device reads it.
    let mut data = vec![[0i16; FRAMES * 2]; BUFFERS];
    let mut headers: Vec<WaveHeader> = data
        .iter_mut()
        .map(|d| WaveHeader {
            data: d.as_mut_ptr(),
            length: (FRAMES * 4) as u32,
            recorded: 0,
            user: 0,
            flags: 0,
            loops: 0,
            next: 0,
            reserved: 0,
        })
        .collect();
    let mut ok = true;
    unsafe {
        let wake = CreateEventW(0, 0, 0, 0);
        if wake.is_null() {
            return false;
        }
        let mut device: Handle = std::ptr::null_mut();
        if waveOutOpen(&mut device, u32::MAX, &format, wake as usize, 0, EVENT) != 0 {
            CloseHandle(wake);
            return false;
        }
        let mut prepared = 0;
        for h in &mut headers {
            if waveOutPrepareHeader(device, h, SIZE) != 0 {
                ok = false;
                break;
            }
            (*h).flags |= DONE;
            prepared += 1;
        }
        let (mut next, mut silent) = (0, 0);
        while ok && silent < IDLE {
            let header = headers.as_mut_ptr().add(next);
            if std::ptr::read_volatile(&raw const (*header).flags) & DONE == 0 {
                // A device that takes nothing for a second is gone.
                if WaitForSingleObject(wake, 1000) != 0 {
                    ok = false;
                }
                continue;
            }
            let sounds = {
                let mut q = mixer.lock();
                if q.stop {
                    break;
                }
                mix(
                    &mut q.voices,
                    std::slice::from_raw_parts_mut((*header).data, FRAMES * 2),
                )
            };
            silent = if sounds { 0 } else { silent + 1 };
            (*header).flags &= !DONE;
            ok = waveOutWrite(device, header, SIZE) == 0;
            next = (next + 1) % BUFFERS;
        }
        waveOutReset(device);
        for h in headers.iter_mut().take(prepared) {
            waveOutUnprepareHeader(device, h, SIZE);
        }
        waveOutClose(device);
        CloseHandle(wake);
    }
    ok
}
