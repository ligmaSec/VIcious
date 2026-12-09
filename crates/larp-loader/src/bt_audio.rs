//! The DualSense's internal speaker and its two actuator coils over Bluetooth.
//!
//! A Bluetooth DualSense exposes no audio endpoint, so [`crate::haptics`]'s
//! WASAPI player has nothing to write to. The controller does take the same
//! audio, as Opus and as a small signed waveform, inside a 398-byte HID output
//! report (`0x36`) written straight to its hidraw node: one report per
//! [`pad_audio::BT_FRAMES`] mixer frames, on the controller's own clock.
//!
//! The report is a container of sub-packets: the audio configuration (`0x11`,
//! whose mask keeps the microphone off so no audio is echoed back into the input
//! stream), the title's current output state (`0x10`, [`sony_pad`]'s live
//! trigger-effect, motor, light-bar and routing block - never a fixed one, or
//! these reports would clear the adaptive triggers ~94 times a second), the
//! actuator waveform (`0x12`) and the speaker packet (`0x13`). Every report
//! carries its own sequence number and a CRC over the whole thing, in the same
//! seeded CRC-32 as the Bluetooth input and motor reports, so [`sony_pad`]'s
//! writer thread and this pump can number their reports without agreeing on
//! anything.
//!
//! The speaker and the actuator routing themselves are not sent here: the
//! `0x31` motor report [`sony_pad`] already writes carries them
//! ([`pad_audio::apply_speaker_routing`]), and `LARP_DUALSENSE_RUMBLE=0`
//! therefore costs the motor levels here just as it does over USB: the pad
//! still plays the title's actuator waveform from the `0x12` sub-packet.
//!
//! Environment switches (`LARP_*`, falling back to `VICTORY_*`):
//! - `LARP_SUBWOOFER=0`: stop also playing a low-passed copy of the
//!   controller-speaker audio on the actuator coils, which are the only thing
//!   on the pad that can move air at bass frequencies. On by default; the
//!   coils add their own noise at bass, so that is the switch to reach for if
//!   it colors the title's own actuator waveform too much.
//! - `LARP_SUBWOOFER_GAIN`: that copy's linear gain (default 2.6).
//! - `LARP_SUBWOOFER_CUTOFF`: its low-pass corner in Hz (default 200, clamped
//!   to 20-2000).

use std::time::{Duration, Instant};

use opus_pure::{Application, OpusEncoder, RateControl, Signal};
use windows_sys::Win32::Foundation::CloseHandle;

use crate::pad_audio::{self, ActuatorFrames, BT_ACTUATORS, BT_FRAMES, BT_OPUS_FRAMES};
use crate::{haptics, sony_pad};

/// Bytes of one audio report, CRC included.
const REPORT: usize = 398;
/// Where each sub-packet starts.
const SUB_CONFIG: usize = 2;
const SUB_STATE: usize = 11;
const SUB_ACTUATOR: usize = 76;
const SUB_SPEAKER: usize = 142;
/// Bytes of the speaker's Opus packet: 160 kbps at 10 ms, and the constant
/// rate is what makes it constant.
const SPEAKER_BYTES: usize = 200;
/// Size of the state sub-packet: the 47 bytes [`sony_pad`] builds for its own
/// reports, then zero to the length the container expects.
const STATE_BYTES: usize = 63;
/// One report per 512 samples at the title's 48 kHz.
const BLOCK: Duration = Duration::from_nanos(BT_FRAMES as u64 * 1_000_000_000 / 48_000);
/// How the audio session is ramped in, so opening it does not click.
const FADE: usize = 1920;

fn env_number(suffix: &str, default: f64) -> f64 {
    sony_pad::env_var(suffix)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(default)
}

/// Whether the controller-speaker audio also drives the actuator coils.
/// On unless `LARP_SUBWOOFER=0`.
fn subwoofer() -> bool {
    sony_pad::env_var("SUBWOOFER").is_none_or(|v| v.trim() != "0")
}

struct Counters {
    seq: u8,
    counter: u8,
}

