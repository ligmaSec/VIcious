//! Full-screen true-black OLED boot visual shown while initial pipelines
//! compile and while waiting for the first button press to enter the game.
//!
//! Design:
//! - True `#000000` OLED canvas (`ClearRenderTargetView` in SDR and HDR10 PQ10).
//! - Upright, anchored Event Horizon emblem (exact 5-circle SDF matching
//!   `docs/assets/logo.svg`) brought to life with a smooth entrance reveal,
//!   an orbiting accretion specular light sweep across the ruby crescent and
//!   silver horizon rim, a whisper-fine outer gravitational caustic arc, and a
//!   noise-free linear-light crimson-to-plum eclipse corona.
//! - Precision hairline progress rail with a soft gliding specular sheen and
//!   left/right-aligned analytical vector typography (zero horizontal jitter).
//! - Linear-light `[f32; 3]` rendering with a fast precomputed 4096-entry
//!   BT.2020 PQ10 LUT (zero per-pixel `powf`, zero dark-tone OLED banding).
//!
//! Disable with `LARP_BOOT_SCREEN=0`.

use std::collections::VecDeque;
use std::f32::consts::{PI, TAU};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::Texel;
use super::after_sunset::{self, BootSnapshot};
use super::batch::{Surface, Transfer};

const PHASE_COMPILING: u8 = 0;
const PHASE_READY: u8 = 1;
const PHASE_DONE: u8 = 2;

static ACTIVE: AtomicBool = AtomicBool::new(true);
static PHASE: AtomicU8 = AtomicU8::new(PHASE_COMPILING);
static MADE: AtomicU64 = AtomicU64::new(0);
static TOTAL: AtomicU64 = AtomicU64::new(0);

/// Complete output encoding key `(width, height, format, texel, hdr_bits)` so
/// legacy boot snapshots never display a stale transfer encoding or scale after
/// same-format HDR switches or resizes.
type LegacyOutputKey = (u32, u32, i32, Texel, u32);

/// Minimum animation timestamp (`>= 1.1 s`) used for the settled Ready frame so
/// immediate retained->legacy fallback after readiness renders the emblem and
/// Ready prompt at full opacity (`intro_silver = intro_ruby = intro_ui = 1.0`).
const LEGACY_SETTLED_READY_T: f32 = 2.0;

#[inline]
fn legacy_render_time(phase: u8, elapsed_secs: f32) -> f32 {
    if phase == PHASE_READY {
        elapsed_secs.max(LEGACY_SETTLED_READY_T)
    } else {
        elapsed_secs
    }
}

/// Pre-encoded legacy fallback boot frame built completely off-Present on the
/// `boot-ui` worker when DXC is absent or retained initialization fails.
struct LegacyReady {
    resource: ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    output: LegacyOutputKey,
}

// SAFETY: `ID3D12Resource` is free-threaded; cloned into `Hold.legacy_boot` on Present.
unsafe impl Send for LegacyReady {}
unsafe impl Sync for LegacyReady {}

/// Worker-local legacy rasterizer state (reclaimed automatically when the
/// `boot-ui` worker exits on `PHASE_DONE`, never retained in a global static).
struct LegacyState {
    started: Instant,
    last_draw: Option<Instant>,
    last_frame: Option<Instant>,
    display_frac: f32,
    published_ready: bool,
    linear: Vec<[f32; 3]>,
    pq_lut: Option<(u32, Vec<u16>)>,
    output: (u32, u32, i32, Texel, u32),
    upload_failures: u32,
}

/// Consecutive legacy upload-buffer allocation failures (~400 ms at 20 Hz)
/// before ending boot exclusivity cleanly so the user is never stranded on a
/// blank or stale frame without a Ready prompt (preserving pipeline input gate).
const LEGACY_UPLOAD_FAILURE_LIMIT: u32 = 8;

impl LegacyState {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last_draw: None,
            last_frame: None,
            display_frac: 0.0,
            published_ready: false,
            linear: Vec::new(),
            pq_lut: None,
            output: (0, 0, 0, Texel::Rgba8, 0),
            upload_failures: 0,
        }
    }

    fn record_upload_failure(&mut self) -> bool {
        self.upload_failures = self.upload_failures.saturating_add(1);
        if self.upload_failures >= LEGACY_UPLOAD_FAILURE_LIMIT {
            tracing::warn!(
                failures = self.upload_failures,
                "boot screen: legacy upload allocation failed repeatedly; ending boot exclusivity"
            );
            finish_boot_done_lockfree();
            true
        } else {
            false
        }
    }

    fn publish_tick(&mut self) -> BootTick {
        let phase = PHASE.load(Ordering::Acquire);
        if phase == PHASE_DONE {
            finish_boot_done_lockfree();
            return BootTick::Done;
        }
        if super::batch::retained_ready() {
            return BootTick::SwitchRenderer;
        }
        let now = Instant::now();

        let wh = LEGACY_OUTPUT_WH.load(Ordering::Acquire);
        let fmt_raw = LEGACY_OUTPUT_FMT.load(Ordering::Acquire);
        if wh == 0 || fmt_raw == 0 {
            // Wait for Present to supply the authoritative swapchain extent and
            // format before rendering or parking in Ready (never guess RGBA8).
            return BootTick::Sleep(Duration::from_millis(20));
        }
        let (width, height, format) = ((wh >> 32) as u32, (wh & 0xFFFF_FFFF) as u32, DXGI_FORMAT(fmt_raw));
        let Some(texel) = texel(format) else {
            return BootTick::Sleep(Duration::from_millis(20));
        };
        let Some(host) = crate::host::host_if_initialized() else {
            return BootTick::Sleep(Duration::from_millis(20));
        };

        let hdr_bits = crate::hdr::panel_look();
        let output = (width, height, format.0, texel, hdr_bits);
        if self.output != output {
            self.output = output;
            self.last_draw = None;
            self.published_ready = false;
        }

        // Park at 0 Hz once the settled Ready screen is published for this output.
        if phase == PHASE_READY && self.published_ready {
            return BootTick::ParkReady;
        }

        let scale = (height as f32 / 1080.0).clamp(0.65, 2.5);
        let box_w = ((520.0 * scale).round() as u32).min(width);
        let box_h = ((400.0 * scale).round() as u32).min(height);
        if box_w < 64 || box_h < 64 {
            return BootTick::Sleep(Duration::from_millis(20));
        }

        let should_draw = phase == PHASE_READY
            || self.last_draw.is_none_or(|t| now.saturating_duration_since(t) >= RETAINED_COMPILE_STEP);
        if should_draw {
            let dt = self
                .last_frame
                .map_or(0.05, |t| now.saturating_duration_since(t).as_secs_f32().clamp(0.001, 0.1));
            self.last_frame = Some(now);
            self.last_draw = Some(now);

            let made = MADE.load(Ordering::Relaxed);
            let total = TOTAL.load(Ordering::Relaxed);
            let target_frac = if phase != PHASE_COMPILING {
                1.0
            } else if total > 0 {
                (made as f64 / total as f64).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            if phase == PHASE_READY {
                self.display_frac = 1.0;
            } else {
                let alpha = 1.0 - (-dt * 9.0).exp();
                if target_frac < self.display_frac {
                    self.display_frac = target_frac;
                } else {
                    self.display_frac += (target_frac - self.display_frac) * alpha;
                }
            }

            let t = legacy_render_time(phase, now.saturating_duration_since(self.started).as_secs_f32());
            // In PHASE_READY, render a single settled prompt frame and park at 0 Hz.
            let ready_t = (phase == PHASE_READY).then_some(1.0f32);

            render_widget_linear(
                &mut self.linear,
                box_w,
                box_h,
                scale,
                t,
                ready_t,
                phase,
                made,
                total,
                self.display_frac,
                1.0,
            );

            let pq_lut: Option<&[u16]> = if texel == Texel::Pq10 {
                if self.pq_lut.as_ref().is_none_or(|(b, _)| *b != hdr_bits) {
                    let white = f32::from_bits(hdr_bits).max(80.0);
                    self.pq_lut = Some((hdr_bits, build_pq_lut(white)));
                }
                self.pq_lut.as_ref().map(|(_, v)| v.as_slice())
            } else {
                None
            };

            let pitch = (u64::from(box_w) * texel.bytes() as u64)
                .next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT));
            if let Some((resource, data)) = host.upload_buffer(crate::hostmem::Pool::Upload, pitch * u64::from(box_h)) {
                self.upload_failures = 0;
                let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: format,
                        Width: box_w,
                        Height: box_h,
                        Depth: 1,
                        RowPitch: pitch as u32,
                    },
                };
                // SAFETY: `data` points to the mapped upload buffer of `pitch * box_h` bytes.
                unsafe { encode_linear(&self.linear, box_w, box_h, texel, pq_lut, data, pitch as usize) };
                let ready = Arc::new(LegacyReady {
                    resource,
                    footprint,
                    output,
                });
                let prev = {
                    let mut guard = LEGACY_READY.lock().unwrap_or_else(|e| e.into_inner());
                    guard.replace(ready)
                };
                // Drop any replaced upload buffer OUTSIDE `LEGACY_READY` so Present
                // `try_lock()` only sees a ~10 ns pointer swap.
                drop(prev);
                if phase == PHASE_READY {
                    self.published_ready = true;
                    return BootTick::ParkReady;
                }
            } else if self.record_upload_failure() {
                return BootTick::Done;
            }
        }
        BootTick::Sleep(RETAINED_COMPILE_STEP)
    }
}

static LEGACY_READY: Mutex<Option<Arc<LegacyReady>>> = Mutex::new(None);
static LEGACY_OUTPUT_WH: AtomicU64 = AtomicU64::new(0);
static LEGACY_OUTPUT_FMT: AtomicI32 = AtomicI32::new(0);
static LEGACY_OUTPUT_HDR: AtomicU32 = AtomicU32::new(0);

/// Record authoritative Present swapchain parameters lock-free and wake the
/// off-Present `boot-ui` worker whenever dimensions, format, or HDR look change.
fn update_legacy_output(width: u32, height: u32, format: DXGI_FORMAT, hdr_bits: u32) {
    let packed = (u64::from(width) << 32) | u64::from(height);
    let prev_wh = LEGACY_OUTPUT_WH.swap(packed, Ordering::AcqRel);
    let prev_fmt = LEGACY_OUTPUT_FMT.swap(format.0, Ordering::AcqRel);
    let prev_hdr = LEGACY_OUTPUT_HDR.swap(hdr_bits, Ordering::AcqRel);
    if prev_wh != packed || prev_fmt != format.0 || prev_hdr != hdr_bits {
        notify_output_changed();
    }
}

static ENABLED: OnceLock<bool> = OnceLock::new();

fn resolve_enabled(default_on: bool) -> bool {
    let on = match std::env::var("LARP_BOOT_SCREEN")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("0" | "off" | "false" | "no") => false,
        Some("1" | "on" | "true" | "yes") => true,
        _ => default_on,
    };
    if !on {
        PHASE.store(PHASE_DONE, Ordering::Release);
        ACTIVE.store(false, Ordering::Release);
        super::update_visible(0, super::VIS_BOOT);
    } else if PHASE.load(Ordering::Acquire) != PHASE_DONE {
        super::update_visible(super::VIS_BOOT, 0);
    }
    on
}

