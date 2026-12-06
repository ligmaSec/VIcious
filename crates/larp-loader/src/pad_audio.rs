//! The platform-independent half of the DualSense audio path in
//! [`crate::haptics`]: the ring between the title's mixer and our player,
//! the channel layout and gains of the controller's 4-channel endpoint, the
//! HID fields that route audio to the controller's speaker, and the byte
//! checks of the title's mixer that the speaker path patches.
//!
//! Nothing here touches the title or the host, so all of it is unit-tested.

/// Samples per channel in a mixer frame of the title.
pub(crate) const FRAME: usize = 256;

/// Stereo frames from the title's mixer to our player. When full, the oldest
/// frames give way.
pub(crate) struct Ring {
    data: Box<[[f32; 2]]>,
    start: usize,
    len: usize,
}

impl Ring {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            data: vec![[0.0; 2]; capacity].into_boxed_slice(),
            start: 0,
            len: 0,
        }
    }

    pub(crate) fn push(&mut self, left: &[f32], right: &[f32]) {
        let cap = self.data.len();
        for (&l, &r) in left.iter().zip(right) {
            if self.len == cap {
                self.start = (self.start + 1) % cap;
                self.len -= 1;
            }
            self.data[(self.start + self.len) % cap] = [l, r];
            self.len += 1;
        }
    }

    pub(crate) fn pop_into(&mut self, out: &mut [[f32; 2]]) -> usize {
        let n = out.len().min(self.len);
        let cap = self.data.len();
        for (i, o) in out[..n].iter_mut().enumerate() {
            *o = self.data[(self.start + i) % cap];
        }
        self.start = (self.start + n) % cap;
        self.len -= n;
        n
    }

    /// Drops the oldest frames beyond `max`, so latency stays bounded.
    pub(crate) fn trim(&mut self, max: usize) {
        if self.len > max {
            let extra = self.len - max;
            self.start = (self.start + extra) % self.data.len();
            self.len = max;
        }
    }

    pub(crate) fn clear(&mut self) {
        self.start = 0;
        self.len = 0;
    }
}

/// Linear gain for `value` dB (an environment variable's text), or for
/// `default` dB when it is missing or not a finite number.
pub(crate) fn gain(value: Option<&str>, default: f32) -> f32 {
    let db = value
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|db| db.is_finite())
        .unwrap_or(default);
    gain_of(db)
}

/// Linear gain for `db` dB.
pub(crate) fn gain_of(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Writes the speaker and haptics frames into `out`, an interleaved buffer of
/// `channels` channels. The speaker goes to channels 1 and 2, the haptics to
/// channels 3 and 4 (the actuators); every other channel is zero. The
/// controller's speaker is mono and fed from one source channel, so both of
/// its channels get the speaker's downmix. Either stream may be shorter than
/// the other; its missing frames are silence.
pub(crate) fn interleave(
    haptics: &[[f32; 2]],
    speaker: &[[f32; 2]],
    haptics_gain: f32,
    speaker_gain: f32,
    channels: usize,
    out: &mut [f32],
) {
    out.fill(0.0);
    if channels < 4 {
        return;
    }
    let frames = haptics.len().max(speaker.len());
    for (i, o) in out.chunks_exact_mut(channels).take(frames).enumerate() {
        let s = speaker.get(i).copied().unwrap_or([0.0; 2]);
        let h = haptics.get(i).copied().unwrap_or([0.0; 2]);
        let mono = ((s[0] + s[1]) * 0.5 * speaker_gain).clamp(-1.0, 1.0);
        o[0] = mono;
        o[1] = mono;
        o[2] = (h[0] * haptics_gain).clamp(-1.0, 1.0);
        o[3] = (h[1] * haptics_gain).clamp(-1.0, 1.0);
    }
}

/// A sample in [-1, 1] as 16-bit PCM.
pub(crate) fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * 32767.0) as i16
}

/// Mixer frames in one Bluetooth audio report, at the title's 48 kHz.
pub(crate) const BT_FRAMES: usize = 512;

/// Frames of the Opus packet the controller's speaker takes, resampled from
/// [`BT_FRAMES`] (its own clock runs 48000/512 reports a second).
pub(crate) const BT_OPUS_FRAMES: usize = 480;

/// Signed samples in the controller's actuator sub-packet: 64 at 6 kHz, so one
/// every [`BT_FRAMES`]/64 = 8 mixer frames.
pub(crate) const BT_ACTUATORS: usize = 64;