/// Assembles one audio report from the encoded speaker packet, the actuator
/// samples and the title's live state block, and advances the two counters it
/// carries.
fn build_report(
    counters: &mut Counters,
    speaker: &[u8],
    actuator: &[u8; BT_ACTUATORS],
    state: &[u8; 47],
) -> [u8; REPORT] {
    let mut r = [0u8; REPORT];
    r[0] = 0x36;
    r[1] = (counters.seq & 0x0F) << 4;

    r[SUB_CONFIG] = 0x11 | 0x80;
    r[SUB_CONFIG + 1] = 7;
    // Bit 0 of the mask is the microphone: with it the controller answers with
    // its own Opus stream inside the input reports, which the gamepad reader
    // then reads as a stick deflection. Keep it clear.
    r[SUB_CONFIG + 2] = 0xFE;
    for byte in &mut r[5..10] {
        *byte = 64;
    }
    r[10] = counters.counter;

    r[SUB_STATE] = 0x10 | 0x80;
    r[SUB_STATE + 1] = STATE_BYTES as u8;
    r[SUB_STATE + 2..SUB_STATE + 2 + state.len()].copy_from_slice(state);

    r[SUB_ACTUATOR] = 0x12 | 0x80;
    r[SUB_ACTUATOR + 1] = BT_ACTUATORS as u8;
    r[SUB_ACTUATOR + 2..SUB_ACTUATOR + 2 + BT_ACTUATORS].copy_from_slice(actuator);

    r[SUB_SPEAKER] = 0x13 | 0x80;
    r[SUB_SPEAKER + 1] = SPEAKER_BYTES as u8;
    r[SUB_SPEAKER + 2..SUB_SPEAKER + 2 + speaker.len()].copy_from_slice(speaker);

    let crc = sony_pad::crc32_bt(&r[..REPORT - 4]);
    r[REPORT - 4..].copy_from_slice(&crc.to_le_bytes());

    counters.seq = (counters.seq + 1) & 0x0F;
    counters.counter = counters.counter.wrapping_add(1);
    r
}

