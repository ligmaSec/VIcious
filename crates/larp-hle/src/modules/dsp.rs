//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Commands complete when submitted here.
//!
//! Mono convolutions of 1024-frame blocks with an impulse response are
//! computed on the CPU ([`conv`]): the title's reverb submixes and phone
//! speaker convolutions use the console's own partitioned frequency-domain
//! IR assets (2048-float partitions of interleaved complex bins; a trailing
//! partition starting with `0xFFFFACE1` is a marker, not response).
//!
//! If a short-IR convolution stream cannot use [`conv`] (e.g. a 512-frame
//! block or missing IR), or when `LARP_DSP_PASS` is explicitly set to a
//! legacy mode (`0..=4`), the fallback passes short-IR streams through a
//! 4th-order Butterworth band-pass (`LARP_DSP_PHONE`, default `300,3400` Hz
//! at 48 kHz) scaled by `LARP_DSP_PASS_GAIN` (default `5.0`) and clamped to
//! `[-1, 1]`.
//!
//! Environment switches (`LARP_*`, falling back to `VICTORY_*`):
//! - `LARP_DSP_PASS`: unset (default, real CPU convolution via [`conv`] with
//!   short-IR phone fallback), `0` (off / all silence), `1` (all streams
//!   pass-through), `2` (non-convolutions), `3` (all convolutions
//!   pass-through), `4` (legacy short-IR phone band-pass only, dry reverb).
//! - `LARP_DSP_PASS_GAIN`: fallback pass-through multiplier (default `5.0`).
//! - `LARP_DSP_PASS_MAX_IR`: max IR length in floats for mode `4` (default `65536`).
//! - `LARP_DSP_PHONE`: `<low>,<high>` Hz band-pass (default `300,3400`), or `0`
//!   for unfiltered dry voice in fallback mode.
//! - `LARP_DSP_LOG`: `1` logs stream activation/deactivation and per-second levels.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

/// Sample rate the telephone band-pass is designed for.
const PHONE_RATE: f32 = 48_000.0;
const DEFAULT_PASS_MODE: u8 = 4;
const DEFAULT_PASS_GAIN: f32 = 5.0;
const DEFAULT_PASS_MAX_IR: u32 = 0x1_0000;
const DEFAULT_PHONE_BAND: (f32, f32) = (300.0, 3400.0);

pub struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    status: Box<Status>,
    /// A mono convolution of 1024-frame blocks, computed on the CPU ([`conv`]);
    /// `None` when disabled by `LARP_DSP_PASS` or for unsupported stream shapes.
    conv: Option<conv::Convolver>,
    id: u32,
    kind: u32,
    ir_floats: u32,
    level: Level,
    /// Per-channel telephone band-pass state for fallback mode, carried across blocks.
    phone: Option<[Phone; 2]>,
}

/// CPU convolution of mono 1024-frame blocks with a partitioned
/// frequency-domain impulse response.
pub mod conv {
    use std::sync::OnceLock;

    /// Frames in one block.
    pub const BLOCK: usize = 1024;
    /// The transform's size, and the floats in one impulse response
    /// partition (bins 0..1024, interleaved re/im).
    const N: usize = 2 * BLOCK;
    /// The first word of a trailing partition that is not response.
    const MARKER: u32 = 0xFFFF_ACE1;

    type C = (f32, f32);

    struct Fft {
        /// `(cos, sin)` of 2πk/N for k in 0..N/2.
        twiddles: Vec<C>,
        reversed: Vec<u32>,
    }

