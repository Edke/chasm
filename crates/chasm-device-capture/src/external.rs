//! External pixel frame types and portable validation/sampling helpers.

use crate::geometry::{Geometry, Orientation};
use crate::motion::Color;

/// Pixel byte order of an external frame uploaded into capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 8-bit red, green, blue, alpha (`RGBA8Unorm`).
    Rgba8,
    /// 8-bit blue, green, red, alpha (`BGRA8Unorm`).
    Bgra8,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        4
    }

    pub const fn rgb(self, pixel: [u8; 4]) -> Color {
        match self {
            Self::Rgba8 => [pixel[0], pixel[1], pixel[2]],
            Self::Bgra8 => [pixel[2], pixel[1], pixel[0]],
        }
    }
}

/// One frame pushed by an external producer (such as an Android emulator).
#[derive(Clone, Copy, Debug)]
pub struct ExternalFrame<'a> {
    pub screen: u32,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
    pub orientation: Orientation,
    /// Whether `pixels` are already rotated upright (for example, Android
    /// emulator `streamScreenshot`), so the GPU draws with identity rotation
    /// while still announcing `orientation` in [`Geometry`].
    pub already_upright: bool,
    pub pixels: &'a [u8],
    /// Capture timestamp on the capture clock (`now_ns`), or `None` to stamp
    /// on arrival.
    pub captured_ns: Option<u64>,
}

