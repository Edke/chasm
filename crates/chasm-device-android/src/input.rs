//! Input uses physical panel pixels even when screenshots arrive upright.

pub const KEY_BACK: i32 = 158;
pub const KEY_HOMEPAGE: i32 = 172;
pub const KEY_APPSELECT: i32 = 580;
pub const KEY_POWER: i32 = 116;
pub const KEY_VOLUMEUP: i32 = 115;
pub const KEY_VOLUMEDOWN: i32 = 114;

/// USB keyboard page (0x07) usage to Linux EV_KEY. Zero denotes an
/// unassigned usage. Rows start at multiples of 16.
pub fn evdev(usage: u16) -> Option<i32> {
    #[rustfmt::skip]
    const KEYS: &[u8] = &[
          0,  0,  0,  0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38,
         50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44,  2,  3,
          4,  5,  6,  7,  8,  9, 10, 11, 28,  1, 14, 15, 57, 12, 13, 26,
         27, 43, 43, 39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64,
         65, 66, 67, 68, 87, 88, 99, 70,119,110,102,104,111,107,109,106,
        105,108,103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71,
         72, 73, 82, 83, 86,127,116,117,183,184,185,186,187,188,189,190,
        191,192,193,194,134,138,130,132,128,129,131,137,133,135,136,113,
        115,114,  0,  0,  0,121,  0, 89, 93,124, 92, 94, 95,  0,  0,  0,
        122,123, 90, 91, 85,
    ];
    let code = match usage {
        0xe0..=0xe7 => [29, 42, 56, 125, 97, 54, 100, 126][usize::from(usage - 0xe0)],
        _ => *KEYS.get(usize::from(usage))?,
    };
    (code != 0).then_some(i32::from(code))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum Orientation {
    Portrait = 0,
    Landscape = 1,
    ReversePortrait = 2,
    ReverseLandscape = 3,
}

impl Orientation {
    /// Panel size is always from getDisplayConfigurations, in portrait order.
    pub fn to_panel(self, (w, h): (i32, i32), (x, y): (i32, i32)) -> (i32, i32) {
        match self {
            Self::Portrait => (x, y),
            Self::Landscape => (w - 1 - y, x),
            Self::ReversePortrait => (w - 1 - x, h - 1 - y),
            Self::ReverseLandscape => (y, h - 1 - x),
        }
    }

    pub fn to_upright(self, (w, h): (i32, i32), (x, y): (i32, i32)) -> (i32, i32) {
        match self {
            Self::Portrait => (x, y),
            Self::Landscape => (y, w - 1 - x),
            Self::ReversePortrait => (w - 1 - x, h - 1 - y),
            Self::ReverseLandscape => (h - 1 - y, x),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_follows_upright_image() {
        let size = (1080, 2400);
        for (rotation, upright) in [
            (Orientation::Portrait, (100, 200)),
            (Orientation::Landscape, (200, 979)),
            (Orientation::ReversePortrait, (979, 2199)),
            (Orientation::ReverseLandscape, (2199, 100)),
        ] {
            assert_eq!(rotation.to_panel(size, upright), (100, 200));
            assert_eq!(rotation.to_upright(size, (100, 200)), upright);
        }
    }

    #[test]
    fn keyboard_page() {
        for (usage, key) in [
            (0x04, 30),
            (0x28, 28),
            (0x2a, 14),
            (0x52, 103),
            (0xe0, 29),
            (0xe7, 126),
        ] {
            assert_eq!(evdev(usage), Some(key));
        }
        assert_eq!(evdev(0), None);
        assert_eq!(evdev(0x104), None);
    }
}