/// Plays the title's controller-speaker and actuator streams on the pad, until
/// the pad goes away, the title stops, or a stream write fails.
pub(crate) fn run() {
    // Taken before the pad is looked up, so a swap after this ends the pump.
    let generation = sony_pad::pad_generation();
    let Some(path) = sony_pad::bt_audio_path() else {
        std::thread::sleep(Duration::from_secs(3));
        return;
    };
    let handle = match sony_pad::open_hidraw(&path, true) {
        Some(h) => h,
        None => {
            tracing::warn!(
                path,
                error = %std::io::Error::last_os_error(),
                "bt-audio: could not open the pad for its audio reports"
            );
            std::thread::sleep(Duration::from_secs(3));
            return;
        }
    };

    let mut enc = match OpusEncoder::new(48_000, 2, Application::Audio) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(error = ?e, "bt-audio: no Opus encoder; the pad speaker stays silent");
            // SAFETY: the handle this function opened.
            unsafe { CloseHandle(handle) };
            return;
        }
    };
    enc.bitrate_bps = (SPEAKER_BYTES * 8 * 100) as i32;
    enc.rate_control = RateControl::Cbr;
    enc.signal_type = Some(Signal::Music);

    let sub = subwoofer();
    let mut actuator = ActuatorFrames::new(
        if sub {
            env_number("SUBWOOFER_CUTOFF", 200.0)
        } else {
            0.0
        },
        env_number("SUBWOOFER_GAIN", 2.6) as f32,
        64,
    );

    let mut haptics_buf = vec![[0.0f32; 2]; BT_FRAMES];
    let mut speaker_buf = vec![[0.0f32; 2]; BT_FRAMES];
    let mut scratch = vec![[0.0f32; 2]; BT_FRAMES];
    let mut mixed = vec![0.0f32; BT_FRAMES * 4];
    let mut mono = [0.0f32; BT_OPUS_FRAMES];
    let mut frames = [0.0f32; BT_OPUS_FRAMES * 2];
    let mut opus = [0u8; SPEAKER_BYTES];

    sony_pad::set_haptics_active(true);
    let speaker_on = haptics::speaker_played();
    // The routing may have to go out again before the pad takes the audio.
    sony_pad::refresh_output();
    let mut refreshed = Instant::now();
    tracing::info!(
        path,
        subwoofer = sub,
        speaker = speaker_on,
        "bt-audio: playing the pad's speaker and actuators over its HID reports"
    );

    let mut counters = Counters { seq: 0, counter: 0 };
    let mut faded = 0usize;
    let mut blocks = 0usize;
    let started = Instant::now();
    let mut pace = started;
    let mut failed = false;

    while !sony_pad::is_stopping() && sony_pad::pad_generation() == generation {
        if speaker_on && refreshed.elapsed() >= haptics::SPEAKER_REFRESH {
            sony_pad::refresh_output();
            refreshed = Instant::now();
        }
        haptics_buf.fill([0.0; 2]);
        speaker_buf.fill([0.0; 2]);
        let (got_h, got_s) =
            haptics::drain(BT_FRAMES, &mut haptics_buf, &mut speaker_buf, &mut scratch)
                .unwrap_or((0, 0));
        pad_audio::interleave(
            &haptics_buf[..got_h],
            &speaker_buf[..got_s],
            haptics::haptics_gain(),
            haptics::speaker_gain(),
            4,
            &mut mixed,
        );
        pad_audio::bt_speaker_frames(&mixed, &mut mono);
        if faded < FADE {
            for (i, f) in mono.iter_mut().enumerate() {
                let gain = (faded + i) as f32 / FADE as f32;
                if gain < 1.0 {
                    *f *= gain;
                }
            }
            faded += BT_OPUS_FRAMES;
        }
        // The controller wants a stereo stream; its speaker is mono, so both of
        // its channels get the same samples.
        for (i, &v) in mono.iter().enumerate() {
            frames[i * 2] = v;
            frames[i * 2 + 1] = v;
        }

        let mut actuator_frame = [0u8; BT_ACTUATORS];
        actuator.frame(&mixed, &mut actuator_frame);
        // With the pad's feedback off the actuators stay still, the subwoofer
        // route included.
        if !sony_pad::feedback() {
            actuator_frame = [0u8; BT_ACTUATORS];
        }
        const SILENCE: &[u8] = &[0u8; SPEAKER_BYTES];
        let speaker = match enc.encode(&frames, BT_OPUS_FRAMES, &mut opus) {
            Ok(n) if n == SPEAKER_BYTES => &opus[..],
            Ok(n) => {
                tracing::warn!(
                    bytes = n,
                    "bt-audio: the encoder did not fill the packet; the pad gets silence"
                );
                SILENCE
            }
            Err(e) => {
                tracing::warn!(error = ?e, "bt-audio: Opus encode failed; the pad gets silence");
                SILENCE
            }
        };
        // The state the writer thread last sent, taken and written with the
        // writer held off, so these reports cannot overwrite the title's
        // trigger effects, motors or light bar, nor undo a newer report.
        let written = sony_pad::with_dualsense_state_block(|state| {
            let report = build_report(&mut counters, speaker, &actuator_frame, state);
            sony_pad::write_all(handle, &report)
        });
        if !written {
            failed = true;
            break;
        }

        blocks += 1;
        let deadline = pace + Duration::from_nanos(blocks as u64 * BLOCK.as_nanos() as u64);
        let now = Instant::now();
        if deadline > now {
            std::thread::sleep(deadline - now);
        } else if now - deadline > BLOCK * 4 {
            // Far behind (a stalled write, a suspend): start the pace again
            // from now rather than send the missed reports back to back.
            pace = now - BLOCK * blocks as u32;
        }
    }

    sony_pad::set_haptics_active(false);
    // SAFETY: the handle this function opened.
    unsafe { CloseHandle(handle) };
    tracing::info!(
        blocks,
        seconds = format_args!("{:.1}", started.elapsed().as_secs_f64()),
        failed,
        "bt-audio: stopped playing the pad's speaker and actuators"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pump carries the title's live state, not a fixed block: an effect the
    /// writer sent once is erased within one report if this report claims the
    /// L2/R2 slots are valid with nothing in them.
    #[test]
    fn report_carries_the_state_it_is_given() {
        let mut state = [0u8; 47];
        state[0] = 0x0C;
        state[10] = 0x25;
        state[21] = 0x05;
        state[44] = 0x11;
        let mut counters = Counters { seq: 3, counter: 7 };
        let r = build_report(
            &mut counters,
            &[0xAB; SPEAKER_BYTES],
            &[0x7F; BT_ACTUATORS],
            &state,
        );
        assert_eq!(r[SUB_STATE], 0x10 | 0x80);
        assert_eq!(r[SUB_STATE + 1], STATE_BYTES as u8);
        assert_eq!(&r[SUB_STATE + 2..SUB_STATE + 49], &state[..]);
        assert_eq!(&r[SUB_STATE + 49..SUB_STATE + 65], &[0u8; 16]);
        assert_eq!(r[SUB_ACTUATOR + 2], 0x7F);
        assert_eq!(r[SUB_SPEAKER + 2], 0xAB);
        let crc = sony_pad::crc32_bt(&r[..REPORT - 4]);
        assert_eq!(&r[REPORT - 4..], &crc.to_le_bytes());
        assert_eq!((r[1] >> 4), 3);
    }

    /// An all-zero state declares no effects: the valid bits come from the state,
    /// never from the container.
    #[test]
    fn empty_state_declares_no_effects() {
        let mut counters = Counters { seq: 0, counter: 0 };
        let r = build_report(
            &mut counters,
            &[0u8; SPEAKER_BYTES],
            &[0u8; BT_ACTUATORS],
            &[0u8; 47],
        );
        assert_eq!(r[SUB_STATE + 2] & 0x0C, 0);
        assert_eq!(&r[SUB_STATE + 12..SUB_STATE + 47], &[0u8; 35]);
    }
}