/// Configures whether the boot screen runs by default before the first present.
/// Unless `LARP_BOOT_SCREEN` explicitly overrides it, the boot screen is only
/// enabled when `-skipToIIS` is passed (auto-disabled when playing the intro).
pub fn configure(skip_to_iis: bool) {
    let _ = ENABLED.get_or_init(|| resolve_enabled(skip_to_iis));
}

/// Whether the boot screen feature is enabled (`LARP_BOOT_SCREEN`).
pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| resolve_enabled(true))
}

/// Fast lock-free check for the present path.
#[inline]
pub fn active() -> bool {
    if ENABLED.get().is_none() {
        let _ = enabled();
    }
    super::visible().boot()
}

/// True once the boot screen has finished or been disabled (`PHASE_DONE`), so
/// post-boot GPU caches and upload rings can be reclaimed cleanly.
#[inline]
pub(crate) fn is_done() -> bool {
    PHASE.load(Ordering::Acquire) == PHASE_DONE
}

/// True once initial pipeline compilation has finished and the boot screen is
/// waiting for the user's first button/key/mouse press.
#[inline]
pub fn is_ready() -> bool {
    active() && PHASE.load(Ordering::Acquire) == PHASE_READY
}

/// Updates the shader/pipeline progress shown on the boot screen.
pub(crate) fn set_progress(made: u64, total: u64) {
    MADE.store(made, Ordering::Relaxed);
    TOTAL.store(total, Ordering::Relaxed);
    ensure_worker();
}

/// Boot card update cadence while compiling (20 Hz).
const RETAINED_COMPILE_STEP: Duration = Duration::from_millis(50);
/// Sliding window for pipeline & shader throughput rates.
const RATE_WINDOW: Duration = Duration::from_secs(2);
/// Require denominator stability before displaying an ETA.
const ETA_STABLE_WINDOW: Duration = Duration::from_secs(1);

static BOOT_WAKE_SEQ: AtomicU64 = AtomicU64::new(0);
static BOOT_WORKER_THREAD: OnceLock<std::thread::Thread> = OnceLock::new();
static BOOT_WORKER_STARTED: AtomicBool = AtomicBool::new(false);

/// Lock-free, lost-wakeup-free wake for the off-Present `boot-ui` worker:
/// bumps `BOOT_WAKE_SEQ` and issues a sticky `Thread::unpark()` permit.
#[inline]
fn wake_boot_worker() {
    BOOT_WAKE_SEQ.fetch_add(1, Ordering::AcqRel);
    if let Some(t) = BOOT_WORKER_THREAD.get() {
        t.unpark();
    }
}

/// Notify the off-Present `boot-ui` worker lock-free whenever swapchain
/// dimensions, format, or HDR look change (never blocks Present, never drops wakes).
#[inline]
pub(crate) fn notify_output_changed() {
    wake_boot_worker();
}

pub(crate) fn wake_worker() {
    wake_boot_worker();
}

/// Atomically complete boot exit without taking any mutex on Present: sets
/// `PHASE_DONE`, clears `ACTIVE` and `VIS_BOOT`, and bumps the HUD timing
/// generation so post-boot telemetry starts clean. Leaves the final boot packet
/// intact so any concurrent Present frame that entered `booting == true` 1 us
/// earlier never loses its cache or flashes black.
fn finish_boot_done_lockfree() {
    let prev = PHASE.swap(PHASE_DONE, Ordering::AcqRel);
    ACTIVE.store(false, Ordering::Release);
    super::update_visible(0, super::VIS_BOOT);
    if prev != PHASE_DONE {
        super::perf::mark_boot_reset();
    }
}

/// Lock-free Present-thread check resolved BEFORE selecting the boot-exclusive
/// rendering path for BOTH retained and legacy renderers. Returns `true` once
/// dismissal completes so Present renders the live game scene with zero delay
/// and zero black frame.
#[inline]
pub(crate) fn check_dismissed() -> bool {
    if PHASE.load(Ordering::Acquire) == PHASE_DONE {
        ACTIVE.store(false, Ordering::Release);
        super::update_visible(0, super::VIS_BOOT);
        return true;
    }
    false
}

/// Fail-open handler when `boot-ui` worker thread creation fails: end boot
/// exclusivity cleanly so the user is never stranded on a blank Canvas/black
/// frame without a Ready prompt (while preserving `pipeline::holding_input()`).
fn handle_worker_spawn_failure() {
    BOOT_WORKER_STARTED.store(false, Ordering::Release);
    finish_boot_done_lockfree();
    super::batch::reclaim_queued_boot_resources_off_present();
}