impl ExternalFrame<'_> {
    /// Whether dimensions, stride, and pixel buffer length are valid.
    pub fn is_valid(&self) -> bool {
        if self.width == 0 || self.height == 0 {
            return false;
        }
        let Some(row_bytes) = (self.width as usize).checked_mul(self.format.bytes_per_pixel())
        else {
            return false;
        };
        if self.stride < row_bytes {
            return false;
        }
        let Some(required) = (self.height as usize).checked_mul(self.stride) else {
            return false;
        };
        self.pixels.len() >= required
    }

    /// Logical upright geometry announced to viewers, recordings, and stills.
    pub fn geometry(&self) -> Geometry {
        let (width, height) = if self.already_upright {
            (self.width, self.height)
        } else {
            self.orientation.upright(self.width, self.height)
        };
        Geometry {
            screen: self.screen,
            width,
            height,
            orientation: self.orientation,
        }
    }

    /// Orientation passed to the GPU shader when drawing this frame.
    pub fn draw_orientation(&self) -> Orientation {
        if self.already_upright {
            Orientation::Portrait
        } else {
            self.orientation
        }
    }

    /// Samples a `columns` by `rows` grid of RGB colors for motion detection.
    pub(crate) fn sample_motion(&self, columns: usize, rows: usize) -> Vec<Color> {
        if !self.is_valid() || columns == 0 || rows == 0 {
            return Vec::new();
        }
        let (width, height) = (self.width as usize, self.height as usize);
        let bpp = self.format.bytes_per_pixel();
        let at = |part: usize, parts: usize, size: usize| (2 * part + 1) * size / (2 * parts);
        let mut colors = Vec::with_capacity(columns * rows);
        for row in 0..rows {
            let y = at(row, rows, height);
            let row_start = y * self.stride;
            for column in 0..columns {
                let x = at(column, columns, width);
                let offset = row_start + x * bpp;
                let pixel = [
                    self.pixels[offset],
                    self.pixels[offset + 1],
                    self.pixels[offset + 2],
                    self.pixels[offset + 3],
                ];
                colors.push(self.format.rgb(pixel));
            }
        }
        colors
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motion::{self, Motion};

    fn frame<'a>(
        width: u32,
        height: u32,
        stride: usize,
        format: PixelFormat,
        orientation: Orientation,
        already_upright: bool,
        pixels: &'a [u8],
    ) -> ExternalFrame<'a> {
        ExternalFrame {
            screen: 0,
            width,
            height,
            stride,
            format,
            orientation,
            already_upright,
            pixels,
            captured_ns: None,
        }
    }

    #[test]
    fn validates_dimensions_stride_and_buffer_length() {
        let pixels = vec![0u8; 4 * 4 * 4];
        assert!(
            frame(
                4,
                4,
                16,
                PixelFormat::Rgba8,
                Orientation::Portrait,
                true,
                &pixels
            )
            .is_valid()
        );
        assert!(
            !frame(
                0,
                4,
                16,
                PixelFormat::Rgba8,
                Orientation::Portrait,
                true,
                &pixels
            )
            .is_valid()
        );
        assert!(
            !frame(
                4,
                0,
                16,
                PixelFormat::Rgba8,
                Orientation::Portrait,
                true,
                &pixels
            )
            .is_valid()
        );
        // Stride smaller than row bytes.
        assert!(
            !frame(
                4,
                4,
                12,
                PixelFormat::Rgba8,
                Orientation::Portrait,
                true,
                &pixels
            )
            .is_valid()
        );
        // Buffer shorter than height * stride.
        assert!(
            !frame(
                4,
                4,
                20,
                PixelFormat::Rgba8,
                Orientation::Portrait,
                true,
                &pixels
            )
            .is_valid()
        );
        // Padded stride with sufficient buffer.
        let padded = vec![0u8; 4 * 20];
        assert!(
            frame(
                4,
                4,
                20,
                PixelFormat::Bgra8,
                Orientation::Portrait,
                true,
                &padded
            )
            .is_valid()
        );
    }

    #[test]
    fn already_upright_preserves_logical_geometry_and_uses_identity_draw() {
        let pixels = vec![0u8; 24 * 10 * 4];
        let upright = frame(
            24,
            10,
            24 * 4,
            PixelFormat::Rgba8,
            Orientation::LandscapeRight,
            true,
            &pixels,
        );
        assert_eq!(
            upright.geometry(),
            Geometry {
                screen: 0,
                width: 24,
                height: 10,
                orientation: Orientation::LandscapeRight,
            }
        );
        assert_eq!(upright.draw_orientation(), Orientation::Portrait);

        let rotated = frame(
            10,
            24,
            10 * 4,
            PixelFormat::Bgra8,
            Orientation::LandscapeRight,
            false,
            &pixels,
        );
        assert_eq!(
            rotated.geometry(),
            Geometry {
                screen: 0,
                width: 24,
                height: 10,
                orientation: Orientation::LandscapeRight,
            }
        );
        assert_eq!(rotated.draw_orientation(), Orientation::LandscapeRight);
    }

    #[test]
    fn motion_sampling_respects_pixel_format_and_stride() {
        // 2x2 image with 4 bytes of padding per row (stride = 12).
        let mut rgba = vec![0u8; 2 * 12];
        // (0,0) = red, (1,0) = green, (0,1) = blue, (1,1) = white.
        rgba[0..4].copy_from_slice(&[255, 0, 0, 255]);
        rgba[4..8].copy_from_slice(&[0, 255, 0, 255]);
        rgba[12..16].copy_from_slice(&[0, 0, 255, 255]);
        rgba[16..20].copy_from_slice(&[255, 255, 255, 255]);

        let mut bgra = vec![0u8; 2 * 12];
        bgra[0..4].copy_from_slice(&[0, 0, 255, 255]);
        bgra[4..8].copy_from_slice(&[0, 255, 0, 255]);
        bgra[12..16].copy_from_slice(&[255, 0, 0, 255]);
        bgra[16..20].copy_from_slice(&[255, 255, 255, 255]);

        let f_rgba = frame(
            2,
            2,
            12,
            PixelFormat::Rgba8,
            Orientation::Portrait,
            true,
            &rgba,
        );
        let f_bgra = frame(
            2,
            2,
            12,
            PixelFormat::Bgra8,
            Orientation::Portrait,
            true,
            &bgra,
        );
        assert_eq!(
            f_rgba.sample_motion(2, 2),
            vec![[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]]
        );
        assert_eq!(f_rgba.sample_motion(2, 2), f_bgra.sample_motion(2, 2));

        // Motion transitions out of rest when the whole frame changes color.
        let mut motion = Motion::default();
        let black = vec![0u8; 16 * 16 * 4];
        let white = vec![255u8; 16 * 16 * 4];
        let f0 = frame(
            16,
            16,
            64,
            PixelFormat::Rgba8,
            Orientation::Portrait,
            true,
            &black,
        );
        let f1 = frame(
            16,
            16,
            64,
            PixelFormat::Rgba8,
            Orientation::Portrait,
            true,
            &white,
        );
        motion.see(&f0.sample_motion(motion::COLUMNS, motion::ROWS), 0);
        assert!(motion.is_at_rest(0));
        motion.see(&f1.sample_motion(motion::COLUMNS, motion::ROWS), 16_000_000);
        assert!(!motion.is_at_rest(50_000_000));
        assert!(motion.is_at_rest(200_000_000));
    }
}