    fn fft() -> &'static Fft {
        static FFT: OnceLock<Fft> = OnceLock::new();
        FFT.get_or_init(|| {
            let bits = N.trailing_zeros();
            Fft {
                twiddles: (0..N / 2)
                    .map(|k| {
                        let a = 2.0 * std::f64::consts::PI * k as f64 / N as f64;
                        (a.cos() as f32, a.sin() as f32)
                    })
                    .collect(),
                reversed: (0..N as u32).map(|i| i.reverse_bits() >> (32 - bits)).collect(),
            }
        })
    }

    impl Fft {
        /// In place, unnormalized: forward with e^(-2πi kn/N), inverse
        /// with e^(+2πi kn/N).
        fn run(&self, buf: &mut [C], inverse: bool) {
            for i in 0..N {
                let j = self.reversed[i] as usize;
                if i < j {
                    buf.swap(i, j);
                }
            }
            let mut len = 2;
            while len <= N {
                let half = len / 2;
                let step = N / len;
                for start in (0..N).step_by(len) {
                    for j in 0..half {
                        let (c, s) = self.twiddles[j * step];
                        let (wr, wi) = if inverse { (c, s) } else { (c, -s) };
                        let (br, bi) = buf[start + j + half];
                        let t = (br * wr - bi * wi, br * wi + bi * wr);
                        let a = buf[start + j];
                        buf[start + j] = (a.0 + t.0, a.1 + t.1);
                        buf[start + j + half] = (a.0 - t.0, a.1 - t.1);
                    }
                }
                len *= 2;
            }
        }
    }

    /// Summary of the retained impulse-response partitions after stripping any
    /// trailing `0xFFFFACE1` marker partition.
    #[derive(Clone, Copy, Debug)]
    pub struct IrSummary {
        pub partitions: usize,
        pub nonfinite: usize,
        pub rms: f32,
        pub fingerprint: u64,
    }

    /// Strips a trailing `0xFFFFACE1` marker partition, returning the retained
    /// partition slice and partition count.
    pub fn retained_partitions(ir: &[f32]) -> (&[f32], usize) {
        let mut partitions = ir.len() / N;
        if partitions > 0 && ir[(partitions - 1) * N].to_bits() == MARKER {
            partitions -= 1;
        }
        (&ir[..partitions * N], partitions)
    }

    /// Computes post-marker diagnostics for an impulse response.
    pub fn summarize_ir(ir: &[f32]) -> IrSummary {
        let (retained, partitions) = retained_partitions(ir);
        let mut nonfinite = 0usize;
        let mut sum = 0.0f64;
        let mut finite = 0usize;
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for &x in retained {
            for b in x.to_bits().to_le_bytes() {
                hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            }
            if x.is_finite() {
                sum += f64::from(x) * f64::from(x);
                finite += 1;
            } else {
                nonfinite += 1;
            }
        }
        let rms = if finite > 0 {
            (sum / finite as f64).sqrt() as f32
        } else {
            0.0
        };
        IrSummary {
            partitions,
            nonfinite,
            rms,
            fingerprint: hash,
        }
    }

    pub struct Convolver {
        /// The response's partitions, `N` floats each.
        ir: Vec<f32>,
        /// The last `partitions` input spectra (bins 0..1024, interleaved),
        /// the newest at `pos`.
        ring: Vec<f32>,
        pos: usize,
        partitions: usize,
        work: Vec<C>,
        acc: Vec<C>,
    }

    impl Convolver {
        /// From the title's impulse response; `None` if it holds no whole
        /// partition of response or contains any non-finite retained coefficient.
        pub fn new(ir: &[f32]) -> Option<Self> {
            let (retained, partitions) = retained_partitions(ir);
            if partitions == 0 || retained.iter().any(|x| !x.is_finite()) {
                return None;
            }
            Some(Self {
                ir: retained.to_vec(),
                ring: vec![0.0; partitions * N],
                pos: 0,
                partitions,
                work: vec![(0.0, 0.0); N],
                acc: vec![(0.0, 0.0); BLOCK],
            })
        }

        /// One block: `output` is the convolution's newest 1024 samples,
        /// scaled by the gain ramping from `gains[0]` to `gains[1]`.
        /// Non-finite input samples and gains are sanitized to `0.0` so one
        /// bad block cannot poison the ring buffer indefinitely.
        pub fn process(&mut self, input: &[f32; BLOCK], gains: [f32; 2], output: &mut [f32]) {
            self.push_input(input);
            self.convolve_into(gains, output);
            self.pos = (self.pos + 1) % self.partitions;
        }

        /// Advances the history ring with a zero input block and writes the
        /// decaying convolution tail into `output` (if provided).
        pub fn process_silence(&mut self, gains: [f32; 2], output: Option<&mut [f32]>) {
            self.ring[self.pos * N..][..N].fill(0.0);
            if let Some(output) = output {
                self.convolve_into(gains, output);
            }
            self.pos = (self.pos + 1) % self.partitions;
        }

        /// Advances the history ring with a real input block when no output
        /// buffer was supplied.
        pub fn advance_input(&mut self, input: &[f32; BLOCK]) {
            self.push_input(input);
            self.pos = (self.pos + 1) % self.partitions;
        }

        fn push_input(&mut self, input: &[f32; BLOCK]) {
            let fft = fft();
            let work = &mut self.work;
            for (w, &x) in work[..BLOCK].iter_mut().zip(input) {
                *w = (if x.is_finite() { x } else { 0.0 }, 0.0);
            }
            work[BLOCK..].fill((0.0, 0.0));
            fft.run(work, false);
            let slot = &mut self.ring[self.pos * N..][..N];
            for (b, &(re, im)) in work[..BLOCK].iter().enumerate() {
                slot[2 * b] = if re.is_finite() { re } else { 0.0 };
                slot[2 * b + 1] = if im.is_finite() { im } else { 0.0 };
            }
        }

        fn convolve_into(&mut self, gains: [f32; 2], output: &mut [f32]) {
            let fft = fft();
            self.acc.fill((0.0, 0.0));
            for k in 0..self.partitions {
                let t = (self.pos + self.partitions - k) % self.partitions;
                let x = &self.ring[t * N..][..N];
                let h = &self.ir[k * N..][..N];
                for (b, acc) in self.acc.iter_mut().enumerate() {
                    let (xr, xi) = (x[2 * b], x[2 * b + 1]);
                    let (hr, hi) = (h[2 * b], h[2 * b + 1]);
                    acc.0 += xr * hr - xi * hi;
                    acc.1 += xr * hi + xi * hr;
                }
            }

            let work = &mut self.work;
            work[..BLOCK].copy_from_slice(&self.acc);
            work[BLOCK] = (0.0, 0.0);
            for b in 1..BLOCK {
                let (re, im) = self.acc[b];
                work[N - b] = (re, -im);
            }
            fft.run(work, true);

            let scale = 2.0 / N as f32;
            let g0 = if gains[0].is_finite() { gains[0] } else { 0.0 };
            let g1 = if gains[1].is_finite() { gains[1] } else { 0.0 };
            for (i, out) in output[..BLOCK].iter_mut().enumerate() {
                let g = g0 + (g1 - g0) * i as f32 / BLOCK as f32;
                let y = work[BLOCK + i].0 * scale * g;
                *out = if y.is_finite() { y } else { 0.0 };
            }
        }
    }
}