/// Spawns the self-terminating off-Present `boot-ui` worker once when boot is
/// active (serving retained GPU packets when ready, or off-Present legacy
/// fallback when DXC is absent or retained initialization fails). Zero work on Present.
pub(crate) fn ensure_worker() {
    if !enabled() || PHASE.load(Ordering::Acquire) == PHASE_DONE {
        return;
    }
    if BOOT_WORKER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        wake_boot_worker();
        return;
    }
    let state = RetainedState::new();
    match std::thread::Builder::new()
        .name("boot-ui".into())
        .spawn(move || {
            let _ = BOOT_WORKER_THREAD.set(std::thread::current());
            boot_worker_loop(state);
        }) {
        Ok(handle) => {
            let _ = BOOT_WORKER_THREAD.set(handle.thread().clone());
            wake_boot_worker();
        }
        Err(_) => {
            handle_worker_spawn_failure();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BootTick {
    /// Boot dismissal completed (`PHASE_DONE`): reclaim working state and exit worker.
    Done,
    /// Renderer availability changed mid-tick: keep worker alive and re-select immediately.
    SwitchRenderer,
    /// Ready screen published and settled: park at 0 Hz until input or renderer change.
    ParkReady,
    /// Continue updating on the bounded cadence.
    Sleep(Duration),
}

fn boot_stage_label(phase: u8, made: u64, total: u64) -> &'static str {
    if phase != PHASE_COMPILING {
        "Ready"
    } else {
        after_sunset::compiling_stage_label(made, total)
    }
}

struct RetainedState {
    last_frame: Option<Instant>,
    display_frac: f32,
    pipe_samples: VecDeque<(Instant, u64)>,
    shader_samples: VecDeque<(Instant, u64)>,
    total_stable: Option<(u64, Instant)>,
    last_output: (u32, u32, u32, u32, bool, u32),
    published_ready: bool,
    last_snap_sig: Option<u64>,
}

fn advance_display_frac(prev: f32, target_frac: f32, dt: f32, compiling: bool) -> f32 {
    if !compiling {
        return 1.0;
    }
    let alpha = 1.0 - (-dt / 0.10).exp();
    let mut next = if target_frac < prev {
        target_frac
    } else {
        prev + (target_frac - prev) * alpha
    };
    if (target_frac - next).abs() < 0.002 {
        next = target_frac;
    }
    next
}

impl RetainedState {
    fn new() -> Self {
        Self {
            last_frame: None,
            display_frac: 0.0,
            pipe_samples: VecDeque::with_capacity(32),
            shader_samples: VecDeque::with_capacity(32),
            total_stable: None,
            last_output: (0, 0, 0, 0, false, 0),
            published_ready: false,
            last_snap_sig: None,
        }
    }

    /// Runs on the off-Present `boot-ui` worker. Never terminates the worker on
    /// a retained->legacy fallback transition (`BootTick::SwitchRenderer`).
    fn publish_tick(&mut self) -> BootTick {
        if !super::batch::retained_ready() {
            return BootTick::SwitchRenderer;
        }
        let phase = PHASE.load(Ordering::Acquire);
        if phase == PHASE_DONE {
            finish_boot_done_lockfree();
            return BootTick::Done;
        }
        let now = Instant::now();
        let (back_w, back_h) = super::perf::output_size_public().unwrap_or((1920, 1080));
        let (dpi, client_h) = crate::host::shown_dpi().unwrap_or((96, back_h));
        let back_is_pq = crate::hdr::back_is_pq();
        let ui_white = crate::hdr::ui_white_nits().round().max(80.0) as u32;
        let output_key = (back_w, back_h, dpi, client_h, back_is_pq, ui_white);
        let output_changed = self.last_output != output_key;
        if output_changed {
            self.last_output = output_key;
            self.published_ready = false;
            self.last_snap_sig = None;
        }

        if phase == PHASE_READY && self.published_ready && !output_changed {
            // 0 Hz park while waiting for user input.
            return BootTick::ParkReady;
        }

        let dt = self
            .last_frame
            .map_or(0.05, |t| now.saturating_duration_since(t).as_secs_f32().clamp(0.001, 0.1));
        self.last_frame = Some(now);

        let made = MADE.load(Ordering::Relaxed);
        let total = TOTAL.load(Ordering::Relaxed);
        let target_frac = if phase != PHASE_COMPILING {
            1.0
        } else if total > 0 {
            (made as f64 / total as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        self.display_frac = advance_display_frac(self.display_frac, target_frac, dt, phase == PHASE_COMPILING);

        let pipe_rate = if phase == PHASE_COMPILING {
            sample_rate(&mut self.pipe_samples, now, made)
        } else {
            None
        };
        let shaders_seen = crate::pipeline::kept()[0];
        let shader_rate = if phase == PHASE_COMPILING {
            sample_rate(&mut self.shader_samples, now, shaders_seen)
        } else {
            None
        };

        let eta_secs = if phase == PHASE_COMPILING && total > made {
            let stable_for = match self.total_stable {
                Some((prev_t, since)) if prev_t == total => now.saturating_duration_since(since),
                _ => {
                    self.total_stable = Some((total, now));
                    Duration::ZERO
                }
            };
            if stable_for >= ETA_STABLE_WINDOW {
                pipe_rate
                    .filter(|&r| r >= 0.5)
                    .map(|r| ((total - made) as f32 / r).ceil().max(1.0) as u64)
            } else {
                None
            }
        } else {
            None
        };

        let stage = boot_stage_label(phase, made, total);

        let (up_kind, up_preset) = crate::dlss::confirmed_active_upscaler();
        let upscaler = match up_kind {
            crate::dlss::UpscalerKind::BuiltIn => None,
            crate::dlss::UpscalerKind::Dlss => Some(
                up_preset
                    .map(|p| format!("DLSS {p}"))
                    .unwrap_or_else(|| "DLSS".to_owned()),
            ),
            crate::dlss::UpscalerKind::Fsr => Some(
                up_preset
                    .map(|p| format!("FSR {p}"))
                    .unwrap_or_else(|| "FSR".to_owned()),
            ),
            crate::dlss::UpscalerKind::Xess => Some(
                up_preset
                    .map(|p| format!("XeSS {p}"))
                    .unwrap_or_else(|| "XeSS".to_owned()),
            ),
        };
        // Omit the optional FG badge during startup boot before gameplay camera
        // inputs arrive rather than advertising a dormant/unconfirmed generator.
        let frame_gen = None;
        let color_mode = if back_is_pq {
            format!("HDR10 {ui_white}n")
        } else {
            "SDR".to_owned()
        };
        let backend = if crate::host::on_wine() { "Proton" } else { "Windows" };

        let snap = BootSnapshot {
            stage,
            ready: phase != PHASE_COMPILING,
            made,
            total: total.max(made),
            display_frac: self.display_frac,
            pipe_rate,
            eta_secs,
            shaders_seen,
            shader_rate,
            backend,
            gpu_name: super::perf::boot_gpu_name(),
            resolution: format_resolution(back_w, back_h),
            upscaler,
            frame_gen,
            color_mode,
            fade: 1.0,
        };
        // Skip rebuilding and republishing the retained boot card when no
        // visible field or progress bar pixel changed.
        let sig = boot_snapshot_signature(&snap, (back_w, back_h, dpi, client_h));
        if self.last_snap_sig != Some(sig) {
            self.last_snap_sig = Some(sig);
            let pkt = after_sunset::build_boot_packet(&snap, back_w, back_h, dpi, client_h);
            after_sunset::publish_packet(Surface::Boot, pkt);
        }
        if phase == PHASE_READY && self.display_frac >= 0.999 {
            self.published_ready = true;
            return BootTick::ParkReady;
        }
        BootTick::Sleep(RETAINED_COMPILE_STEP)
    }
}

fn boot_snapshot_signature(snap: &BootSnapshot, output: (u32, u32, u32, u32)) -> u64 {
    struct Fnv(u64);
    impl Fnv {
        fn mix(&mut self, v: u64) {
            self.0 ^= v;
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
        fn mix_str(&mut self, s: &str) {
            for &b in s.as_bytes() {
                self.mix(u64::from(b));
            }
            self.mix(0xff);
        }
    }
    let mut h = Fnv(0xcbf2_9ce4_8422_2325);
    h.mix_str(snap.stage);
    h.mix(u64::from(snap.ready));
    h.mix(snap.made);
    h.mix(snap.total);
    // 592-unit progress track: quantize fill to 1/1000 so sub-pixel drift never triggers rebuilds.
    h.mix((snap.display_frac.clamp(0.0, 1.0) * 1000.0).round() as u64);
    h.mix(snap.pipe_rate.map_or(u64::MAX, |r| (r * 10.0).round() as u64));
    h.mix(snap.eta_secs.unwrap_or(u64::MAX));
    h.mix(snap.shaders_seen);
    h.mix(snap.shader_rate.map_or(u64::MAX, |r| (r * 10.0).round() as u64));
    h.mix_str(snap.backend);
    h.mix_str(&snap.gpu_name);
    h.mix_str(&snap.resolution);
    h.mix_str(snap.upscaler.as_deref().unwrap_or(""));
    h.mix_str(snap.frame_gen.as_deref().unwrap_or(""));
    h.mix_str(&snap.color_mode);
    h.mix(u64::from(output.0));
    h.mix(u64::from(output.1));
    h.mix(u64::from(output.2));
    h.mix(u64::from(output.3));
    h.0
}

fn boot_worker_loop(mut retained: RetainedState) {
    let mut legacy: Option<LegacyState> = None;
    loop {
        let seen = BOOT_WAKE_SEQ.load(Ordering::Acquire);
        if PHASE.load(Ordering::Acquire) == PHASE_DONE {
            break;
        }
        let using_retained = super::batch::retained_ready();
        let tick = if using_retained {
            if legacy.take().is_some() {
                let prev = LEGACY_READY.lock().unwrap_or_else(|e| e.into_inner()).take();
                drop(prev);
            }
            retained.publish_tick()
        } else if !super::batch::shaders_available() || super::batch::renderer_failed() {
            legacy.get_or_insert_with(LegacyState::new).publish_tick()
        } else {
            // `larp-ui-prep` is still warming up (~5 ms on frame 1); wait briefly
            // rather than allocating legacy CPU/GPU fallback buffers unnecessarily.
            BootTick::Sleep(Duration::from_millis(20))
        };
        match tick {
            BootTick::Done => break,
            BootTick::SwitchRenderer => continue,
            BootTick::ParkReady => {
                // Wait for explicit output/dismiss wakeups, or poll at 4 Hz so
                // DPI-only monitor moves (same swapchain dimensions, changed
                // `shown_dpi()`) rescale the Ready card with zero Present cost.
                if BOOT_WAKE_SEQ.load(Ordering::Acquire) == seen
                    && PHASE.load(Ordering::Acquire) == PHASE_READY
                    && super::batch::retained_ready() == using_retained
                {
                    std::thread::park_timeout(Duration::from_millis(250));
                }
            }
            BootTick::Sleep(dur) => {
                if BOOT_WAKE_SEQ.load(Ordering::Acquire) == seen {
                    std::thread::park_timeout(dur);
                }
            }
        }
    }
    // Reclaim all boot CPU/GPU working memory off-Present once dismissed (both
    // local legacy buffers and any unpolled Boot caches/rings sitting inside
    // `PrepCoordinator` completed slots); any already-submitted frame keeps its
    // own `ID3D12Resource` / `SurfaceCache` reference inside its `Hold`.
    drop(legacy);
    let prev = LEGACY_READY.lock().unwrap_or_else(|e| e.into_inner()).take();
    drop(prev);
    after_sunset::clear_packet(Surface::Boot);
    super::batch::reclaim_queued_boot_resources_off_present();
}

fn sample_rate(buf: &mut VecDeque<(Instant, u64)>, now: Instant, val: u64) -> Option<f32> {
    if buf.back().is_none_or(|&(t, _)| now.saturating_duration_since(t) >= Duration::from_millis(100)) {
        buf.push_back((now, val));
    }
    while buf.len() > 2 && now.saturating_duration_since(buf[0].0) > RATE_WINDOW {
        buf.pop_front();
    }
    let &(t0, v0) = buf.front()?;
    let dt = now.saturating_duration_since(t0).as_secs_f32();
    if dt < 0.25 || val < v0 {
        return None;
    }
    Some((val - v0) as f32 / dt)
}

fn format_resolution(w: u32, h: u32) -> String {
    match (w, h) {
        (3840, 2160) => "3840x2160".to_owned(),
        (2560, 1440) => "2560x1440".to_owned(),
        (1920, 1080) => "1920x1080".to_owned(),
        _ => format!("{w}x{h}"),
    }
}

/// Called when initial pipeline warmup finishes: transitions from compiling to
/// the ready prompt ("PRESS ANY BUTTON TO CONTINUE").
pub(crate) fn mark_ready() {
    if !enabled() {
        return;
    }
    ensure_worker();
    if PHASE
        .compare_exchange(PHASE_COMPILING, PHASE_READY, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        wake_boot_worker();
    }
}

/// Dismisses the boot screen immediately after the user presses a button/key
/// while ready so the first interactive title frame is never concealed behind
/// a lingering boot-exclusive pass.
pub fn dismiss() {
    if !enabled() {
        return;
    }
    finish_boot_done_lockfree();
    wake_boot_worker();
}

/// Decision taken on Present when retained `draw_boot` does not draw a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootFallbackAction {
    /// Dismissal raced boot path selection: abort boot-exclusive draw and
    /// fall straight through to normal live-scene rendering (zero blank frame).
    RenderScene,
    /// Retained UI is still warming up off-Present (~5 ms on frame 1): clear
    /// to After Sunset `Canvas` without invoking legacy CPU rasterization.
    ClearCanvas,
    /// Permanent legacy fallback (`!shaders_available() || renderer_failed()`):
    /// copy pre-encoded legacy buffer if ready, or clear black while warming up.
    LegacyFallback,
}

#[inline]
pub(crate) fn resolve_boot_fallback(
    dismissed_now: bool,
    shaders_avail: bool,
    renderer_failed: bool,
) -> BootFallbackAction {
    if dismissed_now {
        BootFallbackAction::RenderScene
    } else if shaders_avail && !renderer_failed {
        BootFallbackAction::ClearCanvas
    } else {
        BootFallbackAction::LegacyFallback
    }
}

/// Clears `back` (in `D3D12_RESOURCE_STATE_RENDER_TARGET`) to pure `#000000`
/// using the pre-allocated per-presenter CPU RTV slot (`slot`: `0` = Host, `1` = FG).
pub(crate) fn clear_black(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    slot: usize,
) {
    let Some(target) = host.boot_clear_rtv(back, None, slot) else {
        return;
    };
    // SAFETY: `back` is in render-target state and `target` is the presenter's pre-allocated boot RTV slot.
    unsafe { list.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0], None) };
}

/// Clears `back` (in `D3D12_RESOURCE_STATE_RENDER_TARGET`) to the After Sunset
/// `Canvas` (`#110A22`) backdrop in the swapchain's exact output transfer space
/// while `larp-ui-prep` finishes its ~5 ms frame-1 warmup off-Present.
pub(crate) fn clear_canvas(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    format: DXGI_FORMAT,
    slot: usize,
) {
    let hdr_active = crate::hdr::active();
    let back_is_pq = crate::hdr::back_is_pq();
    let transfer = Transfer::resolve(format, back_is_pq, hdr_active);
    let ui_white = crate::hdr::ui_white_nits().max(80.0);
    let rtv_format = match (format, transfer) {
        (DXGI_FORMAT_R8G8B8A8_UNORM, Transfer::LinearSdr) => DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
        (DXGI_FORMAT_B8G8R8A8_UNORM, Transfer::LinearSdr) => DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
        _ => format,
    };
    let rtv_desc = D3D12_RENDER_TARGET_VIEW_DESC {
        Format: rtv_format,
        ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_RTV::default(),
        },
    };
    let clear_rgba = after_sunset::canvas_clear_color(transfer, ui_white);
    let Some(target) = host.boot_clear_rtv(back, Some(&rtv_desc), slot) else {
        return;
    };
    // SAFETY: `back` is in render-target state and `target` is the presenter's pre-allocated boot RTV slot.
    unsafe { list.ClearRenderTargetView(target, &clear_rgba, None) };
}

/// Validated pre-encoded legacy boot upload snapshot captured before clearing `back`,
/// avoiding both mid-frame dismissal black flashes and Present-side drops on mismatch.
#[derive(Clone)]
pub(crate) struct LegacyBootCopy {
    resource: ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    output: LegacyOutputKey,
}

impl LegacyBootCopy {
    #[inline]
    pub(crate) fn matches(&self, format: DXGI_FORMAT, width: u32, height: u32, hdr_bits: u32) -> bool {
        let Some(expected_texel) = texel(format) else {
            return false;
        };
        let expected: LegacyOutputKey = (width, height, format.0, expected_texel, hdr_bits);
        let f = self.footprint.Footprint;
        legacy_output_matches(self.output, expected) && f.Width <= width && f.Height <= height
    }

    #[inline]
    pub(crate) fn into_resource(self) -> ID3D12Resource {
        self.resource
    }
}

/// Outcome of non-blocking `LEGACY_READY` inspection on Present.
pub(crate) enum LegacyPeek {
    /// Fresh validated snapshot matching `(width, height, format, texel, hdr_bits)`.
    Ready(LegacyBootCopy),
    /// `LEGACY_READY` mutex was momentarily held by `boot-ui`: caller should
    /// preserve its last matching cached snapshot to prevent a 1-frame black flash.
    Contended,
    /// No matching snapshot is published (unready, output mismatch, or dismissed).
    Unavailable,
}

