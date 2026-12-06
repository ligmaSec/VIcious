//! The keyboard's stand-in gamepad: which key drives each gamepad control.
//!
//! Input reads the keys through it, and anything that shows a control to
//! the player names the key from it, so both agree. It knows nothing of
//! readings or devices.
//!
//! Ported from Darner (GPL-3.0-or-later).

/// The Windows virtual key of Backspace.
pub const VK_BACK: u8 = 0x08;
/// The Windows virtual key of Tab.
pub const VK_TAB: u8 = 0x09;
/// The Windows virtual key of Enter.
pub const VK_RETURN: u8 = 0x0D;
/// The Windows virtual key of Esc.
pub const VK_ESCAPE: u8 = 0x1B;
/// The Windows virtual key of the left arrow.
pub const VK_LEFT: u8 = 0x25;
/// The Windows virtual key of the up arrow.
pub const VK_UP: u8 = 0x26;
/// The Windows virtual key of the right arrow.
pub const VK_RIGHT: u8 = 0x27;
/// The Windows virtual key of the down arrow.
pub const VK_DOWN: u8 = 0x28;

macro_rules! pad_controls {
    ($($control:ident),* $(,)?) => {
        /// A control of a gamepad.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum PadControl {
            $($control),*
        }

        impl PadControl {
            /// Every control, in the order declared.
            #[allow(dead_code)]
            pub const ALL: &[Self] = &[$(Self::$control),*];
        }
    };
}

pad_controls!(
    Menu,
    View,
    A,
    B,
    X,
    Y,
    Up,
    Down,
    Left,
    Right,
    LeftShoulder,
    RightShoulder,
    LeftStick,
    RightStick,
    LeftTrigger,
    RightTrigger,
    LeftStickUp,
    LeftStickDown,
    LeftStickLeft,
    LeftStickRight,
    RightStickUp,
    RightStickDown,
    RightStickLeft,
    RightStickRight,
);

/// The virtual key that drives `control` on the keyboard's stand-in gamepad.
#[must_use]
pub const fn fallback_key(control: PadControl) -> u8 {
    match control {
        PadControl::Menu => VK_ESCAPE,
        PadControl::View => VK_TAB,
        PadControl::A => VK_RETURN,
        PadControl::B => VK_BACK,
        PadControl::X => b'X',
        PadControl::Y => b'Y',
        PadControl::Up => VK_UP,
        PadControl::Down => VK_DOWN,
        PadControl::Left => VK_LEFT,
        PadControl::Right => VK_RIGHT,
        PadControl::LeftShoulder => b'Q',
        PadControl::RightShoulder => b'E',
        PadControl::LeftStick => b'F',
        PadControl::RightStick => b'H',
        PadControl::LeftTrigger => b'Z',
        PadControl::RightTrigger => b'C',
        PadControl::LeftStickUp => b'W',
        PadControl::LeftStickDown => b'S',
        PadControl::LeftStickLeft => b'A',
        PadControl::LeftStickRight => b'D',
        PadControl::RightStickUp => b'I',
        PadControl::RightStickDown => b'K',
        PadControl::RightStickLeft => b'J',
        PadControl::RightStickRight => b'L',
    }
}

/// Physical scan code (set 1) to US letter VK for layout-independent WASD/action keys.
pub const LETTER_POSITIONS: [(u32, u8); 17] = [
    (0x10, b'Q'),
    (0x11, b'W'),
    (0x12, b'E'),
    (0x13, b'R'),
    (0x15, b'Y'),
    (0x17, b'I'),
    (0x1E, b'A'),
    (0x1F, b'S'),
    (0x20, b'D'),
    (0x21, b'F'),
    (0x23, b'H'),
    (0x24, b'J'),
    (0x25, b'K'),
    (0x26, b'L'),
    (0x2C, b'Z'),
    (0x2D, b'X'),
    (0x2E, b'C'),
];

/// The scan code of the stand-in pad's letter `vk` on a US layout.
#[must_use]
pub fn letter_position(vk: u8) -> Option<u32> {
    LETTER_POSITIONS
        .iter()
        .find(|(_, letter)| *letter == vk)
        .map(|&(scan, _)| scan)
}

/// The key a layout prints where the US layout has `letter`.
#[must_use]
pub fn letter_in_layout(letter: u8, scan_to_vk: impl Fn(u32) -> u32) -> u8 {
    match letter_position(letter).map(scan_to_vk) {
        Some(vk @ 0x41..=0x5A) => vk as u8,
        _ => letter,
    }
}

#[cfg(test)]
mod tests {
    use super::{PadControl, fallback_key, letter_in_layout};

    fn azerty(scan: u32) -> u32 {
        match scan {
            0x10 => u32::from(b'A'),
            0x11 => u32::from(b'Z'),
            0x1E => u32::from(b'Q'),
            0x2C => u32::from(b'W'),
            0x32 => 0xBC,
            0x12 => u32::from(b'E'),
            0x1F => u32::from(b'S'),
            0x20 => u32::from(b'D'),
            _ => 0,
        }
    }

    #[test]
    fn azerty_layout_maps_positional_letters() {
        let shown = |letter| letter_in_layout(letter, azerty);
        assert_eq!(b"WASDQZ".map(shown), *b"ZQSDAW");
        assert_eq!(shown(b'M'), b'M');
        assert_eq!(letter_in_layout(b'E', |_| 0), b'E');
    }

    #[test]
    fn every_control_has_a_distinct_fallback_key() {
        let mut keys: Vec<u8> = PadControl::ALL.iter().map(|&c| fallback_key(c)).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), 24);
    }
}