/// What `LARP_DSP_LOG` reports of a stream's input and output, per second.
struct Level {
    since: Instant,
    commands: u32,
    null_inputs: u32,
    total: u64,
    gains: [f32; 2],
    peak: [f32; 2],
    squares: f64,
    samples: u64,
    in_nonfinite: u64,
    out_peak: [f32; 2],
    out_squares: f64,
    out_samples: u64,
}

impl Level {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            commands: 0,
            null_inputs: 0,
            total: 0,
            gains: [0.0; 2],
            peak: [0.0; 2],
            squares: 0.0,
            samples: 0,
            in_nonfinite: 0,
            out_peak: [0.0; 2],
            out_squares: 0.0,
            out_samples: 0,
        }
    }
}

static STREAMS: AtomicU32 = AtomicU32::new(0);

fn env_var(suffix: &str) -> Option<String> {
    std::env::var(format!("LARP_{suffix}"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var(format!("VICTORY_{suffix}"))
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
}

fn log_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_var("DSP_LOG").is_some_and(|v| v.trim() != "0"))
}

fn pass_gain() -> f32 {
    static GAIN: OnceLock<f32> = OnceLock::new();
    *GAIN.get_or_init(|| {
        env_var("DSP_PASS_GAIN")
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|g| g.is_finite() && *g >= 0.0)
            .unwrap_or(DEFAULT_PASS_GAIN)
    })
}

fn pass_max_ir() -> u32 {
    static MAX: OnceLock<u32> = OnceLock::new();
    *MAX.get_or_init(|| {
        env_var("DSP_PASS_MAX_IR")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(DEFAULT_PASS_MAX_IR)
    })
}

/// Explicit `LARP_DSP_PASS` override: `None` by default (use real CPU
/// convolution via [`conv`] with short-IR phone fallback); `Some(0..=4)`
/// disables [`conv`] and uses the legacy pass-through mode instead.
fn pass_mode_override() -> Option<u8> {
    static MODE: OnceLock<Option<u8>> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = env_var("DSP_PASS")
            .and_then(|v| v.trim().parse::<u8>().ok())
            .filter(|&m| m <= 4);
        if let Some(mode) = mode {
            tracing::info!(
                mode,
                gain = pass_gain(),
                max_ir = pass_max_ir(),
                phone = ?phone_band(),
                "audio DSP: legacy pass-through override active (LARP_DSP_PASS)"
            );
        }
        mode
    })
}

fn pass_mode() -> u8 {
    pass_mode_override().unwrap_or(DEFAULT_PASS_MODE)
}

/// `LARP_DSP_PHONE`: the band-pass edges in Hz, or `None` (`0`).
fn phone_band() -> Option<(f32, f32)> {
    static BAND: OnceLock<Option<(f32, f32)>> = OnceLock::new();
    *BAND.get_or_init(|| parse_band(env_var("DSP_PHONE").as_deref()))
}

fn parse_band(value: Option<&str>) -> Option<(f32, f32)> {
    let Some(value) = value.map(str::trim) else {
        return Some(DEFAULT_PHONE_BAND);
    };
    if value == "0" {
        return None;
    }
    let band = value
        .split_once(',')
        .and_then(|(low, high)| Some((low.trim().parse().ok()?, high.trim().parse().ok()?)))
        .filter(|&(low, high): &(f32, f32)| {
            low.is_finite() && high.is_finite() && 0.0 < low && low < high && high < PHONE_RATE / 2.0
        });
    if band.is_none() {
        tracing::warn!(
            value,
            "LARP_DSP_PHONE is not <low>,<high> in Hz: using default 300,3400"
        );
    }
    Some(band.unwrap_or(DEFAULT_PHONE_BAND))
}

/// One second-order section (RBJ cookbook), direct form I.
#[derive(Clone, Copy, Default)]
struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
    x: [f32; 2],
    y: [f32; 2],
}

impl Biquad {
    fn new(high: bool, hz: f32, q: f32) -> Self {
        let w = std::f32::consts::TAU * hz / PHONE_RATE;
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        let (b0, b1) = if high {
            ((1.0 + cos) / 2.0, -(1.0 + cos))
        } else {
            ((1.0 - cos) / 2.0, 1.0 - cos)
        };
        Self {
            b: [b0 / a0, b1 / a0, b0 / a0],
            a: [-2.0 * cos / a0, (1.0 - alpha) / a0],
            ..Self::default()
        }
    }