#[inline]
fn legacy_output_matches(stored: LegacyOutputKey, expected: LegacyOutputKey) -> bool {
    stored == expected
}

/// Non-blockingly inspect and snapshot a matching off-Present legacy fallback
/// boot buffer BEFORE recording `clear_black` on `back`. Validates the full
/// output encoding key `(width, height, format, texel, hdr_bits)` and footprint
/// inside the `try_lock` guard so mismatched buffers never drop on Present or
/// display a stale SDR/HDR transfer encoding. Distinguishes lock contention
/// (`LegacyPeek::Contended`) from absence (`LegacyPeek::Unavailable`) so
/// presenters can preserve the last matching snapshot without flashing black.
pub(crate) fn peek_legacy_ready(
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
    vis: super::Visible,
) -> LegacyPeek {
    if !vis.boot() {
        return LegacyPeek::Unavailable;
    }
    let hdr_bits = crate::hdr::panel_look();
    update_legacy_output(width, height, format, hdr_bits);
    let Some(expected_texel) = texel(format) else {
        return LegacyPeek::Unavailable;
    };
    let expected_output: LegacyOutputKey = (width, height, format.0, expected_texel, hdr_bits);

    let Ok(guard) = LEGACY_READY.try_lock() else {
        return LegacyPeek::Contended;
    };
    let Some(ready) = guard.as_ref() else {
        return LegacyPeek::Unavailable;
    };
    if !legacy_output_matches(ready.output, expected_output) {
        return LegacyPeek::Unavailable;
    }
    let f = ready.footprint.Footprint;
    if f.Width > width || f.Height > height {
        return LegacyPeek::Unavailable;
    }
    LegacyPeek::Ready(LegacyBootCopy {
        resource: ready.resource.clone(),
        footprint: ready.footprint,
        output: ready.output,
    })
}

/// Copies a validated [`LegacyBootCopy`] into `back` (which must be in
/// `D3D12_RESOURCE_STATE_COPY_DEST`) and transfers ownership of the upload
/// resource directly into `Hold.legacy_boot` (zero COM Release on Present).
pub(crate) fn copy_legacy_ready(
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    width: u32,
    height: u32,
    ready: LegacyBootCopy,
) -> ID3D12Resource {
    let f = ready.footprint.Footprint;
    let dst_x = (width - f.Width) / 2;
    let dst_y = (height - f.Height) / 2;
    let from = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: borrowed pointer; `ready.resource` is returned and pinned in `Hold.legacy_boot`.
        pResource: unsafe { std::mem::transmute_copy(&ready.resource) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: ready.footprint,
        },
    };
    let to = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: borrowed pointer to the active swap chain back buffer.
        pResource: unsafe { std::mem::transmute_copy(back) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
    };
    // SAFETY: `list` is open and `back` is in `D3D12_RESOURCE_STATE_COPY_DEST`.
    unsafe { list.CopyTextureRegion(&to, dst_x, dst_y, 0, &from, None) };
    ready.resource
}

fn texel(format: DXGI_FORMAT) -> Option<Texel> {
    Some(match format {
        DXGI_FORMAT_R8G8B8A8_UNORM => Texel::Rgba8,
        DXGI_FORMAT_B8G8R8A8_UNORM => Texel::Bgra8,
        DXGI_FORMAT_R10G10B10A2_UNORM if crate::hdr::back_is_pq() => Texel::Pq10,
        DXGI_FORMAT_R10G10B10A2_UNORM => Texel::Rgb10a2,
        DXGI_FORMAT_R16G16B16A16_FLOAT => Texel::Rgba16f,
        _ => return None,
    })
}

// ============================================================================
// Fast Linear-Light -> SDR / HDR10 (PQ10) Encoder (zero per-pixel powf)
// ============================================================================

/// Maximum linear intensity relative to UI white (allows subtle HDR highlights
/// up to 1.4x UI white on the silver glint and ember crest).
const PQ_LUT_MAX_LIN: f32 = 1.5;
const PQ_LUT_SIZE: usize = 4096;

/// Precomputes a sqrt-warped 4096-entry ST 2084 PQ10 LUT for `white_nits`.
/// Sqrt warping packs extra resolution into dark OLED tones where PQ is steepest.
fn build_pq_lut(white_nits: f32) -> Vec<u16> {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.843_75;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 18.851_562;
    const C3: f32 = 18.6875;

    let mut lut = vec![0u16; PQ_LUT_SIZE];
    let inv = 1.0 / (PQ_LUT_SIZE - 1) as f32;
    for (i, slot) in lut.iter_mut().enumerate() {
        let u = i as f32 * inv;
        let lin = u * u * PQ_LUT_MAX_LIN;
        let nits = (lin * white_nits).clamp(0.0, 10_000.0);
        let y = (nits / 10_000.0).powf(M1);
        let pq = ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2);
        *slot = (pq * 1023.0).round().clamp(0.0, 1023.0) as u16;
    }
    lut
}

/// Fast 4096-entry linear-to-sRGB LUT (sqrt-warped) for zero-powf SDR encoding.
fn srgb_lut() -> &'static [f32; 4096] {
    static LUT: OnceLock<[f32; 4096]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0.0f32; 4096];
        let inv = 1.0 / 4095.0;
        for (i, slot) in t.iter_mut().enumerate() {
            let u = i as f32 * inv;
            let c = u * u;
            *slot = if c <= 0.003_130_8 {
                12.92 * c
            } else {
                1.055 * c.powf(1.0 / 2.4) - 0.055
            };
        }
        t
    })
}

#[inline]
fn srgb_from_linear(lut: &[f32; 4096], c: f32) -> f32 {
    if c <= 0.0 {
        return 0.0;
    }
    if c >= 1.0 {
        return 1.0;
    }
    let idx = (c.sqrt() * 4095.0).round() as usize;
    lut[idx.min(4095)]
}

#[inline]
fn pq_from_linear(lut: &[u16], c: f32) -> u32 {
    if c <= 0.0 {
        return 0;
    }
    let u = (c / PQ_LUT_MAX_LIN).min(1.0).sqrt();
    let idx = (u * (PQ_LUT_SIZE - 1) as f32).round() as usize;
    u32::from(lut[idx.min(PQ_LUT_SIZE - 1)])
}

/// IEEE 754 binary16 for non-negative finite linear light values.
#[inline]
fn half(v: f32) -> u16 {
    let bits = v.to_bits();
    let exp = ((bits >> 23) & 0xff) as i32 - 127;
    let frac = bits & 0x007f_ffff;
    if exp < -14 {
        0
    } else if exp > 15 {
        0x7c00
    } else {
        (((exp + 15) as u16) << 10) | ((frac >> 13) as u16)
    }
}

