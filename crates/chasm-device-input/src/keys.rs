//! Keys and buttons, by their USB HID usages.

/// A usage on the HID keyboard page (0x07): a position on the keyboard, whose
/// character depends on the device's keyboard layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Key(pub u16);

impl Key {
    pub const A: Key = Key(0x04);
    pub const RETURN: Key = Key(0x28);
    pub const ESCAPE: Key = Key(0x29);
    pub const BACKSPACE: Key = Key(0x2a);
    pub const TAB: Key = Key(0x2b);
    pub const SPACE: Key = Key(0x2c);
    pub const RIGHT: Key = Key(0x4f);
    pub const LEFT: Key = Key(0x50);
    pub const DOWN: Key = Key(0x51);
    pub const UP: Key = Key(0x52);
    pub const CONTROL: Key = Key(0xe0);
    pub const SHIFT: Key = Key(0xe1);
    pub const OPTION: Key = Key(0xe2);
    pub const COMMAND: Key = Key(0xe3);

    /// The key, and whether Shift is held, that types `c` on a US layout.
    pub fn for_us_layout(c: char) -> Option<(Key, bool)> {
        // Usages 0x04 to 0x38 in order. A space stands for a key that types no
        // character of its own here.
        const PLAIN: &str = "abcdefghijklmnopqrstuvwxyz1234567890     -=[]\\ ;'`,./";
        const SHIFTED: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ!@#$%^&*()     _+{}| :\"~<>?";
        if c == ' ' {
            return Some((Key::SPACE, false));
        }
        let at = |keys: &str| keys.chars().position(|k| k == c).map(|i| 0x04 + i as u16);
        at(PLAIN)
            .map(|usage| (Key(usage), false))
            .or_else(|| at(SHIFTED).map(|usage| (Key(usage), true)))
    }
}

/// A button on the device's case.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Button {
    Home,
    /// The side or top button, which locks and wakes the device.
    Lock,
    VolumeUp,
    VolumeDown,
    /// Shows or hides the on-screen keyboard, which keeps away while a
    /// hardware one types.
    Keyboard,
    /// Android navigation back.
    Back,
    /// Android recent apps / overview.
    Recents,
}

impl Button {
    /// Its usage on the HID consumer page (0x0c), if the button has one on iOS.
    pub fn usage(self) -> Option<u16> {
        match self {
            Button::Home => Some(0x40),
            Button::Lock => Some(0x30),
            Button::VolumeUp => Some(0xe9),
            Button::VolumeDown => Some(0xea),
            Button::Keyboard => Some(0x1ae),
            Button::Back | Button::Recents => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn us_keys_have_their_usages() {
        let us = Key::for_us_layout;
        assert_eq!(us('a'), Some((Key(0x04), false)));
        assert_eq!(us('Z'), Some((Key(0x1d), true)));
        assert_eq!(us('0'), Some((Key(0x27), false)));
        assert_eq!(us('-'), Some((Key(0x2d), false)));
        assert_eq!(us('\\'), Some((Key(0x31), false)));
        assert_eq!(us(':'), Some((Key(0x33), true)));
        assert_eq!(us('?'), Some((Key(0x38), true)));
        assert_eq!(us(' '), Some((Key::SPACE, false)));
        assert_eq!(us('ä'), None);
        assert_eq!(us('\n'), None);
    }

    #[test]
    fn android_buttons_have_no_ios_hid_usage() {
        assert_eq!(Button::Home.usage(), Some(0x40));
        assert_eq!(Button::Back.usage(), None);
        assert_eq!(Button::Recents.usage(), None);
    }
}
