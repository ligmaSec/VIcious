//! Direct-HID Sony PlayStation controller (DualSense & DualShock 4) input
//! source wrapper for `gameinput.dll`.
//!
//! When a Sony controller is live on Wine's `Z:\dev\hidrawN`, slot 0 is served
//! directly from [`larp_loader::sony_pad`] and slot 0 rumble is routed to the
//! same HID output writer (preventing competing output reports from SDL/XInput
//! and keeping rumble synchronized with RGB light bar, adaptive triggers, and
//! 4-ch USB audio haptics). When no Sony controller is live — or on native
//! Windows, or when `LARP_SONY_PAD=0` — everything transparently delegates to
//! the inner host source (SDL3 or XInput).

use super::arbiter::PadFamily;
use super::{KeyState, Packets, PadState, Rumbler, Source, host};

struct SonyHid {
    inner: Box<dyn Source>,
    packets: Packets,
    was_live: bool,
}

impl Source for SonyHid {
    fn pad(&mut self, slot: usize) -> Option<(PadState, PadFamily)> {
        if slot == 0 {
            if let Some(st) = larp_loader::sony_pad::read_state() {
                let pad = PadState {
                    buttons: st.buttons,
                    left_trigger: st.left_trigger,
                    right_trigger: st.right_trigger,
                    left_x: st.left_x,
                    left_y: st.left_y,
                    right_x: st.right_x,
                    right_y: st.right_y,
                };
                let down = u32::from(host::xinput_buttons(pad.buttons))
                    | (u32::from(pad.left_trigger >= 0.5) << 16)
                    | (u32::from(pad.right_trigger >= 0.5) << 17);
                self.packets.read(0, st.packet, down, &pad);
                self.was_live = true;
                return Some((pad, PadFamily::PlayStation));
            }
            if self.was_live {
                self.packets.gone(0);
                self.was_live = false;
            }
        }
        self.inner.pad(slot)
    }

    fn keys(&mut self) -> Vec<KeyState> {
        self.inner.keys()
    }

    fn rumbler(&self) -> Rumbler {
        let mut inner = self.inner.rumbler();
        let mut prev_sony = false;
        Box::new(move |slot, low, high| {
            if slot == 0 {
                larp_loader::pad_trace::title(low as u16, high as u16);
            }
            if slot == 0 && larp_loader::sony_pad::read_state().is_some() {
                if !prev_sony {
                    inner(0, 0, 0);
                    prev_sony = true;
                }
                // The PS5 pad shake: both motors at one level (see shake_level).
                let level = larp_loader::sony_pad::shake_level(low as u16, high as u16);
                larp_loader::sony_pad::set_rumble(level, level);
            } else {
                if slot == 0 && prev_sony {
                    larp_loader::sony_pad::set_rumble(0, 0);
                    prev_sony = false;
                }
                inner(slot, low, high);
            }
        })
    }
}

/// Wraps the host input source with native DualSense & DualShock 4 direct-HID
/// support on slot 0 (no-op when `LARP_SONY_PAD=0`).
pub(super) fn wrap(inner: Box<dyn Source>) -> Box<dyn Source> {
    if !larp_loader::sony_pad::enabled() {
        return inner;
    }
    larp_loader::sony_pad::start();
    Box::new(SonyHid {
        inner,
        packets: Packets::default(),
        was_live: false,
    })
}