/// 4x4 Bayer ordered dither in [-0.5, 0.5] to eliminate 8-bit dark OLED banding.
#[inline]
fn bayer(x: usize, y: usize) -> f32 {
    const M: [u8; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
    (f32::from(M[((y & 3) << 2) | (x & 3)]) + 0.5) / 16.0 - 0.5
}

/// Encodes linear BT.709 `[f32; 3]` pixels into the swap chain's exact texel format.
///
/// # Safety
/// `to` must point to at least `height * pitch` writable bytes, with `pitch >= width * texel.bytes()`.
unsafe fn encode_linear(
    linear: &[[f32; 3]],
    width: u32,
    height: u32,
    texel: Texel,
    pq_lut: Option<&[u16]>,
    to: *mut u8,
    pitch: usize,
) {
    // BT.709 -> BT.2020 linear matrix (matches `crate::hdr`).
    const M00: f32 = 0.627_403_9;
    const M01: f32 = 0.329_283;
    const M02: f32 = 0.043_313_1;
    const M10: f32 = 0.069_097_3;
    const M11: f32 = 0.919_540_4;
    const M12: f32 = 0.011_362_3;
    const M20: f32 = 0.016_391_4;
    const M21: f32 = 0.088_013_3;
    const M22: f32 = 0.895_595_3;

    let srgb = srgb_lut();
    let w = width as usize;
    let h = height as usize;

    for y in 0..h {
        let row = &linear[y * w..(y + 1) * w];
        // SAFETY: within caller's `height * pitch` allocation.
        let out = unsafe { to.add(y * pitch) };
        match texel {
            Texel::Pq10 => {
                let lut = pq_lut.expect("pq_lut required for Pq10");
                for (x, &[lr, lg, lb]) in row.iter().enumerate() {
                    let v = if lr <= 0.0 && lg <= 0.0 && lb <= 0.0 {
                        3u32 << 30
                    } else {
                        let r20 = (M00 * lr + M01 * lg + M02 * lb).max(0.0);
                        let g20 = (M10 * lr + M11 * lg + M12 * lb).max(0.0);
                        let b20 = (M20 * lr + M21 * lg + M22 * lb).max(0.0);
                        pq_from_linear(lut, r20)
                            | (pq_from_linear(lut, g20) << 10)
                            | (pq_from_linear(lut, b20) << 20)
                            | (3 << 30)
                    };
                    // SAFETY: `x < w` and `pitch >= 4 * w`.
                    unsafe { out.add(4 * x).cast::<u32>().write_unaligned(v) };
                }
            }
            Texel::Rgba8 | Texel::Bgra8 => {
                let bgra = texel == Texel::Bgra8;
                for (x, &[lr, lg, lb]) in row.iter().enumerate() {
                    let [r, g, b] = if lr <= 0.0 && lg <= 0.0 && lb <= 0.0 {
                        [0, 0, 0]
                    } else {
                        let d = bayer(x, y) * 0.75;
                        let q = |c: f32| (srgb_from_linear(srgb, c) * 255.0 + d).round().clamp(0.0, 255.0) as u8;
                        [q(lr), q(lg), q(lb)]
                    };
                    let px = if bgra { [b, g, r, 255] } else { [r, g, b, 255] };
                    // SAFETY: `x < w` and `pitch >= 4 * w`.
                    unsafe { out.add(4 * x).cast::<[u8; 4]>().write_unaligned(px) };
                }
            }
            Texel::Rgb10a2 => {
                for (x, &[lr, lg, lb]) in row.iter().enumerate() {
                    let v = if lr <= 0.0 && lg <= 0.0 && lb <= 0.0 {
                        3u32 << 30
                    } else {
                        let q = |c: f32| (srgb_from_linear(srgb, c) * 1023.0).round().clamp(0.0, 1023.0) as u32;
                        q(lr) | (q(lg) << 10) | (q(lb) << 20) | (3 << 30)
                    };
                    // SAFETY: `x < w` and `pitch >= 4 * w`.
                    unsafe { out.add(4 * x).cast::<u32>().write_unaligned(v) };
                }
            }
            Texel::Rgba16f => {
                for (x, &[lr, lg, lb]) in row.iter().enumerate() {
                    let v = [half(lr.max(0.0)), half(lg.max(0.0)), half(lb.max(0.0)), half(1.0)];
                    // SAFETY: `x < w` and `pitch >= 8 * w`.
                    unsafe { out.add(8 * x).cast::<[u16; 4]>().write_unaligned(v) };
                }
            }
        }
    }
}

// ============================================================================
// Math & Color Helpers (Linear Light)
// ============================================================================

#[inline]
fn sd_circle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> f32 {
    (x - cx).hypot(y - cy) - r
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn ease_out_cubic(x: f32) -> f32 {
    let u = 1.0 - x.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// Signed angular difference wrapped to `[-PI, PI]`.
#[inline]
fn angle_diff(a: f32, b: f32) -> f32 {
    let mut d = (a - b + PI) % TAU;
    if d < 0.0 {
        d += TAU;
    }
    d - PI
}

#[inline]
fn blend_lin(dst: [f32; 3], src: [f32; 3], alpha: f32) -> [f32; 3] {
    let a = alpha.clamp(0.0, 1.0);
    if a <= 0.0 {
        return dst;
    }
    [
        dst[0] * (1.0 - a) + src[0] * a,
        dst[1] * (1.0 - a) + src[1] * a,
        dst[2] * (1.0 - a) + src[2] * a,
    ]
}

#[inline]
fn add_lin(dst: [f32; 3], src: [f32; 3], weight: f32) -> [f32; 3] {
    if weight <= 0.0001 {
        return dst;
    }
    [dst[0] + src[0] * weight, dst[1] + src[1] * weight, dst[2] + src[2] * weight]
}

fn format_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

// ============================================================================
// Studio-Grade Event Horizon Boot Renderer (Linear Light)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn render_widget_linear(
    pixels: &mut Vec<[f32; 3]>,
    w: u32,
    h: u32,
    scale: f32,
    t: f32,
    ready_t: Option<f32>,
    phase: u8,
    made: u64,
    total: u64,
    display_frac: f32,
    fade: f32,
) {
    let count = (w as usize) * (h as usize);
    pixels.clear();
    pixels.resize(count, [0.0, 0.0, 0.0]);
    if fade <= 0.001 {
        return;
    }

    let wf = w as f32;
    let cx = wf * 0.5;

    // Choreographed cinematic entrance (first ~1.1 s).
    let intro_silver = ease_out_cubic((t / 0.65).clamp(0.0, 1.0));
    let intro_ruby = ease_out_cubic(((t - 0.14) / 0.85).clamp(0.0, 1.0));
    let intro_ui = ease_out_cubic(((t - 0.35) / 0.65).clamp(0.0, 1.0));
    let ui_settle = (1.0 - intro_ui) * 5.0 * scale;

    // ------------------------------------------------------------------------
    // 1. Upright Event Horizon Emblem — Living Light, Depth & Caustic Arc
    // ------------------------------------------------------------------------
    let logo_cy = 122.0 * scale;
    let logo_size = 188.0 * scale; // maps 160x160 SVG coordinate space
    let svg_per_px = 160.0 / logo_size;
    let aa = svg_per_px * 0.82;

    // Exact circle parameters solved from `docs/assets/logo.svg` (upright!).
    const RUBY_OUT: (f32, f32, f32) = (80.406_18, 79.775_055, 51.0);
    const RUBY_IN1: (f32, f32, f32) = (69.179_924, 80.554_84, 55.0);
    const RUBY_IN2: (f32, f32, f32) = (74.025_67, 86.602_07, 50.0);
    const SILV_OUT: (f32, f32, f32) = (79.461_54, 80.307_69, 50.0);
    const SILV_IN: (f32, f32, f32) = (75.179_16, 84.037_5, 47.0);

    // Calm harmonic breathing + orbital accretion light angles.
    let breath = 0.5 + 0.5 * (t * 1.15 - PI * 0.5).sin();
    // Primary specular light gliding smoothly around the perimeter (~5.6 s period).
    let sweep_ang = (t * (TAU / 5.6)) % TAU;
    // Whisper-fine outer gravitational caustic arc (~7.2 s period, counter-drifting slowly).
    let caustic_ang = (t * (TAU / 7.2) + 0.9) % TAU;
    // Brief celebratory luminance swell when compilation hits 100%.
    let ready_flash = ready_t.map_or(0.0, |rt| {
        let up = smoothstep(0.0, 0.14, rt);
        let down = 1.0 - smoothstep(0.14, 0.85, rt);
        up * down
    });

    // Linear-light palette (BT.709 linear, calibrated for both OLED SDR & HDR10).
    const DEEP_GARNET: [f32; 3] = [0.28, 0.014, 0.018];
    const RUBY_CORE: [f32; 3] = [0.88, 0.056, 0.058];
    const EMBER_SPEC: [f32; 3] = [1.18, 0.34, 0.24];
    const SILVER_BASE: [f32; 3] = [0.76, 0.78, 0.82];
    const SILVER_GLINT: [f32; 3] = [1.32, 1.32, 1.36];

    let logo_half = (logo_size * 0.50).ceil() as i32;
    let lx0 = ((cx as i32) - logo_half).max(0) as u32;
    let lx1 = ((cx as i32) + logo_half).min(w as i32) as u32;
    let ly0 = ((logo_cy as i32) - logo_half).max(0) as u32;
    let ly1 = ((logo_cy as i32) + logo_half).min(h as i32) as u32;

    for y in ly0..ly1 {
        let dy_svg = ((y as f32 + 0.5) - logo_cy) * svg_per_px;
        let sy = 80.0 + dy_svg;
        let row = (y as usize) * (w as usize);
        for x in lx0..lx1 {
            let dx_svg = ((x as f32 + 0.5) - cx) * svg_per_px;
            let r_center = dx_svg.hypot(dy_svg);
            if r_center > 78.5 {
                continue;
            }
            let sx = 80.0 + dx_svg;
            let ang = dy_svg.atan2(dx_svg); // [-PI, PI]

            // Directional light wave gliding around the upright eclipse.
            let d_sweep = angle_diff(ang, sweep_ang);
            let light_wave = (-d_sweep * d_sweep / 0.52).exp(); // crisp, smooth specular lobe
            let broad_wave = 0.5 + 0.5 * d_sweep.cos();

            let mut col = [0.0f32; 3];

            // (a) Silky linear-light asymmetric eclipse corona (fades to exact 0 by r=78).
            if r_center > 45.0 {
                let ring_d = (r_center - 51.0).max(0.0);
                let outer_zero = 1.0 - smoothstep(63.0, 78.0, r_center);
                let inner_clip = smoothstep(46.5, 51.5, r_center);
                // Bias glow naturally toward the ruby crescent side (top-right: -35 deg).
                let d_crescent = angle_diff(ang, -0.58);
                let side_bias = 0.28 + 0.72 * (0.5 + 0.5 * d_crescent.cos()).powf(1.4);
                let halo_falloff = (-ring_d * ring_d / 125.0).exp();
                let halo_strength =
                    halo_falloff * outer_zero * inner_clip * side_bias * (0.042 + 0.022 * breath + 0.032 * light_wave + 0.035 * ready_flash) * intro_ruby * fade;
                if halo_strength > 0.0002 {
                    let violet_mix = smoothstep(3.0, 20.0, ring_d);
                    let halo_col = [
                        0.92 * (1.0 - violet_mix) + 0.36 * violet_mix,
                        0.06 * (1.0 - violet_mix) + 0.04 * violet_mix,
                        0.08 * (1.0 - violet_mix) + 0.58 * violet_mix,
                    ];
                    col = add_lin(col, halo_col, halo_strength);
                }

                // (b) Ultra-fine outer gravitational caustic arc (hairline at r=59.5).
                let d_orbit = (r_center - 59.5).abs();
                if d_orbit < 2.2 {
                    let d_caustic = angle_diff(ang, caustic_ang);
                    let arc_env = (-d_caustic * d_caustic / 0.24).exp();
                    let line_cov = 1.0 - smoothstep(0.32, 1.15, d_orbit);
                    let caustic_amp = arc_env * line_cov * (0.34 + 0.14 * breath + 0.25 * ready_flash) * intro_ui * fade;
                    if caustic_amp > 0.0005 {
                        // Subtle ruby-to-cool-silver transition along the hairline arc.
                        let cool = smoothstep(-0.7, 0.7, d_caustic);
                        let arc_col = [
                            0.95 * (1.0 - cool) + 0.78 * cool,
                            0.18 * (1.0 - cool) + 0.76 * cool,
                            0.24 * (1.0 - cool) + 0.90 * cool,
                        ];
                        col = add_lin(col, arc_col, caustic_amp);
                    }
                }
            }

            // (c) Upright ruby crescent with dimensional radial & orbital shading.
            let d_ro = sd_circle(sx, sy, RUBY_OUT.0, RUBY_OUT.1, RUBY_OUT.2);
            let d_ri1 = sd_circle(sx, sy, RUBY_IN1.0, RUBY_IN1.1, RUBY_IN1.2);
            let d_ri2 = sd_circle(sx, sy, RUBY_IN2.0, RUBY_IN2.1, RUBY_IN2.2);
            let d_ruby = d_ro.max(-(d_ri1.max(d_ri2)));
            let cov_ruby = 1.0 - smoothstep(-aa, aa, d_ruby);
            if cov_ruby > 0.0 && intro_ruby > 0.001 {
                // Entrance wipe gracefully reveals the crescent from its outer limb inward.
                let d_crest = angle_diff(ang, -0.58).abs();
                let reveal = smoothstep(0.0, 0.45, intro_ruby * 1.45 - d_crest * 0.22);
                // Subtle radial gradient: deeper garnet near the inner shadow, luminous ruby at the outer horizon.
                let rim_factor = smoothstep(-7.0, 0.0, d_ro);
                let base_mix = (0.35 + 0.50 * rim_factor + 0.15 * broad_wave).clamp(0.0, 1.0);
                let mut ruby_col = [
                    DEEP_GARNET[0] + (RUBY_CORE[0] - DEEP_GARNET[0]) * base_mix,
                    DEEP_GARNET[1] + (RUBY_CORE[1] - DEEP_GARNET[1]) * base_mix,
                    DEEP_GARNET[2] + (RUBY_CORE[2] - DEEP_GARNET[2]) * base_mix,
                ];
                // Orbiting specular highlight gliding across the crescent surface.
                let spec = light_wave * (0.28 + 0.34 * rim_factor) + ready_flash * 0.42;
                ruby_col = blend_lin(ruby_col, EMBER_SPEC, spec.clamp(0.0, 0.72));
                let a = cov_ruby * reveal * fade;
                col = blend_lin(col, ruby_col, a);
            }

            // (d) Upright fine silver horizon rim with gliding cool-white specular glint.
            let d_so = sd_circle(sx, sy, SILV_OUT.0, SILV_OUT.1, SILV_OUT.2);
            let d_si = sd_circle(sx, sy, SILV_IN.0, SILV_IN.1, SILV_IN.2);
            let d_silv = d_si.max(-d_so);
            let cov_silv = 1.0 - smoothstep(-aa, aa, d_silv);
            if cov_silv > 0.0 && intro_silver > 0.001 {
                let d_arc = angle_diff(ang, 2.35).abs();
                let reveal = smoothstep(0.0, 0.4, intro_silver * 1.4 - d_arc * 0.3);
                let glint = (light_wave * 0.85 + ready_flash * 0.65).clamp(0.0, 1.0);
                let silv_col = blend_lin(SILVER_BASE, SILVER_GLINT, glint);
                col = blend_lin(col, silv_col, cov_silv * reveal * fade);
            }

            pixels[row + x as usize] = col;
        }
    }

    // ------------------------------------------------------------------------
    // 2. Stacked Brand Lockup
    // ------------------------------------------------------------------------
    let bar_ui_alpha = intro_ui * fade;
    if bar_ui_alpha > 0.01 {
        let title = "MYTHICAL - LARP";
        let subtitle = "FORMERLY LARP-LINUX";
        let title_h = (13.0 * scale).clamp(9.5, 32.0);
        let sub_h = (8.4 * scale).clamp(6.5, 20.0);
        let title_w = measure_vec_text(title, title_h, 0.34);
        let sub_w = measure_vec_text(subtitle, sub_h, 0.30);
        draw_vec_text(
            pixels,
            w,
            h,
            cx - title_w * 0.5,
            224.0 * scale + ui_settle,
            title_h,
            0.34,
            title,
            [0.80, 0.81, 0.85],
            bar_ui_alpha,
        );
        draw_vec_text(
            pixels,
            w,
            h,
            cx - sub_w * 0.5,
            246.0 * scale + ui_settle,
            sub_h,
            0.30,
            subtitle,
            [0.22, 0.23, 0.27],
            bar_ui_alpha,
        );
    }

    // ------------------------------------------------------------------------
    // 3. Architectural Hairline Progress Rail
    // ------------------------------------------------------------------------
    let bar_w = (368.0 * scale).min(wf - 36.0 * scale).max(120.0);
    let bar_h = (2.6 * scale).max(2.0);
    let bar_r = bar_h * 0.5;
    let bar_x0 = cx - bar_w * 0.5;
    let bar_x1 = cx + bar_w * 0.5;
    let bar_cy = 296.0 * scale + ui_settle;

    // Smooth cross-fade when entering `Ready`: bar completes to 100%, flashes
    // subtly, then settles to a calm dim hairline while the prompt eases in.
    let ready_settle = ready_t.map_or(0.0, |rt| smoothstep(0.22, 0.85, rt));

    let indeterminate = phase == PHASE_COMPILING && total == 0;
    let (fill_a, fill_b) = if indeterminate {
        let cycle = (t * 0.58) % 1.0;
        let eased = cycle * cycle * (3.0 - 2.0 * cycle);
        let head = eased * 1.32;
        let tail = (head - 0.32).max(0.0);
        (tail.min(1.0), head.min(1.0))
    } else if phase == PHASE_COMPILING {
        (0.0, display_frac.clamp(0.0, 1.0))
    } else {
        (0.0, 1.0)
    };

    // Traveling liquid-specular sheen gliding along the filled rail (~2.4 s).
    let sheen_pos = ((t * 0.42) % 1.35) - 0.18;
    let fill_px_a = bar_x0 + fill_a * bar_w;
    let fill_px_b = bar_x0 + fill_b * bar_w;
    let fill_intensity = 1.0 - 0.58 * ready_settle;

    let glow_pad = (10.0 * scale).ceil() as i32;
    let bx0 = (bar_x0.floor() as i32 - glow_pad).max(0) as u32;
    let bx1 = (bar_x1.ceil() as i32 + glow_pad).min(w as i32) as u32;
    let by0 = ((bar_cy - bar_r).floor() as i32 - glow_pad).max(0) as u32;
    let by1 = ((bar_cy + bar_r).ceil() as i32 + glow_pad).min(h as i32) as u32;

    for y in by0..by1 {
        let py = y as f32 + 0.5;
        let dy = (py - bar_cy).abs();
        let row = (y as usize) * (w as usize);
        for x in bx0..bx1 {
            let px = x as f32 + 0.5;
            let qx = px.clamp(bar_x0 + bar_r, bar_x1 - bar_r);
            let d_track = (px - qx).hypot(py - bar_cy) - bar_r;
            let cov_track = 1.0 - smoothstep(-0.65, 0.65, d_track);

            let mut col = pixels[row + x as usize];

            // Soft ambient crimson reflection directly beneath the filled rail.
            if fill_b > fill_a + 0.002 && bar_ui_alpha > 0.001 {
                let gx = px.clamp(fill_px_a, fill_px_b);
                let gdist = (px - gx).hypot(dy);
                if gdist < 9.5 * scale {
                    let g = (-gdist * gdist / (14.0 * scale * scale)).exp()
                        * 0.045
                        * fill_intensity
                        * (1.0 + 0.9 * ready_flash)
                        * bar_ui_alpha;
                    col = add_lin(col, [0.92, 0.055, 0.065], g);
                }
            }

            if cov_track > 0.0 && bar_ui_alpha > 0.001 {
                // Dark obsidian rail.
                let track = [0.014, 0.014, 0.018];
                col = blend_lin(col, track, cov_track * bar_ui_alpha);

                if fill_b > fill_a + 0.001 && px >= fill_px_a - 1.0 && px <= fill_px_b + 1.0 {
                    let cov_l = smoothstep(fill_px_a - 0.75, fill_px_a + 0.75, px);
                    let cov_r = 1.0 - smoothstep(fill_px_b - 0.75, fill_px_b + 0.75, px);
                    let cov_fill = cov_track * cov_l * cov_r;
                    if cov_fill > 0.0 {
                        let u_bar = ((px - bar_x0) / bar_w).clamp(0.0, 1.0);
                        let u_fill = ((px - fill_px_a) / (fill_px_b - fill_px_a).max(1.0)).clamp(0.0, 1.0);
                        // Smooth traveling specular wave along the bar.
                        let d_sh = u_bar - sheen_pos;
                        let sheen = if phase == PHASE_COMPILING {
                            (-d_sh * d_sh / 0.014).exp() * 0.48
                        } else {
                            ready_flash * 0.65
                        };
                        let mut fill_col = [
                            (0.42 + 0.48 * u_fill) * fill_intensity,
                            (0.022 + 0.038 * u_fill) * fill_intensity,
                            (0.026 + 0.036 * u_fill) * fill_intensity,
                        ];
                        fill_col = blend_lin(fill_col, EMBER_SPEC, sheen.clamp(0.0, 0.75));
                        col = blend_lin(col, fill_col, cov_fill * bar_ui_alpha);
                    }
                }
            }

            pixels[row + x as usize] = col;
        }
    }

    // ------------------------------------------------------------------------
    // 4. Precision Tracked Geometric Vector Typography
    // ------------------------------------------------------------------------
    let cap_h = (10.5 * scale).clamp(8.0, 26.0);
    let text_y = 316.0 * scale + ui_settle;
    let tracking = 0.26; // crisp architectural small-caps tracking

    // Cross-fade compiling status out as ready prompt fades in cleanly.
    let compiling_alpha = if phase == PHASE_COMPILING {
        bar_ui_alpha
    } else {
        bar_ui_alpha * (1.0 - ready_settle)
    };
    let ready_alpha = if phase == PHASE_COMPILING {
        0.0
    } else {
        bar_ui_alpha * ready_settle
    };

    if compiling_alpha > 0.01 {
        let label_col = [0.24, 0.25, 0.29];
        let count_col = [0.68, 0.69, 0.74];
        if total > 0 {
            // Never display 100% during compilation (including the quiet gate),
            // matching the retained card and design §5.1.
            let pct = ((made.saturating_mul(100)) / total).min(99);
            let counts = format!("{} / {} · {pct}%", format_commas(made), format_commas(total));
            // Left-aligned label + right-aligned counter locked to the exact rail width.
            draw_vec_text(pixels, w, h, bar_x0, text_y, cap_h, tracking, "COMPILING PIPELINES", label_col, compiling_alpha);
            let counts_w = measure_vec_text(&counts, cap_h, tracking);
            draw_vec_text(
                pixels,
                w,
                h,
                (bar_x1 - counts_w).max(bar_x0),
                text_y,
                cap_h,
                tracking,
                &counts,
                count_col,
                compiling_alpha,
            );
        } else {
            let msg = "PREPARING SHADERS";
            let msg_w = measure_vec_text(msg, cap_h, tracking);
            let pulse = 0.72 + 0.28 * breath;
            draw_vec_text(
                pixels,
                w,
                h,
                cx - msg_w * 0.5,
                text_y,
                cap_h,
                tracking,
                msg,
                [0.42 * pulse, 0.44 * pulse, 0.48 * pulse],
                compiling_alpha,
            );
        }
    }

    if ready_alpha > 0.01 {
        let msg = "PRESS ANY BUTTON TO CONTINUE";
        let msg_w = measure_vec_text(msg, cap_h, tracking + 0.04);
        let pulse = 0.58 + 0.42 * (0.5 + 0.5 * (t * 1.9).sin());
        let col = [0.78 * pulse, 0.79 * pulse, 0.84 * pulse];
        draw_vec_text(pixels, w, h, cx - msg_w * 0.5, text_y, cap_h, tracking + 0.04, msg, col, ready_alpha);
    }
}

// ============================================================================
// Analytical SDF Geometric Vector Micro-Font (Zero Pixelation at Any Scale)
// ============================================================================

#[derive(Clone, Copy)]
enum Stroke {
    /// Line segment from `(x0, y0)` to `(x1, y1)` in normalized `[0..w] x [0..1]` space.
    Seg(f32, f32, f32, f32),
    /// Circular/elliptical arc centered at `(cx, cy)` with radii `(rx, ry)` from
    /// angle `a0` to `a1` (radians, standard screen coords: 0=+x, PI/2=+y, sweeping CCW/CW from a0->a1).
    Arc(f32, f32, f32, f32, f32, f32),
    /// Filled circular dot at `(cx, cy)` with radius `r`.
    Dot(f32, f32, f32),
}

struct VecGlyph {
    width: f32,
    strokes: &'static [Stroke],
}

#[inline]
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-6 { ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0) } else { 0.0 };
    (pax - bax * h).hypot(pay - bay * h)
}