/// The decimation from mixer frames to actuator samples.
const BT_ACTUATOR_STEP: usize = BT_FRAMES / BT_ACTUATORS;

/// The speaker channel of `mixed` (an interleaved buffer of 4 channels in
/// [`interleave`]'s layout, `frames` frames) as the mono samples of one Opus
/// frame, resampled linearly from [`BT_FRAMES`] to [`BT_OPUS_FRAMES`].
pub(crate) fn bt_speaker_frames(mixed: &[f32], out: &mut [f32]) {
    let step = (BT_FRAMES - 1) as f64 / (BT_OPUS_FRAMES - 1) as f64;
    for (i, o) in out.iter_mut().enumerate() {
        let src = i as f64 * step;
        let a = src as usize;
        let b = (a + 1).min(BT_FRAMES - 1);
        let f = (src - a as f64) as f32;
        *o = mixed[a * 4] + (mixed[b * 4] - mixed[a * 4]) * f;
    }
}

/// A biquad low pass (RBJ, Q = 1/sqrt(2), a Butterworth corner) at the title's
/// rate.
struct LowPass {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl LowPass {
    fn new(cutoff: f64) -> LowPass {
        let w0 = 2.0 * std::f64::consts::PI * cutoff / 48_000.0;
        let (sin, cos) = (w0.sin(), w0.cos());
        let alpha = sin / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        LowPass {
            b0: ((1.0 - cos) / 2.0 / a0) as f32,
            b1: ((1.0 - cos) / a0) as f32,
            b2: ((1.0 - cos) / 2.0 / a0) as f32,
            a1: (-2.0 * cos / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn run(&mut self, x: f32) -> f32 {
        let y = self.b0 * x
            + self.b1 * self.x1
            + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Builds the controller's 64-sample actuator sub-packet from the mixed frames:
/// the title's own actuator waveform (channels 3 and 4, downmixed to mono), plus
/// `bass_gain` times a low-passed copy of the speaker channel when the
/// subwoofer route is on, then a DC blocker at about 5 Hz and a symmetric cap.
/// The cap is half of the sample's range: the voice coils are not linear past
/// it, and the title's own waveform is expected to fill most of it.
pub(crate) struct ActuatorFrames {
    low: Option<LowPass>,
    bass_gain: f32,
    dc_x1: f32,
    dc_y1: f32,
    cap: i32,
}

impl ActuatorFrames {
    /// `cutoff` 0 turns the subwoofer route off; another value is clamped to
    /// the range the biquad survives (its corner approaches Nyquist at
    /// 24 kHz and the filter turns unstable past it). `cap` is clamped to what
    /// a signed sample holds.
    pub(crate) fn new(cutoff: f64, bass_gain: f32, cap: i32) -> Self {
        Self {
            low: if cutoff > 0.0 {
                Some(LowPass::new(cutoff.clamp(20.0, 2_000.0)))
            } else {
                None
            },
            bass_gain,
            dc_x1: 0.0,
            dc_y1: 0.0,
            cap: cap.clamp(1, 127),
        }
    }

    pub(crate) fn frame(&mut self, mixed: &[f32], out: &mut [u8; BT_ACTUATORS]) {
        for (i, o) in out.iter_mut().enumerate() {
            let mut sample = 0.0f32;
            for j in 0..BT_ACTUATOR_STEP {
                let c = (i * BT_ACTUATOR_STEP + j) * 4;
                let actuator = (mixed[c + 2] + mixed[c + 3]) * 0.5;
                match &mut self.low {
                    Some(lp) => sample = actuator + lp.run(mixed[c]) * self.bass_gain,
                    None => sample = actuator,
                }
            }
            let dc = sample - self.dc_x1 + 0.995 * self.dc_y1;
            self.dc_x1 = sample;
            self.dc_y1 = dc;
            let v = (dc.clamp(-1.0, 1.0) * self.cap as f32).round() as i32;
            *o = v.clamp(-self.cap, self.cap) as u8;
        }
    }
}

/// DualSense output report fields for the internal speaker, in the 47-byte
/// common part of the report (the same fields Linux's hid-playstation driver
/// sets when no headphones are plugged in): `valid_flag0` (0), `valid_flag1`
/// (1), `speaker_volume` (5), `audio_control` (7), `audio_control2` (37).
const VALID_FLAG0_SPEAKER_VOLUME: u8 = 0x20;
const VALID_FLAG0_AUDIO_CONTROL: u8 = 0x80;
const VALID_FLAG1_AUDIO_CONTROL2: u8 = 0x80;
/// Output path 3: mute the headphone sinks and route the right source channel
/// to the internal speaker.
const AUDIO_CONTROL_SPEAKER: u8 = 0x30;
/// Speaker volume 100% (the accepted maximum).
const SPEAKER_VOLUME: u8 = 0x64;
/// Speaker preamp gain +6 dB.
const AUDIO_CONTROL2_SPEAKER_GAIN: u8 = 0x02;

/// Routes the controller's audio to its internal speaker and unmutes it. The
/// flags are ORed, so the report's light bar, trigger and rumble fields stay
/// valid.
pub(crate) fn apply_speaker_routing(common: &mut [u8; 47]) {
    common[0] |= VALID_FLAG0_SPEAKER_VOLUME | VALID_FLAG0_AUDIO_CONTROL;
    common[1] |= VALID_FLAG1_AUDIO_CONTROL2;
    common[5] = SPEAKER_VOLUME;
    common[7] = AUDIO_CONTROL_SPEAKER;
    common[37] = AUDIO_CONTROL2_SPEAKER_GAIN;
}

/// The title's mix-group creation function (`0x14180e380`) and its first
/// instructions (`push r15; push r14; push rsi; push rdi; push rbp; push rbx;
/// sub rsp, 0x38`).
pub(crate) const GROUP_CREATE: usize = 0x180_e380;
pub(crate) const GROUP_CREATE_ENTRY: [u8; 12] = [
    0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x38,
];
/// The mono mix-bus setup the title runs right after creating `ScannerPos`,
/// `HdSt` and its other routed groups (`0x14083fcd0`: index, channel count,
/// flag), up to and including its one call. A group created without it
/// faults the mixer when a positional voice is mixed into it.
pub(crate) const GROUP_SETUP: usize = 0x83_fcd0;
pub(crate) const GROUP_SETUP_ENTRY: [u8; 30] = [
    0x48, 0x83, 0xec, 0x38, 0x48, 0x8d, 0x44, 0x24, 0x2c, 0xc7, 0x00, 0x38, 0x00, 0x00, 0x03, 0x89,
    0x50, 0x04, 0x48, 0x89, 0xc2, 0x44, 0x88, 0x40, 0x08, 0xe8, 0x62, 0x19, 0xa3, 0x04,
];
/// The effect-route lookup's jump table for routes 2..=14 (`0x14674f470`, one
/// i32 displacement per route, relative to the table). Route 6, the PS5
/// build's pad-speaker route, falls through to the lookup's `ret`
/// (`0x144de7317`) with 0, the result route 2 (`SFX Mix`) gets too.
pub(crate) const ROUTE_TABLE: usize = 0x674_f470;
const ROUTE_FIRST: usize = 2;
const ROUTE_FALLBACK: usize = 0x4de_7317;
/// The effect route the PS5 build sends to its controller-speaker group.
pub(crate) const PAD_ROUTE: usize = 6;
/// The table entry for [`PAD_ROUTE`].
pub(crate) const PAD_ROUTE_ENTRY: usize = ROUTE_TABLE + (PAD_ROUTE - ROUTE_FIRST) * 4;
/// Where the Xbox mixer turns a route-6 voice into a route-2 (`SFX Mix`)
/// voice: the immediate of `mov edi, 2` at `0x144de69cf`.
pub(crate) const PAD_REMAP: usize = 0x4de_69d0;
const PAD_REMAP_FROM: u32 = 2;
/// The mixer's route-6 special branch (`cmp ebp, 6; je 0x144de6fbc`, the
/// `je` at `0x144de6bc0`), which keeps such voices off the normal mix path.
pub(crate) const PAD_BRANCH: usize = 0x4de_6bc0;
pub(crate) const PAD_BRANCH_EXPECTED: [u8; 6] = [0x0f, 0x84, 0xf6, 0x03, 0x00, 0x00];

/// The site of the title that differs from the build the speaker path was
/// written for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Site {
    GroupCreate,
    GroupSetup,
    RouteEntry,
    Remap,
    Branch,
}

/// What the route-6 table entry holds in the build the patch is for.
fn route_fallback_entry() -> i32 {
    (ROUTE_FALLBACK as i64 - ROUTE_TABLE as i64) as i32
}

/// Checks every title site the speaker path calls or patches, before any of
/// them is written, so another build is refused and left as it was. `read`
/// fills a buffer from the title image at an offset; `size` is the image's
/// size.
pub(crate) fn check_speaker_sites(
    size: usize,
    read: impl Fn(usize, &mut [u8]),
) -> Result<(), Site> {
    let at = |offset: usize, expected: &[u8], site: Site| {
        if offset + expected.len() > size {
            return Err(site);
        }
        let mut found = vec![0u8; expected.len()];
        read(offset, &mut found);
        if found == expected { Ok(()) } else { Err(site) }
    };
    at(GROUP_CREATE, &GROUP_CREATE_ENTRY, Site::GroupCreate)?;
    at(GROUP_SETUP, &GROUP_SETUP_ENTRY, Site::GroupSetup)?;
    at(
        PAD_ROUTE_ENTRY,
        &route_fallback_entry().to_le_bytes(),
        Site::RouteEntry,
    )?;
    at(PAD_REMAP, &PAD_REMAP_FROM.to_le_bytes(), Site::Remap)?;
    at(PAD_BRANCH, &PAD_BRANCH_EXPECTED, Site::Branch)?;
    Ok(())
}

/// The route-6 stub: `mov eax, dword ptr [result]; ret`, with `result` a
/// 64-bit absolute address. The route lookup is a leaf function, so the stub
/// returns from it in its place.
pub(crate) fn route_stub(result: u64) -> [u8; 10] {
    let mut s = [0u8; 10];
    s[0] = 0xa1;
    s[1..9].copy_from_slice(&result.to_le_bytes());
    s[9] = 0xc3;
    s
}

/// The jump-table entry that sends a route to `stub`, or `None` when the stub
/// is out of reach of the table's 32-bit displacements.
pub(crate) fn route_entry(stub: usize, table: usize) -> Option<i32> {
    i32::try_from(stub as i64 - table as i64).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn ring_keeps_order_and_bounds() {
        let mut ring = Ring::new(4);
        ring.push(&[1.0, 2.0, 3.0], &[-1.0, -2.0, -3.0]);
        let mut out = [[0.0; 2]; 2];
        assert_eq!(ring.pop_into(&mut out), 2);
        assert_eq!(out, [[1.0, -1.0], [2.0, -2.0]]);
        // Overflow drops the oldest frames.
        ring.push(&[4.0, 5.0, 6.0, 7.0], &[0.0; 4]);
        let mut out = [[0.0; 2]; 8];
        assert_eq!(ring.pop_into(&mut out), 4);
        assert_eq!(
            out[..4].iter().map(|f| f[0]).collect::<Vec<_>>(),
            [4.0, 5.0, 6.0, 7.0]
        );
        // Trim keeps the newest.
        ring.push(&[8.0, 9.0, 10.0], &[0.0; 3]);
        ring.trim(1);
        assert_eq!(ring.pop_into(&mut out), 1);
        assert_eq!(out[0][0], 10.0);
        ring.push(&[1.0], &[1.0]);
        ring.clear();
        assert_eq!(ring.pop_into(&mut out), 0);
    }

    #[test]
    fn gains_in_db() {
        assert!((gain(None, 10.0) - 3.162_277_7).abs() < 1e-5);
        assert!((gain(Some(" 6 "), 10.0) - 1.995_262_3).abs() < 1e-5);
        assert_eq!(gain(Some("0"), 10.0), 1.0);
        assert!((gain(Some("-20"), 10.0) - 0.1).abs() < 1e-6);
        // Junk and non-finite values fall back to the default.
        assert_eq!(gain(Some("loud"), 0.0), 1.0);
        assert_eq!(gain(Some("inf"), 0.0), 1.0);
        assert_eq!(gain(Some("NaN"), 0.0), 1.0);
    }

    #[test]
    fn interleaves_speaker_and_haptics() {
        let mut out = [9.0f32; 8];
        interleave(
            &[[0.1, -0.2], [0.5, 0.9]],
            &[[0.25, -0.25], [0.75, 0.5]],
            2.0,
            1.0,
            4,
            &mut out,
        );
        assert_eq!(out, [0.0, 0.0, 0.2, -0.4, 0.625, 0.625, 1.0, 1.0]);
        // The speaker downmix is clamped after its gain.
        let mut out = [0.0f32; 4];
        interleave(&[], &[[0.5, 0.5]], 1.0, 4.0, 4, &mut out);
        assert_eq!(out, [1.0, 1.0, 0.0, 0.0]);
        // Fewer than 4 channels is not the controller's endpoint: silence.
        let mut out = [9.0f32; 4];
        interleave(&[[0.1, 0.2]], &[[0.3, 0.4]], 1.0, 1.0, 2, &mut out);
        assert_eq!(out, [0.0; 4]);
    }

    #[test]
    fn either_stream_can_be_shorter() {
        let mut out = [0.0f32; 8];
        interleave(&[[0.5, 0.5]], &[], 1.0, 1.0, 4, &mut out);
        assert_eq!(out, [0.0, 0.0, 0.5, 0.5, 0.0, 0.0, 0.0, 0.0]);
        let mut out = [0.0f32; 8];
        interleave(&[], &[[0.5, -0.25]], 1.0, 1.0, 4, &mut out);
        assert_eq!(out, [0.125, 0.125, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn pcm16() {
        assert_eq!(to_i16(1.0), 32767);
        assert_eq!(to_i16(-1.0), -32767);
        assert_eq!(to_i16(2.0), 32767);
        assert_eq!(to_i16(0.0), 0);
    }

    /// `BT_FRAMES` frames of `channels` channels, each channel `f(index)`.
    fn mixed(channels: usize, f: &dyn Fn(usize, usize) -> f32) -> Vec<f32> {
        (0..BT_FRAMES)
            .flat_map(|i| (0..channels).map(move |c| f(i, c)))
            .collect()
    }

    #[test]
    fn bt_speaker_frames_resample_the_speaker_channel() {
        // Channel 1 and 2 hold the frame index: the resampled ramp is linear.
        let m = mixed(4, &|i, c| if c == 0 || c == 1 { i as f32 } else { 99.0 });
        let mut out = [0.0f32; BT_OPUS_FRAMES];
        bt_speaker_frames(&m, &mut out);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[BT_OPUS_FRAMES - 1], (BT_FRAMES - 1) as f32);
        for (i, &v) in out.iter().enumerate() {
            let want = i as f64 * (BT_FRAMES - 1) as f64 / (BT_OPUS_FRAMES - 1) as f64;
            assert!((v as f64 - want).abs() < 1.0, "frame {i}: {v} != {want}");
        }
    }

    #[test]
    fn actuator_frames_downmix_and_cap() {
        let mut out = [0u8; BT_ACTUATORS];
        // A constant actuator wave is DC: the blocker leaves silence.
        let m = mixed(4, &|_, c| if c == 2 || c == 3 { 0.5 } else { 0.0 });
        let mut p = ActuatorFrames::new(0.0, 0.0, 64);
        // The blocker's pole is about 5 Hz at the 6 kHz sample rate, so it
        // takes a few frames to settle.
        for _ in 0..20 {
            p.frame(&m, &mut out);
        }
        assert!(out.iter().all(|&b| (b as i8).abs() < 3), "{out:?}");
        // Full scale reaches the cap and stays inside it. Both coils carry the
        // same wave, which alternates once per sampled frame: only every eighth
        // mixer frame is taken.
        let m = mixed(4, &|i, c| {
            if c == 2 || c == 3 {
                if (i / 8) % 2 == 0 {
                    1.0
                } else {
                    -1.0
                }
            } else {
                0.0
            }
        });
        let mut p = ActuatorFrames::new(0.0, 0.0, 64);
        p.frame(&m, &mut out);
        assert!(out.iter().any(|&b| (b as i8) == -64 || (b as i8) == 64));
        assert!(out.iter().all(|&b| (-64..=64).contains(&(b as i8))));
    }

    #[test]
    fn the_subwoofer_route_keeps_bass_and_throws_away_treble() {
        let energy = |freq: f64| {
            let m = mixed(4, &|i, c| {
                if c == 0 {
                    (2.0 * std::f64::consts::PI * freq * (i as f64 / 48_000.0)).sin() as f32
                } else {
                    0.0
                }
            });
            let mut p = ActuatorFrames::new(200.0, 2.6, 64);
            let mut out = [0u8; BT_ACTUATORS];
            for _ in 0..8 {
                p.frame(&m, &mut out);
            }
            out.iter()
                .map(|&b| (b as i8).abs() as f64)
                .sum::<f64>()
                / BT_ACTUATORS as f64
        };
        let bass = energy(60.0);
        let treble = energy(3_000.0);
        assert!(bass > 8.0, "the 60 Hz tone is not carried: {bass}");
        assert!(treble < bass / 4.0, "3 kHz is not attenuated: {treble} vs {bass}");
    }

    #[test]
    fn speaker_routing_fields() {
        let mut common = [0u8; 47];
        apply_speaker_routing(&mut common);
        assert_eq!((common[0], common[1]), (0xa0, 0x80));
        assert_eq!((common[5], common[7], common[37]), (0x64, 0x30, 0x02));
        assert_eq!(common.iter().filter(|&&b| b != 0).count(), 5);
        // Light bar (valid_flag1 bit 2, RGB at 44..47) and R2 trigger
        // (valid_flag0 bit 2) fields survive.
        let mut common = [0u8; 47];
        common[0] = 0x04;
        common[1] = 0x04;
        common[44..47].copy_from_slice(&[255, 0, 255]);
        apply_speaker_routing(&mut common);
        assert_eq!((common[0], common[1]), (0xa4, 0x84));
        assert_eq!(common[44..47], [255, 0, 255]);
    }

    /// A sparse title image holding the bytes of the build the patch is for.
    fn build() -> BTreeMap<usize, u8> {
        let mut image = BTreeMap::new();
        let mut put = |at: usize, bytes: &[u8]| {
            for (i, &b) in bytes.iter().enumerate() {
                image.insert(at + i, b);
            }
        };
        put(GROUP_CREATE, &GROUP_CREATE_ENTRY);
        put(GROUP_SETUP, &GROUP_SETUP_ENTRY);
        // Read from the build: the route-6 entry falls through to the `ret`.
        put(PAD_ROUTE_ENTRY, &[0xa7, 0x7e, 0x69, 0xfe]);
        // `mov edi, 2`, from its opcode.
        put(PAD_REMAP - 1, &[0xbf, 0x02, 0x00, 0x00, 0x00]);
        put(PAD_BRANCH, &PAD_BRANCH_EXPECTED);
        image
    }

    fn reader(image: &BTreeMap<usize, u8>) -> impl Fn(usize, &mut [u8]) + '_ {
        |at, out| {
            for (i, o) in out.iter_mut().enumerate() {
                *o = image.get(&(at + i)).copied().unwrap_or(0xcc);
            }
        }
    }

    #[test]
    fn speaker_sites_match_the_build() {
        let image = build();
        assert_eq!(PAD_ROUTE_ENTRY, 0x674_f480);
        assert_eq!(check_speaker_sites(0xb06_c0dc, reader(&image)), Ok(()));
    }

    #[test]
    fn any_changed_site_refuses_the_patch() {
        for (at, site) in [
            (GROUP_CREATE + 11, Site::GroupCreate),
            (GROUP_SETUP + 29, Site::GroupSetup),
            (PAD_ROUTE_ENTRY, Site::RouteEntry),
            (PAD_REMAP, Site::Remap),
            (PAD_BRANCH + 2, Site::Branch),
        ] {
            let mut image = build();
            *image.get_mut(&at).unwrap() ^= 0x01;
            assert_eq!(check_speaker_sites(0xb06_c0dc, reader(&image)), Err(site));
        }
        // An image too small for the table is refused, not read past its end.
        let image = build();
        assert_eq!(
            check_speaker_sites(PAD_ROUTE_ENTRY, reader(&image)),
            Err(Site::RouteEntry)
        );
    }

    #[test]
    fn route_stub_loads_the_result_and_returns() {
        use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};
        let result = 0x7ff7_1234_5678_9abc_u64;
        let stub = route_stub(result);
        let mut decoder = Decoder::with_ip(64, &stub, 0x1_4000_0000, DecoderOptions::NONE);
        let load = decoder.decode();
        assert_eq!(load.mnemonic(), Mnemonic::Mov);
        assert_eq!(load.op0_register(), Register::EAX);
        assert_eq!(load.op1_kind(), OpKind::Memory);
        assert_eq!(load.memory_displacement64(), result);
        assert_eq!(load.memory_base(), Register::None);
        let ret = decoder.decode();
        assert_eq!(ret.mnemonic(), Mnemonic::Ret);
        assert_eq!(load.len() + ret.len(), stub.len());
    }

    #[test]
    fn route_entries_reach_within_2_gib() {
        let table = 0x1_4674_f470usize;
        assert_eq!(route_entry(table - 0x1000, table), Some(-0x1000));
        assert_eq!(route_entry(table + 0x4000_0000, table), Some(0x4000_0000));
        assert_eq!(route_entry(table + 0x8000_0000, table), None);
        // The build's own fall-through entry.
        assert_eq!(route_fallback_entry() as u32, 0xfe69_7ea7);
    }
}
