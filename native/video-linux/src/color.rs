//! From the colors of a video to sRGB.

use crate::ffi::Info;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Primaries {
    Unspecified,
    /// SMPTE C, for 525 lines.
    Bt601,
    /// EBU Tech 3213, for 625 lines.
    Bt601Pal,
    Bt709,
    DisplayP3,
    Bt2020,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Transfer {
    Unspecified,
    /// The curve shared by BT.601, BT.709 and SDR BT.2020.
    Bt709,
    Srgb,
    /// SMPTE ST 2084, the curve of HDR10 and most Dolby Vision.
    Pq,
    Hlg,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Matrix {
    Unspecified,
    Bt601,
    Bt709,
    Bt2020,
    Other,
}

/// What the file says about its colors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub primaries: Primaries,
    pub transfer: Transfer,
    pub matrix: Matrix,
    /// Black is 0 and not 16. False when the file does not say.
    pub full_range: bool,
}

impl Color {
    /// From the numbers of ISO/IEC 23091-2, which FFmpeg uses as well.
    pub(crate) fn new(info: &Info) -> Self {
        Self {
            primaries: match info.primaries {
                0 | 2 => Primaries::Unspecified,
                1 => Primaries::Bt709,
                5 | 22 => Primaries::Bt601Pal,
                6 | 7 => Primaries::Bt601,
                9 => Primaries::Bt2020,
                12 => Primaries::DisplayP3,
                _ => Primaries::Other,
            },
            transfer: match info.transfer {
                0 | 2 => Transfer::Unspecified,
                // 11 is xvYCC, which is the same for all colors of BT.709.
                1 | 6 | 11 | 14 | 15 => Transfer::Bt709,
                13 => Transfer::Srgb,
                16 => Transfer::Pq,
                18 => Transfer::Hlg,
                _ => Transfer::Other,
            },
            matrix: match info.colors {
                2 => Matrix::Unspecified,
                1 => Matrix::Bt709,
                5 | 6 => Matrix::Bt601,
                9 | 10 => Matrix::Bt2020,
                _ => Matrix::Other,
            },
            full_range: info.full_range != 0,
        }
    }

    pub fn is_hdr(&self) -> bool {
        matches!(self.transfer, Transfer::Pq | Transfer::Hlg)
    }
}

/// The matrix that the scaler should use, as a number of ISO/IEC 23091-2.
pub fn matrix(info: &Info) -> i32 {
    const BT709: i32 = 1;
    const BT601: i32 = 6;
    const BT2020: i32 = 9;
    match info.colors {
        // FCC and SMPTE 240M are the other two that the scaler knows.
        known @ (BT709 | 4 | 5 | BT601 | 7 | BT2020) => known,
        10 => BT2020,
        // Nobody says so in high definition, because everybody uses BT.709.
        _ if info.width >= 1280 || info.height > 576 => BT709,
        _ => BT601,
    }
}

type Rows = [[f32; 3]; 3];

/// Converts pixels to sRGB.
pub enum Converter {
    /// Level by level.
    Curve(Box<[u8; 256]>),
    /// To linear light, to the primaries of sRGB and to its curve.
    Primaries {
        linear: Box<[f32; 256]>,
        rows: Rows,
        encoded: Box<[u8]>,
    },
}

impl Converter {
    pub fn new(color: Color) -> Self {
        let linear: [f32; 256] = std::array::from_fn(|level| {
            let value = level as f32 / 255.0;
            match color.transfer {
                Transfer::Srgb => srgb_to_linear(value),
                // What CoreVideo does with BT.709, so that a workspace looks the same
                // on both systems. The curve of the standard is that of a camera, and
                // makes shadows lighter than any display does.
                _ => value.powf(1.961),
            }
        });
        // From linear red, green and blue to the same, with D65 as white in both.
        let rows = match color.primaries {
            Primaries::Bt601 => [
                [0.9395, 0.0502, 0.0103],
                [0.0178, 0.9658, 0.0164],
                [-0.0016, -0.0044, 1.0060],
            ],
            Primaries::Bt601Pal => [
                [1.0440, -0.0440, 0.0],
                [0.0, 1.0, 0.0],
                [0.0, 0.0118, 0.9882],
            ],
            Primaries::DisplayP3 => [
                [1.2249, -0.2249, 0.0],
                [-0.0420, 1.0420, 0.0],
                [-0.0196, -0.0786, 1.0982],
            ],
            Primaries::Bt2020 => [
                [1.6605, -0.5877, -0.0728],
                [-0.1246, 1.1330, -0.0084],
                [-0.0182, -0.1006, 1.1188],
            ],
            Primaries::Unspecified | Primaries::Bt709 | Primaries::Other => {
                return Self::Curve(Box::new(linear.map(linear_to_srgb)));
            }
        };
        const STEPS: usize = 8192;
        Self::Primaries {
            linear: Box::new(linear),
            rows,
            encoded: (0..=STEPS)
                .map(|step| linear_to_srgb(step as f32 / STEPS as f32))
                .collect(),
        }
    }

    pub fn run(&self, bgra: &mut [u8]) {
        let pixels = bgra.as_chunks_mut::<4>().0;
        match self {
            Self::Curve(curve) => {
                for [blue, green, red, _] in pixels {
                    [*red, *green, *blue] =
                        [*red, *green, *blue].map(|level| curve[usize::from(level)]);
                }
            }
            Self::Primaries {
                linear,
                rows,
                encoded,
            } => {
                let last = encoded.len() - 1;
                let encode = |value: f32| {
                    let step = value.clamp(0.0, 1.0) * last as f32 + 0.5;
                    encoded[(step as usize).min(last)]
                };
                for [blue, green, red, _] in pixels {
                    let from = [*red, *green, *blue].map(|level| linear[usize::from(level)]);
                    [*red, *green, *blue] = rows
                        .map(|row| encode(row[0] * from[0] + row[1] * from[1] + row[2] * from[2]));
                }
            }
        }
    }
}

fn srgb_to_linear(value: f32) -> f32 {
    match value <= 0.04045 {
        true => value / 12.92,
        false => ((value + 0.055) / 1.055).powf(2.4),
    }
}

/// Rounded to a level of 8 bits.
fn linear_to_srgb(value: f32) -> u8 {
    let level = match value <= 0.003_130_8 {
        true => value * 12.92,
        false => 1.055 * value.powf(1.0 / 2.4) - 0.055,
    };
    (level * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn converted(primaries: Primaries, transfer: Transfer, rgb: [u8; 3]) -> [u8; 3] {
        let color = Color {
            primaries,
            transfer,
            matrix: Matrix::Bt709,
            full_range: false,
        };
        let mut bgra = [rgb[2], rgb[1], rgb[0], 255];
        Converter::new(color).run(&mut bgra);
        [bgra[2], bgra[1], bgra[0]]
    }

    #[test]
    fn levels_become_those_that_macos_shows() {
        for (level, shown) in [
            (0, 0),
            (32, 35),
            (64, 73),
            (128, 139),
            (160, 169),
            (192, 198),
        ] {
            let gray = converted(Primaries::Bt709, Transfer::Bt709, [level; 3]);
            assert!(gray[0].abs_diff(shown) <= 1, "{level}: {gray:?}");
        }
        let kept = [3, 77, 250];
        assert_eq!(converted(Primaries::Bt709, Transfer::Srgb, kept), kept);
        assert_eq!(
            converted(Primaries::Bt709, Transfer::Bt709, [255; 3]),
            [255; 3]
        );
    }

    #[test]
    fn other_primaries_keep_white_and_gray() {
        for primaries in [
            Primaries::Bt601,
            Primaries::Bt601Pal,
            Primaries::DisplayP3,
            Primaries::Bt2020,
        ] {
            for level in [0, 32, 128, 255] {
                let gray = converted(primaries, Transfer::Bt709, [level; 3]);
                let same = converted(Primaries::Bt709, Transfer::Bt709, [level; 3]);
                let near = |(a, b): (&u8, &u8)| a.abs_diff(*b) <= 1;
                assert!(gray.iter().zip(&same).all(near), "{primaries:?}: {gray:?}");
            }
        }
        // Outside of sRGB, so it becomes the strongest there is.
        let green = converted(Primaries::DisplayP3, Transfer::Bt709, [0, 255, 0]);
        assert_eq!(green, [0, 255, 0]);
    }

    #[test]
    fn a_video_without_a_matrix_gets_that_of_its_size() {
        let of = |width, height, colors| {
            matrix(&Info {
                width,
                height,
                colors,
                ..Info::default()
            })
        };
        assert_eq!([of(720, 576, 2), of(720, 480, 2)], [6, 6]);
        assert_eq!(
            [of(1280, 720, 2), of(1080, 1920, 2), of(960, 720, 2)],
            [1; 3]
        );
        assert_eq!(
            [of(320, 192, 1), of(1920, 1080, 5), of(1920, 1080, 10)],
            [1, 5, 9]
        );
    }
}