/// Distance to an elliptical arc sampled analytically (exact for circular arcs,
/// near-exact for mild aspect ratios like `O`/`0`/`C`).
#[inline]
fn sd_arc(px: f32, py: f32, cx: f32, cy: f32, rx: f32, ry: f32, a0: f32, a1: f32) -> f32 {
    let nx = (px - cx) / rx;
    let ny = (py - cy) / ry;
    let mut ang = ny.atan2(nx);
    // Normalize `ang` into `[a0, a0 + TAU)` to test containment in `[a0, a1]`.
    while ang < a0 {
        ang += TAU;
    }
    while ang >= a0 + TAU {
        ang -= TAU;
    }
    let clamped = if ang <= a1 {
        ang
    } else {
        // Snap to closer endpoint.
        let d0 = angle_diff(ang, a0).abs();
        let d1 = angle_diff(ang, a1).abs();
        if d0 < d1 { a0 } else { a1 }
    };
    let qx = cx + rx * clamped.cos();
    let qy = cy + ry * clamped.sin();
    (px - qx).hypot(py - qy)
}

fn glyph_def(c: char) -> VecGlyph {
    use Stroke::{Arc, Dot, Seg};
    const HPI: f32 = PI * 0.5;
    match c.to_ascii_uppercase() {
        ' ' => VecGlyph { width: 0.44, strokes: &[] },
        '·' => VecGlyph { width: 0.24, strokes: &[Dot(0.12, 0.50, 0.065)] },
        '.' => VecGlyph { width: 0.20, strokes: &[Dot(0.10, 0.94, 0.065)] },
        ',' => VecGlyph { width: 0.24, strokes: &[Seg(0.13, 0.90, 0.07, 1.08)] },
        ':' => VecGlyph { width: 0.22, strokes: &[Dot(0.11, 0.34, 0.06), Dot(0.11, 0.84, 0.06)] },
        '-' => VecGlyph { width: 0.46, strokes: &[Seg(0.06, 0.52, 0.40, 0.52)] },
        '/' => VecGlyph { width: 0.48, strokes: &[Seg(0.08, 1.00, 0.40, 0.00)] },
        '(' => VecGlyph { width: 0.34, strokes: &[Arc(0.36, 0.50, 0.26, 0.54, PI * 0.65, PI * 1.35)] },
        ')' => VecGlyph { width: 0.34, strokes: &[Arc(-0.02, 0.50, 0.26, 0.54, -PI * 0.35, PI * 0.35)] },
        '%' => VecGlyph {
            width: 0.78,
            strokes: &[
                Seg(0.14, 0.98, 0.64, 0.02),
                Arc(0.18, 0.20, 0.14, 0.16, 0.0, TAU),
                Arc(0.60, 0.80, 0.14, 0.16, 0.0, TAU),
            ],
        },
        '0' => VecGlyph {
            width: 0.62,
            strokes: &[
                Seg(0.06, 0.30, 0.06, 0.70),
                Seg(0.56, 0.30, 0.56, 0.70),
                Arc(0.31, 0.30, 0.25, 0.28, PI, TAU),
                Arc(0.31, 0.70, 0.25, 0.28, 0.0, PI),
            ],
        },
        '1' => VecGlyph { width: 0.42, strokes: &[Seg(0.24, 0.02, 0.24, 0.98), Seg(0.08, 0.18, 0.24, 0.02)] },
        '2' => VecGlyph {
            width: 0.58,
            strokes: &[
                Arc(0.29, 0.27, 0.24, 0.25, PI * 1.08, TAU + 0.22),
                Seg(0.52, 0.33, 0.06, 0.98),
                Seg(0.06, 0.98, 0.54, 0.98),
            ],
        },
        '3' => VecGlyph {
            width: 0.58,
            strokes: &[
                Arc(0.28, 0.26, 0.24, 0.24, PI * 1.12, TAU + HPI),
                Arc(0.28, 0.74, 0.25, 0.24, -HPI, PI * 0.88),
            ],
        },
        '4' => VecGlyph {
            width: 0.62,
            strokes: &[
                Seg(0.44, 0.98, 0.44, 0.02),
                Seg(0.44, 0.02, 0.04, 0.68),
                Seg(0.04, 0.68, 0.58, 0.68),
            ],
        },
        '5' => VecGlyph {
            width: 0.58,
            strokes: &[
                Seg(0.50, 0.02, 0.10, 0.02),
                Seg(0.10, 0.02, 0.08, 0.46),
                Arc(0.28, 0.70, 0.25, 0.28, -PI * 0.75, PI * 0.88),
            ],
        },
        '6' => VecGlyph {
            width: 0.60,
            strokes: &[
                Arc(0.30, 0.68, 0.25, 0.30, 0.0, TAU),
                Seg(0.05, 0.68, 0.05, 0.34),
                Arc(0.31, 0.34, 0.26, 0.32, PI, PI * 1.82),
            ],
        },
        '7' => VecGlyph { width: 0.56, strokes: &[Seg(0.04, 0.02, 0.52, 0.02), Seg(0.52, 0.02, 0.18, 0.98)] },
        '8' => VecGlyph {
            width: 0.60,
            strokes: &[
                Arc(0.30, 0.25, 0.22, 0.23, 0.0, TAU),
                Arc(0.30, 0.73, 0.25, 0.25, 0.0, TAU),
            ],
        },
        '9' => VecGlyph {
            width: 0.60,
            strokes: &[
                Arc(0.30, 0.32, 0.25, 0.30, 0.0, TAU),
                Seg(0.55, 0.32, 0.55, 0.66),
                Arc(0.29, 0.66, 0.26, 0.32, 0.0, PI * 0.82),
            ],
        },
        'A' => VecGlyph {
            width: 0.68,
            strokes: &[
                Seg(0.04, 0.98, 0.34, 0.02),
                Seg(0.34, 0.02, 0.64, 0.98),
                Seg(0.15, 0.66, 0.53, 0.66),
            ],
        },
        'B' => VecGlyph {
            width: 0.60,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.32, 0.02),
                Seg(0.06, 0.49, 0.34, 0.49),
                Seg(0.06, 0.98, 0.34, 0.98),
                Arc(0.32, 0.255, 0.22, 0.235, -HPI, HPI),
                Arc(0.34, 0.735, 0.23, 0.245, -HPI, HPI),
            ],
        },
        'C' => VecGlyph {
            width: 0.64,
            strokes: &[Arc(0.36, 0.50, 0.31, 0.48, PI * 0.25, PI * 1.75)],
        },
        'D' => VecGlyph {
            width: 0.66,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.26, 0.02),
                Seg(0.06, 0.98, 0.26, 0.98),
                Arc(0.26, 0.50, 0.36, 0.48, -HPI, HPI),
            ],
        },
        'E' => VecGlyph {
            width: 0.56,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.52, 0.02),
                Seg(0.06, 0.49, 0.46, 0.49),
                Seg(0.06, 0.98, 0.52, 0.98),
            ],
        },
        'F' => VecGlyph {
            width: 0.54,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.50, 0.02),
                Seg(0.06, 0.49, 0.44, 0.49),
            ],
        },
        'G' => VecGlyph {
            width: 0.68,
            strokes: &[
                Arc(0.37, 0.50, 0.32, 0.48, PI * 0.14, PI * 1.78),
                Seg(0.66, 0.72, 0.66, 0.54),
                Seg(0.38, 0.54, 0.66, 0.54),
            ],
        },
        'H' => VecGlyph {
            width: 0.64,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.58, 0.02, 0.58, 0.98),
                Seg(0.06, 0.49, 0.58, 0.49),
            ],
        },
        'I' => VecGlyph { width: 0.20, strokes: &[Seg(0.10, 0.02, 0.10, 0.98)] },
        'J' => VecGlyph {
            width: 0.50,
            strokes: &[
                Seg(0.44, 0.02, 0.44, 0.72),
                Arc(0.24, 0.72, 0.20, 0.26, 0.0, PI * 0.92),
            ],
        },
        'K' => VecGlyph {
            width: 0.62,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.56, 0.02, 0.06, 0.54),
                Seg(0.24, 0.38, 0.58, 0.98),
            ],
        },
        'L' => VecGlyph {
            width: 0.52,
            strokes: &[Seg(0.06, 0.02, 0.06, 0.98), Seg(0.06, 0.98, 0.48, 0.98)],
        },
        'M' => VecGlyph {
            width: 0.78,
            strokes: &[
                Seg(0.06, 0.98, 0.06, 0.02),
                Seg(0.06, 0.02, 0.39, 0.64),
                Seg(0.39, 0.64, 0.72, 0.02),
                Seg(0.72, 0.02, 0.72, 0.98),
            ],
        },
        'N' => VecGlyph {
            width: 0.66,
            strokes: &[
                Seg(0.06, 0.98, 0.06, 0.02),
                Seg(0.06, 0.02, 0.60, 0.98),
                Seg(0.60, 0.98, 0.60, 0.02),
            ],
        },
        'O' => VecGlyph { width: 0.72, strokes: &[Arc(0.36, 0.50, 0.32, 0.48, 0.0, TAU)] },
        'P' => VecGlyph {
            width: 0.58,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.32, 0.02),
                Seg(0.06, 0.54, 0.32, 0.54),
                Arc(0.32, 0.28, 0.23, 0.26, -HPI, HPI),
            ],
        },
        'Q' => VecGlyph {
            width: 0.72,
            strokes: &[
                Arc(0.36, 0.50, 0.32, 0.48, 0.0, TAU),
                Seg(0.46, 0.74, 0.68, 1.02),
            ],
        },
        'R' => VecGlyph {
            width: 0.60,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.32, 0.02),
                Seg(0.06, 0.54, 0.32, 0.54),
                Arc(0.32, 0.28, 0.23, 0.26, -HPI, HPI),
                Seg(0.35, 0.54, 0.56, 0.98),
            ],
        },
        'S' => VecGlyph {
            width: 0.58,
            strokes: &[
                Arc(0.29, 0.26, 0.23, 0.24, PI * 0.5, PI * 1.85),
                Arc(0.29, 0.74, 0.24, 0.24, -HPI, PI * 0.85),
            ],
        },
        'T' => VecGlyph {
            width: 0.60,
            strokes: &[Seg(0.02, 0.02, 0.58, 0.02), Seg(0.30, 0.02, 0.30, 0.98)],
        },
        'U' => VecGlyph {
            width: 0.64,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.64),
                Seg(0.58, 0.02, 0.58, 0.64),
                Arc(0.32, 0.64, 0.26, 0.34, 0.0, PI),
            ],
        },
        'V' => VecGlyph {
            width: 0.64,
            strokes: &[Seg(0.04, 0.02, 0.32, 0.98), Seg(0.32, 0.98, 0.60, 0.02)],
        },
        'W' => VecGlyph {
            width: 0.88,
            strokes: &[
                Seg(0.04, 0.02, 0.22, 0.98),
                Seg(0.22, 0.98, 0.44, 0.28),
                Seg(0.44, 0.28, 0.66, 0.98),
                Seg(0.66, 0.98, 0.84, 0.02),
            ],
        },
        'X' => VecGlyph {
            width: 0.60,
            strokes: &[Seg(0.04, 0.02, 0.56, 0.98), Seg(0.56, 0.02, 0.04, 0.98)],
        },
        'Y' => VecGlyph {
            width: 0.60,
            strokes: &[
                Seg(0.04, 0.02, 0.30, 0.50),
                Seg(0.56, 0.02, 0.30, 0.50),
                Seg(0.30, 0.50, 0.30, 0.98),
            ],
        },
        'Z' => VecGlyph {
            width: 0.58,
            strokes: &[
                Seg(0.04, 0.02, 0.54, 0.02),
                Seg(0.54, 0.02, 0.04, 0.98),
                Seg(0.04, 0.98, 0.54, 0.98),
            ],
        },
        _ => VecGlyph { width: 0.40, strokes: &[] },
    }
}