    fn run(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() { x } else { 0.0 };
        let mut y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
            - self.a[0] * self.y[0]
            - self.a[1] * self.y[1];
        if !y.is_finite() || y.abs() < 1e-20 {
            y = 0.0;
        }
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

/// A phone speaker's band: 4th-order Butterworth high-pass cascaded with
/// 4th-order Butterworth low-pass.
#[derive(Clone, Copy)]
struct Phone([Biquad; 4]);

impl Phone {
    fn new((low, high): (f32, f32)) -> Self {
        const Q: [f32; 2] = [0.541_196_1, 1.306_563];
        Self([
            Biquad::new(true, low, Q[0]),
            Biquad::new(true, low, Q[1]),
            Biquad::new(false, high, Q[0]),
            Biquad::new(false, high, Q[1]),
        ])
    }

    fn run(&mut self, block: &mut [f32]) {
        for x in block {
            *x = self.0.iter_mut().fold(*x, |x, section| section.run(x));
        }
    }
}

fn short_convolution(kind: u32, ir_floats: u32) -> bool {
    kind == CONVOLUTION && ir_floats <= pass_max_ir()
}

fn passes(kind: u32, ir_floats: u32) -> bool {
    passes_in(pass_mode(), kind, ir_floats)
}

fn passes_in(mode: u8, kind: u32, ir_floats: u32) -> bool {
    match mode {
        1 => true,
        2 => kind != CONVOLUTION,
        3 => kind == CONVOLUTION,
        4 => short_convolution(kind, ir_floats),
        _ => false,
    }
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::debug!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP: connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels, ir_floats) =
        (desc.kind, desc.options, desc.frames, desc.channels, desc.ir_floats);
    let id = STREAMS.fetch_add(1, Relaxed);
    let ir_slice = (kind == CONVOLUTION && !desc.ir.is_null() && ir_floats != 0).then(|| {
        // SAFETY: the title's impulse response, `ir_floats` floats, read
        // (copied) here at activation as the hardware takes it.
        unsafe { std::slice::from_raw_parts(desc.ir, ir_floats as usize) }
    });
    let conv_eligible = pass_mode_override().is_none()
        && kind == CONVOLUTION
        && channels == 1
        && frames == conv::BLOCK as u32;
    let conv = if conv_eligible {
        ir_slice.and_then(conv::Convolver::new)
    } else {
        None
    };
    // Compute post-marker IR diagnostics lazily: only when `LARP_DSP_LOG` is
    // enabled or when an eligible convolution rejected a non-empty IR.
    let ir_summary = if log_on() || (conv_eligible && conv.is_none()) {
        ir_slice.map(conv::summarize_ir)
    } else {
        None
    };
    if let Some(summary) = ir_summary
        && summary.nonfinite > 0
    {
        tracing::warn!(
            id,
            ir_floats,
            ir_partitions = summary.partitions,
            ir_nonfinite = summary.nonfinite,
            ir_fingerprint = format_args!("{:#018x}", summary.fingerprint),
            "audio DSP stream: rejected convolution IR with non-finite coefficients"
        );
    }
    let will_pass = conv.is_none() && passes(kind, ir_floats);
    if log_on() {
        let (ir_partitions, ir_nonfinite, ir_rms, ir_fingerprint) = ir_summary
            .map_or((0, 0, 0.0, 0), |s| (s.partitions, s.nonfinite, s.rms, s.fingerprint));
        tracing::info!(
            id,
            kind,
            options,
            frames,
            channels,
            ir_floats,
            ir_partitions,
            ir_nonfinite,
            ir_rms,
            ir_fingerprint = format_args!("{ir_fingerprint:#018x}"),
            conv = conv.is_some(),
            pass = will_pass,
            "audio DSP stream: activated"
        );
    } else {
        tracing::trace!(
            kind,
            options,
            frames,
            channels,
            ir_floats,
            conv = conv.is_some(),
            pass = will_pass,
            "audio DSP stream: activated"
        );
    }
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let phone = if conv.is_none() {
        phone_band()
            .filter(|_| short_convolution(kind, ir_floats))
            .map(|band| [Phone::new(band); 2])
    } else {
        None
    };
    let new = Box::new(Stream {
        dsp,
        frames,
        channels,
        status: Box::new(Status {
            submitted: 0,
            completed: 0,
            reserved: 0,
            result: S_OK,
        }),
        conv,
        id,
        kind,
        ir_floats,
        level: Level::new(),
        phone,
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(&*new.status);
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    if log_on() {
        tracing::info!(
            id = stream.id,
            commands = stream.level.total,
            "audio DSP stream: deactivated"
        );
    }
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

fn measure_input(stream: &mut Stream, command: &Command) {
    let frames = stream.frames as usize;
    let level = &mut stream.level;
    level.commands += 1;
    level.total += 1;
    level.gains = command.gains;
    if command.input.is_null() {
        level.null_inputs += 1;
        return;
    }
    // SAFETY: the input holds at least one channel's block.
    let first = unsafe { std::slice::from_raw_parts(command.input, frames) };
    for &x in first {
        if x.is_finite() {
            level.peak[0] = level.peak[0].max(x.abs());
            level.squares += f64::from(x) * f64::from(x);
            level.samples += 1;
        } else {
            level.in_nonfinite += 1;
        }
    }
    if stream.channels == 2 {
        // SAFETY: a stereo stream's block, as the output is.
        let second = unsafe { std::slice::from_raw_parts(command.input.add(frames), frames) };
        for &x in second {
            if x.is_finite() {
                level.peak[1] = level.peak[1].max(x.abs());
                level.squares += f64::from(x) * f64::from(x);
                level.samples += 1;
            } else {
                level.in_nonfinite += 1;
            }
        }
    }
}

fn measure_output_and_log(stream: &mut Stream, command: &Command) {
    let frames = stream.frames as usize;
    let level = &mut stream.level;
    if !command.output.is_null() {
        // SAFETY: the output holds at least one channel's block.
        let first = unsafe { std::slice::from_raw_parts(command.output, frames) };
        for &x in first {
            if x.is_finite() {
                level.out_peak[0] = level.out_peak[0].max(x.abs());
                level.out_squares += f64::from(x) * f64::from(x);
                level.out_samples += 1;
            }
        }
        if stream.channels == 2 {
            // SAFETY: a stereo stream's block.
            let second = unsafe { std::slice::from_raw_parts(command.output.add(frames), frames) };
            for &x in second {
                if x.is_finite() {
                    level.out_peak[1] = level.out_peak[1].max(x.abs());
                    level.out_squares += f64::from(x) * f64::from(x);
                    level.out_samples += 1;
                }
            }
        }
    }
    if level.since.elapsed().as_secs() >= 1 {
        let rms = (level.squares / level.samples.max(1) as f64).sqrt() as f32;
        let out_rms = (level.out_squares / level.out_samples.max(1) as f64).sqrt() as f32;
        tracing::info!(
            id = stream.id,
            kind = stream.kind,
            commands = level.commands,
            null_inputs = level.null_inputs,
            gains = ?level.gains,
            peak = level.peak[0],
            peak_second_half = level.peak[1],
            rms,
            in_nonfinite = level.in_nonfinite,
            out_peak = level.out_peak[0],
            out_peak_second_half = level.out_peak[1],
            out_rms,
            "audio DSP stream: fed"
        );
        let total = level.total;
        *level = Level::new();
        level.total = total;
    }
}

/// Completes the command at once: a mono 1024-frame convolution's output is
/// computed ([`conv`]); otherwise falls back to short-IR phone band-pass or
/// silence.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command.
    let (stream, command) = unsafe { (&mut *stream, &*command) };
    if log_on() {
        measure_input(stream, command);
    }
    if let Some(c) = stream.conv.as_mut() {
        match (command.input.is_null(), command.output.is_null()) {
            (false, false) => {
                // SAFETY: input and output each hold one mono 1024-frame block;
                // copy to a stack buffer if the title submits in-place.
                if std::ptr::eq(command.input, command.output) {
                    let mut input = [0.0f32; conv::BLOCK];
                    unsafe {
                        std::ptr::copy_nonoverlapping(command.input, input.as_mut_ptr(), conv::BLOCK);
                        let output = std::slice::from_raw_parts_mut(command.output, conv::BLOCK);
                        c.process(&input, command.gains, output);
                    }
                } else {
                    let (input, output) = unsafe {
                        (
                            &*command.input.cast::<[f32; conv::BLOCK]>(),
                            std::slice::from_raw_parts_mut(command.output, conv::BLOCK),
                        )
                    };
                    c.process(input, command.gains, output);
                }
            }
            (true, false) => {
                // Advance convolution history with zero input so null-input
                // submissions decay cleanly instead of freezing stale energy.
                // SAFETY: output holds one mono 1024-frame block.
                let output = unsafe { std::slice::from_raw_parts_mut(command.output, conv::BLOCK) };
                c.process_silence(command.gains, Some(output));
            }
            (true, true) => {
                c.process_silence(command.gains, None);
            }
            (false, true) => {
                // SAFETY: input holds one mono 1024-frame block.
                let input = unsafe { &*command.input.cast::<[f32; conv::BLOCK]>() };
                c.advance_input(input);
            }
        }
    } else if !command.output.is_null() {
        let samples = (stream.frames * stream.channels) as usize;
        if !command.input.is_null() && passes(stream.kind, stream.ir_floats) {
            // SAFETY: input and output each hold one block of the stream;
            // `copy` allows them to be the same buffer.
            unsafe { std::ptr::copy(command.input, command.output, samples) };
            // SAFETY: the output block just written.
            let out = unsafe { std::slice::from_raw_parts_mut(command.output, samples) };
            shape(stream.phone.as_mut(), stream.frames as usize, out);
        } else {
            // SAFETY: the title's output buffer holds one block of the stream.
            unsafe { std::ptr::write_bytes(command.output, 0, samples) };
        }
    }
    if log_on() {
        measure_output_and_log(stream, command);
    }
    // The output is written before the status says the command completed.
    std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
    let status = &mut *stream.status;
    let next = status.submitted.wrapping_add(1);
    // SAFETY: the status block is read by title code on other threads.
    unsafe {
        std::ptr::write_volatile(&mut status.submitted, next);
        std::ptr::write_volatile(&mut status.result, S_OK);
        std::ptr::write_volatile(&mut status.completed, next);
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

/// A passed block: its telephone band-pass, if any, then the gain, clamped to `±1`.
fn shape(phone: Option<&mut [Phone; 2]>, frames: usize, out: &mut [f32]) {
    let gain = pass_gain();
    if let Some(phone) = phone {
        for (filter, channel) in phone.iter_mut().zip(out.chunks_mut(frames)) {
            filter.run(channel);
        }
    }
    for x in out {
        let v = *x * gain;
        *x = if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure_tone(hz: f32) -> f32 {
        let mut phone = Phone::new((300.0, 3400.0));
        let mut buf: Vec<f32> = (0..8192)
            .map(|i| (std::f32::consts::TAU * hz * i as f32 / PHONE_RATE).sin())
            .collect();
        phone.run(&mut buf);
        buf[4096..].iter().fold(0.0_f32, |m, &x| m.max(x.abs()))
    }

    #[test]
    fn phone_bandpass_response() {
        assert!(measure_tone(50.0) < 0.01);
        let mid = measure_tone(1000.0);
        assert!(mid > 0.98 && mid < 1.02, "1 kHz gain: {mid}");
        assert!(measure_tone(10_000.0) < 0.02);
    }

    #[test]
    fn phone_state_carries_across_blocks() {
        let input: Vec<f32> = (0..2048)
            .map(|i| ((i * 37 % 101) as f32 / 50.0) - 1.0)
            .collect();
        let mut whole = input.clone();
        Phone::new((300.0, 3400.0)).run(&mut whole);
        let mut parts = input;
        let mut phone = Phone::new((300.0, 3400.0));
        for block in parts.chunks_mut(512) {
            phone.run(block);
        }
        assert_eq!(whole, parts);
    }

    #[test]
    fn short_ir_passes_and_long_reverb_silences() {
        assert!(passes_in(4, CONVOLUTION, 40_960));
        assert!(!passes_in(4, CONVOLUTION, 135_168));
        assert!(!passes_in(0, CONVOLUTION, 40_960));
    }

    #[test]
    fn pass_modes_pick_streams() {
        assert!(!passes_in(0, CONVOLUTION, 40_960));
        assert!(passes_in(1, CONVOLUTION, 40_960));
        assert!(passes_in(1, CONVOLUTION, 135_168));
        assert!(passes_in(1, 0, 0));
        assert!(!passes_in(2, CONVOLUTION, 135_168));
        assert!(passes_in(2, 0, 0));
        assert!(passes_in(3, CONVOLUTION, 40_960));
        assert!(passes_in(3, CONVOLUTION, 135_168));
        assert!(!passes_in(3, 0, 0));
        assert!(passes_in(4, CONVOLUTION, 40_960));
        assert!(!passes_in(4, CONVOLUTION, 135_168));
        assert!(!passes_in(4, 0, 0));
    }

    #[test]
    fn convolution_stream_as_the_title_drives_it() {
        let mut scratch = vec![0u8; 0x1_0000];
        let mut dsp: *mut Dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                scratch.as_mut_ptr().cast(),
                scratch.len() as u32,
                8,
                8,
                2,
                &mut dsp,
            ),
            S_OK
        );
        assert!(!dsp.is_null());

        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: 0x200,
            channels: 1,
            ir: std::ptr::null(),
            ir_floats: 40_960,
        };
        let mut status: *const Status = std::ptr::null();
        let mut stream: *mut Stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        assert!(!status.is_null());
        assert!(!stream.is_null());

        // Feed a 1 kHz tone through the short-IR convolution stream.
        let input: Vec<f32> = (0..0x200)
            .map(|i| 0.1 * (std::f32::consts::TAU * 1000.0 * i as f32 / PHONE_RATE).sin())
            .collect();
        let mut output = vec![0.0f32; 0x200];
        let cmd = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0u32;
        assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
        assert_eq!(ticket, 1);
        // SAFETY: status lives until XDspDeactivate.
        let st = unsafe { &*status };
        assert_eq!(st.submitted, 1);
        assert_eq!(st.completed, 1);
        assert_eq!(st.result, S_OK);
        let peak = output.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(peak > 0.2 && peak <= 1.0, "expected audible band-passed signal, got peak {peak}");

        // Also verify a long-IR reverb stream stays silent under default mode 4.
        let long_desc = StreamDesc {
            ir_floats: 135_168,
            ..desc
        };
        let mut long_status: *const Status = std::ptr::null();
        let mut long_stream: *mut Stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &long_desc, &mut long_status, &mut long_stream), S_OK);
        output.fill(1.0);
        let cmd_long = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        assert_eq!(XDspSubmitCommand(long_stream, &cmd_long, std::ptr::null_mut()), S_OK);
        assert!(output.iter().all(|&x| x == 0.0));

        assert_eq!(XDspDeactivate(long_stream), S_OK);
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn parse_band_variants() {
        assert_eq!(parse_band(None), Some(DEFAULT_PHONE_BAND));
        assert_eq!(parse_band(Some("0")), None);
        assert_eq!(parse_band(Some("400, 3000")), Some((400.0, 3000.0)));
        assert_eq!(parse_band(Some("bad")), Some(DEFAULT_PHONE_BAND));
    }

    #[test]
    fn convolver_strips_marker_and_convolves_1024_block() {
        // A single-partition impulse at sample 1024 (one-block shift in overlap-save
        // output slot `work[BLOCK + i]`) has H[k] = e^(-i*pi*k) = (-1)^k for bins 0..1024.
        let mut ir = vec![0.0f32; 4 * conv::BLOCK];
        for b in 0..conv::BLOCK {
            ir[2 * b] = if b % 2 == 0 { 1.0 } else { -1.0 };
            ir[2 * b + 1] = 0.0;
        }
        // Trailing marker partition should be stripped rather than convolved.
        ir[2 * conv::BLOCK] = f32::from_bits(0xFFFF_ACE1);

        let mut c = conv::Convolver::new(&ir).expect("valid IR");
        let mut input = [0.0f32; conv::BLOCK];
        for (i, x) in input.iter_mut().enumerate() {
            *x = (i as f32 * 0.01).sin();
        }
        let mut out = [0.0f32; conv::BLOCK];
        c.process(&input, [1.0, 1.0], &mut out);
        // Bin 0 (DC) gets scaled by 2/N while non-DC bins are doubled by Hermitian symmetry;
        // verify finite non-zero output matching the expected gain-ramped convolution.
        let mut out_half = [0.0f32; conv::BLOCK];
        let mut c2 = conv::Convolver::new(&ir).expect("valid IR");
        c2.process(&input, [0.5, 0.5], &mut out_half);
        for (a, b) in out.iter().zip(&out_half) {
            assert!(a.is_finite());
            assert!((a * 0.5 - b).abs() < 1e-5, "gain scaling mismatch: {a} vs {b}");
        }
        let peak = out.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(peak > 0.5, "expected strong convolution output, got peak {peak}");

        // Marker-only IR yields None.
        let mut marker_only = vec![0.0f32; 2 * conv::BLOCK];
        marker_only[0] = f32::from_bits(0xFFFF_ACE1);
        assert!(conv::Convolver::new(&marker_only).is_none());
    }

    fn shift_partition(scale: f32) -> Vec<f32> {
        let mut p = vec![0.0f32; 2 * conv::BLOCK];
        for b in 0..conv::BLOCK {
            p[2 * b] = if b % 2 == 0 { scale } else { -scale };
            p[2 * b + 1] = 0.0;
        }
        p
    }

    #[test]
    fn convolver_absolute_gain_ring_wrap_and_silence_after_p_blocks() {
        // 3-partition IR: partition 0 has gain 1.0, partition 1 has 0.0, partition 2 has 0.5,
        // followed by a trailing 0xFFFFACE1 marker partition.
        let mut ir = Vec::with_capacity(4 * 2 * conv::BLOCK);
        ir.extend_from_slice(&shift_partition(1.0));
        ir.extend_from_slice(&vec![0.0f32; 2 * conv::BLOCK]);
        ir.extend_from_slice(&shift_partition(0.5));
        let mut marker = vec![0.0f32; 2 * conv::BLOCK];
        marker[0] = f32::from_bits(0xFFFF_ACE1);
        ir.extend_from_slice(&marker);

        let summary = conv::summarize_ir(&ir);
        assert_eq!(summary.partitions, 3);
        assert_eq!(summary.nonfinite, 0);
        assert!(summary.rms.is_finite() && summary.rms > 0.0);

        let mut c = conv::Convolver::new(&ir).expect("valid 3-partition IR");
        let zero = [0.0f32; conv::BLOCK];
        let mut tone = [0.0f32; conv::BLOCK];
        // Zero-DC integer bin cosine (bin k=4 of N=2048): exact period inside BLOCK=1024.
        for (i, x) in tone.iter_mut().enumerate() {
            *x = (std::f32::consts::TAU * 4.0 * i as f32 / (2 * conv::BLOCK) as f32).cos();
        }

        // Exercise multiple full ring wraparounds (3 cycles of 4 blocks each).
        let mut out = [0.0f32; conv::BLOCK];
        for _cycle in 0..3 {
            // Block 0: partition 0 fires with 2.0 * 1.0 * tone (Hermitian mirror + 2/N).
            c.process(&tone, [1.0, 1.0], &mut out);
            for (i, &y) in out.iter().enumerate() {
                assert!((y - 2.0 * tone[i]).abs() < 1e-3, "p0 mismatch at {i}: {y}");
            }
            // Block 1: partition 1 is zero.
            c.process(&zero, [1.0, 1.0], &mut out);
            assert!(out.iter().all(|&y| y.abs() < 1e-4));
            // Block 2: partition 2 fires with 2.0 * 0.5 * tone = 1.0 * tone.
            c.process(&zero, [1.0, 1.0], &mut out);
            for (i, &y) in out.iter().enumerate() {
                assert!((y - tone[i]).abs() < 1e-3, "p2 mismatch at {i}: {y}");
            }
            // Block 3 (>= P=3 blocks after excitation): exact silence.
            c.process(&zero, [1.0, 1.0], &mut out);
            assert!(out.iter().all(|&y| y == 0.0));
        }
    }

    #[test]
    fn convolver_rejects_nonfinite_ir_and_sanitizes_bad_input() {
        // Retained NaN or Inf must be rejected by Convolver::new and reported by summarize_ir.
        let mut nan_ir = shift_partition(1.0);
        nan_ir[42] = f32::NAN;
        let s = conv::summarize_ir(&nan_ir);
        assert_eq!(s.partitions, 1);
        assert_eq!(s.nonfinite, 1);
        assert!(s.rms.is_finite());
        assert!(conv::Convolver::new(&nan_ir).is_none());

        let mut inf_ir = shift_partition(1.0);
        inf_ir[10] = f32::INFINITY;
        assert_eq!(conv::summarize_ir(&inf_ir).nonfinite, 1);
        assert!(conv::Convolver::new(&inf_ir).is_none());

        // Non-finite input samples and gains must be replaced by 0.0 (not mute valid
        // samples or corrupt delayed history). Verify exact match against a sanitized
        // reference across a 2-partition delayed IR.
        let mut ir = shift_partition(1.0);
        ir.extend_from_slice(&shift_partition(0.5));
        let mut c_bad = conv::Convolver::new(&ir).expect("valid IR");
        let mut c_ref = conv::Convolver::new(&ir).expect("valid IR");
        let mut bad = [0.0f32; conv::BLOCK];
        let mut clean = [0.0f32; conv::BLOCK];
        for i in 0..conv::BLOCK {
            let v = 0.25 * (std::f32::consts::TAU * 4.0 * i as f32 / (2 * conv::BLOCK) as f32).cos();
            bad[i] = v;
            clean[i] = v;
        }
        bad[0] = f32::NAN;
        bad[1] = f32::INFINITY;
        bad[2] = f32::NEG_INFINITY;
        clean[0] = 0.0;
        clean[1] = 0.0;
        clean[2] = 0.0;

        let mut out_bad = [0.0f32; conv::BLOCK];
        let mut out_ref = [0.0f32; conv::BLOCK];
        c_bad.process(&bad, [f32::NAN, 1.0], &mut out_bad);
        c_ref.process(&clean, [0.0, 1.0], &mut out_ref);
        assert!(out_bad.iter().fold(0.0f32, |m, &x| m.max(x.abs())) > 0.2);
        for (a, b) in out_bad.iter().zip(&out_ref) {
            assert!(a.is_finite());
            assert!((a - b).abs() < 1e-6, "sanitized output mismatch: {a} vs {b}");
        }

        // Block 1 (zero input): delayed partition 1 must still emit the valid sanitized history.
        c_bad.process(&[0.0f32; conv::BLOCK], [1.0, 1.0], &mut out_bad);
        c_ref.process(&[0.0f32; conv::BLOCK], [1.0, 1.0], &mut out_ref);
        assert!(out_bad.iter().fold(0.0f32, |m, &x| m.max(x.abs())) > 0.1);
        for (a, b) in out_bad.iter().zip(&out_ref) {
            assert!((a - b).abs() < 1e-6, "delayed history mismatch: {a} vs {b}");
        }

        // Block 2 (>= P=2 blocks after excitation): exact silence.
        c_bad.process(&[0.0f32; conv::BLOCK], [1.0, 1.0], &mut out_bad);
        assert!(out_bad.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn null_input_advances_history_and_reactivation_starts_clean() {
        let mut scratch = vec![0u8; 0x1_0000];
        let mut dsp: *mut Dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                scratch.as_mut_ptr().cast(),
                scratch.len() as u32,
                8,
                8,
                2,
                &mut dsp,
            ),
            S_OK
        );

        // 2-partition IR with response in partition 1 only (so excitation appears 1 block later).
        let mut ir = vec![0.0f32; 2 * conv::BLOCK];
        ir.extend_from_slice(&shift_partition(1.0));
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: conv::BLOCK as u32,
            channels: 1,
            ir: ir.as_ptr(),
            ir_floats: ir.len() as u32,
        };
        let mut status: *const Status = std::ptr::null();
        let mut stream: *mut Stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);

        let mut tone = [0.0f32; conv::BLOCK];
        for (i, x) in tone.iter_mut().enumerate() {
            *x = 0.25 * (std::f32::consts::TAU * 4.0 * i as f32 / (2 * conv::BLOCK) as f32).cos();
        }
        let mut out = [0.0f32; conv::BLOCK];
        let submit = |s: *mut Stream, input: *const f32, output: Option<&mut [f32; conv::BLOCK]>| {
            let cmd = Command {
                gains: [1.0, 1.0],
                input,
                output: output.map_or(std::ptr::null_mut(), |b| b.as_mut_ptr()),
                reserved: 0,
            };
            assert_eq!(XDspSubmitCommand(s, &cmd, std::ptr::null_mut()), S_OK);
        };

        // Block 0: feed tone -> partition 0 is 0, energy stored in ring.
        submit(stream, tone.as_ptr(), Some(&mut out));
        assert!(out.iter().all(|&x| x.abs() < 1e-4));

        // Block 1: submit NULL input with non-null output -> history MUST advance and emit tail!
        submit(stream, std::ptr::null(), Some(&mut out));
        let tail_peak = out.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(tail_peak > 0.4, "expected decaying reverb tail on null-input block 1, got {tail_peak}");

        // Block 2: another NULL input -> exact silence (energy has expired after P=2 blocks).
        submit(stream, std::ptr::null(), Some(&mut out));
        assert!(out.iter().all(|&x| x == 0.0), "expected silence after P null-input blocks");

        // Real input with NULL output must still populate history for the following block.
        submit(stream, tone.as_ptr(), None);
        submit(stream, std::ptr::null(), Some(&mut out));
        let after_null_out_peak = out.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(
            after_null_out_peak > 0.4,
            "expected tail after real-input/null-output submission, got {after_null_out_peak}"
        );
        submit(stream, std::ptr::null(), Some(&mut out));
        assert!(out.iter().all(|&x| x == 0.0));

        // Exciting again then submitting NULL input + NULL output also advances history.
        submit(stream, tone.as_ptr(), Some(&mut out));
        submit(stream, std::ptr::null(), None);
        submit(stream, std::ptr::null(), Some(&mut out));
        assert!(out.iter().all(|&x| x == 0.0));

        // Reactivation after excitation must start with zero-initialized history.
        submit(stream, tone.as_ptr(), Some(&mut out));
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        submit(stream, std::ptr::null(), Some(&mut out));
        assert!(out.iter().all(|&x| x == 0.0), "reactivated stream must start silent");

        // Long IR with retained NaN activates cleanly and outputs silence (no NaN hiss).
        let mut bad_long_ir = vec![0.0f32; 70 * 2 * conv::BLOCK];
        bad_long_ir[123] = f32::NAN;
        let bad_desc = StreamDesc {
            ir: bad_long_ir.as_ptr(),
            ir_floats: bad_long_ir.len() as u32,
            ..desc
        };
        let mut bad_status: *const Status = std::ptr::null();
        let mut bad_stream: *mut Stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &bad_desc, &mut bad_status, &mut bad_stream), S_OK);
        out.fill(1.0);
        submit(bad_stream, tone.as_ptr(), Some(&mut out));
        assert!(out.iter().all(|&x| x == 0.0));

        assert_eq!(XDspDeactivate(bad_stream), S_OK);
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }
}