fn measure_vec_text(text: &str, cap_h: f32, tracking: f32) -> f32 {
    let mut x = 0.0f32;
    let mut first = true;
    for ch in text.chars() {
        if !first {
            x += tracking * cap_h;
        }
        first = false;
        x += glyph_def(ch).width * cap_h;
    }
    x
}

#[allow(clippy::too_many_arguments)]
fn draw_vec_text(
    pixels: &mut [[f32; 3]],
    width: u32,
    height: u32,
    start_x: f32,
    top_y: f32,
    cap_h: f32,
    tracking: f32,
    text: &str,
    colour: [f32; 3],
    alpha: f32,
) {
    if alpha <= 0.002 {
        return;
    }
    // Thin, clean geometric stroke (~1.25px at 1080p) with exact 1px AA ramp.
    let stroke_r = (0.062 * cap_h).max(0.58);
    let aa = 0.72f32;
    let pad = (stroke_r + aa + 1.5).ceil() as i32;

    let mut cursor = start_x;
    for ch in text.chars() {
        let g = glyph_def(ch);
        let gw = g.width * cap_h;
        if !g.strokes.is_empty() {
            let x0 = (cursor.floor() as i32 - pad).clamp(0, width as i32) as u32;
            let x1 = ((cursor + gw).ceil() as i32 + pad).clamp(0, width as i32) as u32;
            let y0 = (top_y.floor() as i32 - pad).clamp(0, height as i32) as u32;
            let y1 = ((top_y + cap_h * 1.1).ceil() as i32 + pad).clamp(0, height as i32) as u32;
            let inv_h = 1.0 / cap_h;

            for y in y0..y1 {
                let ny = ((y as f32 + 0.5) - top_y) * inv_h;
                let row = (y as usize) * (width as usize);
                for x in x0..x1 {
                    let nx = ((x as f32 + 0.5) - cursor) * inv_h;
                    let mut d = f32::MAX;
                    for &st in g.strokes {
                        let ds = match st {
                            Stroke::Seg(ax, ay, bx, by) => sd_segment(nx, ny, ax, ay, bx, by) * cap_h - stroke_r,
                            Stroke::Arc(cx, cy, rx, ry, a0, a1) => sd_arc(nx, ny, cx, cy, rx, ry, a0, a1) * cap_h - stroke_r,
                            Stroke::Dot(cx, cy, r) => (nx - cx).hypot(ny - cy) * cap_h - r * cap_h,
                        };
                        if ds < d {
                            d = ds;
                        }
                    }
                    let cov = 1.0 - smoothstep(-aa, aa, d);
                    if cov > 0.002 {
                        pixels[row + x as usize] = blend_lin(pixels[row + x as usize], colour, cov * alpha);
                    }
                }
            }
        }
        cursor += gw + tracking * cap_h;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static BOOT_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn boot_stage_sequence_includes_finishing_and_preparing_graphics() {
        assert_eq!(boot_stage_label(PHASE_COMPILING, 0, 0), "Preparing graphics");
        assert_eq!(boot_stage_label(PHASE_COMPILING, 10, 100), "Building pipelines");
        assert_eq!(boot_stage_label(PHASE_COMPILING, 100, 100), "Finishing");
        assert_eq!(boot_stage_label(PHASE_READY, 100, 100), "Ready");
    }

    #[test]
    fn retained_tick_switches_renderer_instead_of_exiting_worker_when_unready() {
        let mut st = RetainedState::new();
        // On a test host without compiled DXIL shaders, `retained_ready()` is false:
        // `publish_tick()` MUST return `SwitchRenderer` (never `Done`) so `boot_worker_loop`
        // stays alive and hands off cleanly to `LegacyState`.
        assert_eq!(st.publish_tick(), BootTick::SwitchRenderer);
    }

    #[test]
    fn dismiss_ends_boot_exclusivity_immediately() {
        let _guard = BOOT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = ENABLED.set(true);
        PHASE.store(PHASE_READY, Ordering::Release);
        ACTIVE.store(true, Ordering::Release);
        super::super::update_visible(super::super::VIS_BOOT, 0);

        assert!(!is_done());
        assert!(!check_dismissed());
        assert!(active());

        dismiss();

        assert!(is_done());
        assert!(check_dismissed());
        assert!(!active());
        assert!(!super::super::visible().boot());
    }

    #[test]
    fn legacy_publish_waits_for_authoritative_output_and_wakes_on_changes() {
        let _guard = BOOT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        LEGACY_OUTPUT_WH.store(0, Ordering::Release);
        LEGACY_OUTPUT_FMT.store(0, Ordering::Release);
        LEGACY_OUTPUT_HDR.store(0, Ordering::Release);
        PHASE.store(PHASE_READY, Ordering::Release);

        // Before Present supplies an authoritative swapchain format/size,
        // `LegacyState::publish_tick` MUST wait rather than guessing RGBA8 and parking.
        let mut st = LegacyState::new();
        assert!(matches!(st.publish_tick(), BootTick::Sleep(_)));

        let s0 = BOOT_WAKE_SEQ.load(Ordering::Acquire);
        update_legacy_output(1920, 1080, DXGI_FORMAT_B8G8R8A8_UNORM, 0);
        let s1 = BOOT_WAKE_SEQ.load(Ordering::Acquire);
        assert_ne!(s1, s0, "initial output publication must wake boot worker");

        // Steady-state identical Present parameters must NOT spuriously wake the worker.
        update_legacy_output(1920, 1080, DXGI_FORMAT_B8G8R8A8_UNORM, 0);
        assert_eq!(BOOT_WAKE_SEQ.load(Ordering::Acquire), s1);

        // Format-only change (e.g. SDR -> HDR10 PQ) MUST wake the parked worker.
        update_legacy_output(1920, 1080, DXGI_FORMAT_R10G10B10A2_UNORM, 1);
        let s2 = BOOT_WAKE_SEQ.load(Ordering::Acquire);
        assert_ne!(s2, s1, "format/HDR change must wake parked boot worker");

        // Resize MUST wake the parked worker.
        update_legacy_output(3840, 2160, DXGI_FORMAT_R10G10B10A2_UNORM, 1);
        assert_ne!(BOOT_WAKE_SEQ.load(Ordering::Acquire), s2, "resize must wake parked boot worker");
    }

    #[test]
    fn mid_frame_dismissal_falls_through_to_live_scene_instead_of_blank_clear() {
        let _guard = BOOT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = ENABLED.set(true);
        PHASE.store(PHASE_READY, Ordering::Release);
        ACTIVE.store(true, Ordering::Release);
        super::super::update_visible(super::super::VIS_BOOT, 0);

        // Presenter selects boot path while boot is active.
        assert!(!check_dismissed());
        assert_eq!(resolve_boot_fallback(false, true, false), BootFallbackAction::ClearCanvas);
        assert_eq!(resolve_boot_fallback(false, false, false), BootFallbackAction::LegacyFallback);
        assert_eq!(resolve_boot_fallback(false, true, true), BootFallbackAction::LegacyFallback);

        // Input thread calls `dismiss()` immediately after path selection and before `draw_boot`.
        dismiss();
        assert_eq!(
            resolve_boot_fallback(check_dismissed(), true, false),
            BootFallbackAction::RenderScene
        );
        assert_eq!(
            resolve_boot_fallback(check_dismissed(), false, true),
            BootFallbackAction::RenderScene
        );
    }

    #[test]
    fn worker_spawn_failure_fails_open_without_sticking_boot_exclusivity() {
        let _guard = BOOT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = ENABLED.set(true);
        PHASE.store(PHASE_COMPILING, Ordering::Release);
        ACTIVE.store(true, Ordering::Release);
        BOOT_WORKER_STARTED.store(true, Ordering::Release);
        super::super::update_visible(super::super::VIS_BOOT, 0);

        handle_worker_spawn_failure();

        assert!(is_done());
        assert!(check_dismissed());
        assert!(!active());
        assert!(!BOOT_WORKER_STARTED.load(Ordering::Acquire));
    }

    #[test]
    fn legacy_ready_fallback_at_t0_renders_visible_prompt_and_validates_output_key() {
        // Immediate fallback after readiness (elapsed == 0.0 s) MUST use a fully
        // settled entrance timestamp so `intro_ui == 1.0` and the Ready prompt
        // is brightly rendered before the worker parks at 0 Hz.
        let t = legacy_render_time(PHASE_READY, 0.0);
        assert!(t >= 1.1, "settled Ready timestamp must finish entrance animation: {t}");
        let (w, h) = (520u32, 400u32);
        let mut pixels = Vec::new();
        render_widget_linear(&mut pixels, w, h, 1.0, t, Some(1.0), PHASE_READY, 100, 100, 1.0, 1.0);
        // Ready prompt text sits below the progress bar (`y = 305..365` at 1.0 scale).
        let prompt_lit = pixels[(305 * w as usize)..(365 * w as usize)]
            .iter()
            .filter(|c| c[0] > 0.1 || c[1] > 0.1 || c[2] > 0.1)
            .count();
        assert!(prompt_lit > 100, "Ready prompt pixels must be visibly lit at t=0 fallback (got {prompt_lit})");

        // Complete output key validation rejects same-format HDR/texel and extent changes.
        let sdr10: LegacyOutputKey = (1920, 1080, DXGI_FORMAT_R10G10B10A2_UNORM.0, Texel::Rgb10a2, 0);
        let hdr10: LegacyOutputKey = (1920, 1080, DXGI_FORMAT_R10G10B10A2_UNORM.0, Texel::Pq10, 203.0f32.to_bits());
        let resized: LegacyOutputKey = (3840, 2160, DXGI_FORMAT_R10G10B10A2_UNORM.0, Texel::Pq10, 203.0f32.to_bits());
        assert!(legacy_output_matches(sdr10, sdr10));
        assert!(!legacy_output_matches(sdr10, hdr10));
        assert!(!legacy_output_matches(hdr10, resized));
    }

    #[test]
    fn legacy_peek_returns_contended_when_lock_is_held() {
        let _guard = BOOT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _held = LEGACY_READY.lock().unwrap_or_else(|e| e.into_inner());
        let vis = super::super::Visible(super::super::VIS_BOOT);
        assert!(matches!(
            peek_legacy_ready(DXGI_FORMAT_R8G8B8A8_UNORM, 1920, 1080, vis),
            LegacyPeek::Contended
        ));
    }

    #[test]
    fn legacy_upload_failure_limit_ends_boot_exclusivity() {
        let _guard = BOOT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = ENABLED.set(true);
        PHASE.store(PHASE_READY, Ordering::Release);
        ACTIVE.store(true, Ordering::Release);
        super::super::update_visible(super::super::VIS_BOOT, 0);

        let mut legacy = LegacyState::new();
        for _ in 0..(LEGACY_UPLOAD_FAILURE_LIMIT - 1) {
            assert!(!legacy.record_upload_failure());
            assert!(!is_done());
            assert!(active());
        }
        assert!(legacy.record_upload_failure());
        assert!(is_done());
        assert!(check_dismissed());
        assert!(!active());
    }

    #[test]
    fn retained_ready_snaps_display_frac_immediately() {
        // An unsettled compile fraction snaps straight to 1.0 when Ready arrives
        // so the worker publishes once and parks at 0 Hz instead of smoothing for ~600 ms.
        assert_eq!(advance_display_frac(0.25, 1.0, 0.05, false), 1.0);
        // While compiling, forward progress smooths incrementally toward `target_frac`.
        let mid = advance_display_frac(0.25, 1.0, 0.05, true);
        assert!(mid > 0.25 && mid < 1.0, "expected smoothed fraction, got {mid}");
        // Backward target resets snap immediately during compilation.
        assert_eq!(advance_display_frac(0.75, 0.20, 0.05, true), 0.20);
    }
}
