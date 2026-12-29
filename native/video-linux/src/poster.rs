//! Picks one frame that represents a video and turns it into pixels.

use std::{ops::Deref, sync::atomic::AtomicBool};

use visual_manager_core::{cache::Picture, geometry::Turn};

use crate::{
    Film, MAX_FRAME_PIXELS, MediaError, Orientation, Pixels, Probe, Stage,
    color::{self, Converter},
    ffi::{Cut, Frame, Handle},
    proceed,
};

/// Keyframes to try, as parts of the duration. Films start with a black screen and
/// logos, and end with credits.
const PLACES: [f64; 5] = [0.1, 0.25, 0.4, 0.6, 0.0];
/// Frames decoded in a row when no keyframe is of use, as in a short clip that
/// fades in from its only one.
const MAX_RUN: usize = 64;
/// Frames in front of a cut that are decoded because later ones refer to them.
/// Encoders place a keyframe every few seconds; this is 40 seconds.
const MAX_HIDDEN: usize = 1_200;
/// Keyframes tried after that in a file without an index, one after another.
const MAX_WALK: usize = 16;
/// Most frames that are decoded for a poster. Hidden ones count twice, because they
/// are looked at again if nothing else is there.
pub const MAX_DECODED: usize = PLACES.len() + MAX_RUN + 2 * MAX_HIDDEN + MAX_WALK;

/// How far a size may be from that of the frame. More is a mistake in the file.
const STRETCH: std::ops::RangeInclusive<f64> = 0.2..=5.0;

/// The size after shrinking to a longest side of `max_pixel`.
pub fn fit(width: u32, height: u32, max_pixel: u32) -> (u32, u32) {
    let longest = width.max(height).max(1);
    let side = max_pixel.clamp(1, longest);
    let scale = |value: u32| {
        ((u64::from(value) * u64::from(side) + u64::from(longest) / 2) / u64::from(longest)).max(1)
            as u32
    };
    (scale(width), scale(height))
}

/// The size with square pixels of a frame whose pixels have this shape. The height
/// stays, as on macOS.
pub fn square(size: (u32, u32), [across, down]: [i32; 2]) -> (u32, u32) {
    if across <= 0 || down <= 0 {
        return size;
    }
    let stretch = f64::from(across) / f64::from(down);
    let width = (f64::from(size.0) * stretch).round().max(1.0) as u32;
    let is_too_large = u64::from(width) * u64::from(size.1) > MAX_FRAME_PIXELS;
    match STRETCH.contains(&stretch) && !is_too_large {
        true => (width, size.1),
        false => size,
    }
}

/// What the first two columns of a display matrix do, to the nearest right angle.
pub fn orientation([a, b, c, d]: [i32; 4]) -> Orientation {
    if a == 0 && b == 0 {
        return Orientation::default();
    }
    let area = i64::from(a) * i64::from(d) - i64::from(b) * i64::from(c);
    let mirrored = area < 0;
    let sign = if mirrored { -1.0 } else { 1.0 };
    let angle = (f64::from(b) * sign).atan2(f64::from(a) * sign);
    let quarters = (angle / std::f64::consts::FRAC_PI_2)
        .round()
        .rem_euclid(4.0);
    Orientation {
        turn: Turn::ALL[quarters as usize % 4],
        mirrored,
    }
}

/// Puts tight rows of pixels upright.
fn upright(width: u32, height: u32, mut bgra: Vec<u8>, orientation: Orientation) -> Picture {
    if orientation.mirrored {
        let pixels = bgra.as_chunks_mut::<4>().0;
        for row in pixels.chunks_exact_mut(width as usize) {
            row.reverse();
        }
    }
    match orientation.turn {
        Turn::None => Picture {
            width,
            height,
            bgra,
        },
        turn => Picture::turned(width, height, &bgra, turn),
    }
}

/// Turns decoded frames into upright pictures of one size, for posters and playback.
pub struct Finisher {
    /// Of the scaled frame, before it is turned.
    size: (u32, u32),
    orientation: Orientation,
    converter: Converter,
}

impl Finisher {
    /// `turn` comes on top of what the file asks for.
    pub fn new(probe: &Probe, max_pixel: u32, turn: Turn) -> Self {
        let upright = fit(probe.width, probe.height, max_pixel);
        let Orientation {
            turn: first,
            mirrored,
        } = probe.orientation;
        Self {
            size: first.sides(upright),
            orientation: Orientation {
                turn: first.and(turn),
                mirrored,
            },
            converter: Converter::new(probe.color),
        }
    }

    /// The last decoded frame, or another one, as it is to be shown.
    pub fn run<C: Deref<Target = AtomicBool>>(
        &self,
        handle: &mut Handle<C>,
        frame: Option<&Frame>,
    ) -> Result<Picture, MediaError> {
        let (width, height) = self.size;
        let (colors, full_range) = (color::matrix(&handle.info), handle.info.full_range != 0);
        let (rows, stride) = handle.picture(frame, self.size, colors, full_range)?;
        let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
        for row in rows.chunks_exact(stride) {
            bgra.extend_from_slice(&row[..width as usize * 4]);
        }
        self.converter.run(&mut bgra);
        for pixel in bgra.as_chunks_mut::<4>().0 {
            // A few kinds of ProRes have holes, which macOS does not show either.
            pixel[3] = 255;
        }
        Ok(upright(width, height, bgra, self.orientation))
    }
}

pub fn choose(
    film: &Film<&AtomicBool>,
    max_pixel: u32,
    reached: &mut dyn FnMut(Stage),
) -> Result<Pixels, MediaError> {
    // The first handle leaves enough for the second to begin again.
    let (handle, probe) = film.open(film.budget / 2, Cut::Hide)?;
    let mut search = Search {
        cancelled: film.cancelled,
        finisher: Finisher::new(&probe, max_pixel, Turn::None),
        reached,
        best: None,
        problem: None,
    };
    let picture = search.run(film, handle, &probe)?;
    Ok(Pixels {
        width: picture.width,
        height: picture.height,
        bgra: picture.bgra,
        fingerprint: probe.fingerprint,
    })
}

struct Search<'a> {
    cancelled: &'a AtomicBool,
    finisher: Finisher,
    reached: &'a mut dyn FnMut(Stage),
    best: Option<(u32, Picture)>,
    /// Why some part of the file gave no picture.
    problem: Option<MediaError>,
}

type Open<'a> = Handle<&'a AtomicBool>;

impl Search<'_> {
    fn run(
        &mut self,
        film: &Film<&AtomicBool>,
        mut handle: Open,
        probe: &Probe,
    ) -> Result<Picture, MediaError> {
        let places = self.places(&mut handle, probe);
        let (is_enough, mut has_index) = self.go_on(places)?.unwrap_or((false, true));
        // Going back to the start can mean to read all of a file without an index.
        drop(handle);
        let mut hidden = 0;
        if !is_enough {
            has_index &= probe.duration.is_some();
            let again = film.open(film.budget, Cut::Hide);
            if let Some((mut handle, _)) = self.go_on(again)? {
                let run = self.beginning(&mut handle, !has_index, &mut hidden);
                self.go_on(run)?;
            }
        }
        // Everything was decoded and nothing shown: the edit lies within one frame.
        if self.best.is_none() && self.problem.is_none() && hidden > 0 {
            let still = film
                .open(film.budget, Cut::Show)
                .and_then(|(mut handle, _)| self.still(&mut handle));
            self.go_on(still)?;
        }
        let nothing = self.problem.unwrap_or(MediaError::Unsupported);
        self.best.take().map(|(_, picture)| picture).ok_or(nothing)
    }

    /// Remembers a problem that does not spoil the rest of the file.
    fn go_on<T>(&mut self, result: Result<T, MediaError>) -> Result<Option<T>, MediaError> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error @ (MediaError::Cancelled | MediaError::Unavailable(_))) => Err(error),
            Err(error) => {
                self.problem = Some(error);
                Ok(None)
            }
        }
    }

    /// Tries keyframes all over the film. Returns whether one is good enough, and
    /// whether there is an index to find them with.
    fn places(&mut self, handle: &mut Open, probe: &Probe) -> Result<(bool, bool), MediaError> {
        let Some(length) = probe.duration else {
            return Ok((false, false));
        };
        let mut tried = Vec::new();
        for place in PLACES {
            // One damaged place does not spoil the others.
            let after = length.mul_f64(place).as_nanos();
            let result = self.place(handle, i64::try_from(after).unwrap_or(0), &mut tried);
            match self.go_on(result)? {
                Some(Place::Enough) => return Ok((true, true)),
                Some(Place::NotIndexed) => return Ok((false, false)),
                Some(Place::Dull) => {}
                None if self.problem == Some(MediaError::TooLarge) => break,
                None => {}
            }
        }
        Ok((false, true))
    }

    fn place(
        &mut self,
        handle: &mut Open,
        after_ns: i64,
        tried: &mut Vec<i64>,
    ) -> Result<Place, MediaError> {
        proceed(self.cancelled)?;
        if !handle.seek(after_ns)? {
            return Ok(Place::NotIndexed);
        }
        let Some(packet) = handle.packet(false)? else {
            return Ok(Place::Dull);
        };
        (self.reached)(Stage::Packet);
        if packet.is_hidden || !packet.is_key || tried.contains(&packet.time_ns) {
            return Ok(Place::Dull);
        }
        tried.push(packet.time_ns);
        handle.send(true)?;
        Ok(match self.frames(handle)? {
            true => Place::Enough,
            false => Place::Dull,
        })
    }

    /// Decodes from the start, first everything and then, with `walk`, keyframes.
    /// Counts what an edit cut away.
    fn beginning(
        &mut self,
        handle: &mut Open,
        walk: bool,
        hidden: &mut usize,
    ) -> Result<(), MediaError> {
        let mut shown = 0;
        while shown < MAX_RUN {
            let Some(packet) = self.packet(handle, false)? else {
                handle.drain()?;
                self.frames(handle)?;
                return Ok(());
            };
            match packet.is_hidden {
                true => *hidden += 1,
                false => shown += 1,
            }
            if *hidden > MAX_HIDDEN {
                return Err(MediaError::TooLarge);
            }
            handle.send(false)?;
            if self.frames(handle)? {
                return Ok(());
            }
        }
        let mut walked = 0;
        while walk && walked < MAX_WALK {
            let Some(packet) = self.packet(handle, true)? else {
                break;
            };
            if !packet.is_key || packet.is_hidden {
                continue;
            }
            walked += 1;
            handle.send(true)?;
            if self.frames(handle)? {
                break;
            }
        }
        Ok(())
    }

    /// Finds the frame that is on screen when the film starts, and stays.
    fn still(&mut self, handle: &mut Open) -> Result<(), MediaError> {
        for _ in 0..MAX_HIDDEN {
            let Some(packet) = self.packet(handle, false)? else {
                break;
            };
            handle.send(false)?;
            while let Some(time_ns) = handle.frame()? {
                (self.reached)(Stage::Decoded);
                if time_ns > 0 {
                    return Ok(());
                }
                self.best = Some((0, self.picture(handle)?));
            }
            if packet.time_ns > 0 {
                break;
            }
        }
        handle.drain()?;
        while let Some(time_ns) = handle.frame()? {
            if time_ns > 0 {
                break;
            }
            self.best = Some((0, self.picture(handle)?));
        }
        Ok(())
    }

    fn packet(
        &mut self,
        handle: &mut Open,
        only_keys: bool,
    ) -> Result<Option<crate::ffi::Packet>, MediaError> {
        proceed(self.cancelled)?;
        let packet = handle.packet(only_keys)?;
        if packet.is_some() {
            (self.reached)(Stage::Packet);
        }
        Ok(packet)
    }

    /// Looks at all frames that the decoder has. Returns whether one is good enough.
    fn frames(&mut self, handle: &mut Open) -> Result<bool, MediaError> {
        while handle.frame()?.is_some() {
            (self.reached)(Stage::Decoded);
            proceed(self.cancelled)?;
            let picture = self.picture(handle)?;
            let interest = interest(&picture.bgra);
            if self.best.as_ref().is_none_or(|(most, _)| interest > *most) {
                self.best = Some((interest, picture));
            }
            if interest >= ENOUGH {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The last decoded frame as it is to be shown.
    fn picture(&self, handle: &mut Open) -> Result<Picture, MediaError> {
        self.finisher.run(handle, None)
    }
}

enum Place {
    Enough,
    Dull,
    /// Going there would mean to read everything in front of it.
    NotIndexed,
}

/// A picture with this much contrast is shown without looking further.
const ENOUGH: u32 = 12;

/// The standard deviation of the brightness, or zero for a picture that is almost
/// black.
fn interest(bgra: &[u8]) -> u32 {
    let pixels = bgra.as_chunks::<4>().0;
    let step = (pixels.len() / 4096).max(1);
    let (mut count, mut sum, mut squares) = (0_u64, 0_u64, 0_u64);
    for [blue, green, red, _] in pixels.iter().step_by(step) {
        let light = (u64::from(*blue) + 5 * u64::from(*green) + 2 * u64::from(*red)) / 8;
        count += 1;
        sum += light;
        squares += light * light;
    }
    let mean = sum / count.max(1);
    let variance = (squares / count.max(1)).saturating_sub(mean * mean);
    match mean {
        0..12 => 0,
        _ => variance.isqrt() as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_eight_orientations_put_the_right_corner_on_top() {
        // One pixel for each corner: 1 2 above 3 4.
        let corners: Vec<u8> = (1..=4).flat_map(|corner| [corner; 4]).collect();
        // Columns of the matrix say where the x and the y axis point, y downwards.
        for (matrix, expected) in [
            ([1, 0, 0, 1], [1, 2, 3, 4]),
            ([0, 1, -1, 0], [3, 1, 4, 2]),
            ([-1, 0, 0, -1], [4, 3, 2, 1]),
            ([0, -1, 1, 0], [2, 4, 1, 3]),
            ([-1, 0, 0, 1], [2, 1, 4, 3]),
            ([1, 0, 0, -1], [3, 4, 1, 2]),
            ([0, 1, 1, 0], [1, 3, 2, 4]),
            ([0, -1, -1, 0], [4, 2, 3, 1]),
        ] {
            let matrix = matrix.map(|value: i32| value << 16);
            let picture = upright(2, 2, corners.clone(), orientation(matrix));
            let found: Vec<u8> = picture.bgra.iter().step_by(4).copied().collect();
            assert_eq!(found, expected, "{matrix:?}");
        }
        // Not a turn at all.
        assert_eq!(orientation([0; 4]), Orientation::default());
    }

    #[test]
    fn a_shape_that_no_pixel_could_have_is_not_believed() {
        assert_eq!(square((352, 288), [16, 11]), (512, 288));
        for shape in [[0, 1], [1, 0], [-1, 1], [1, 100], [i32::MAX, 1]] {
            assert_eq!(square((352, 288), shape), (352, 288), "{shape:?}");
        }
        assert_eq!(square((8192, 4608), [2, 1]), (8192, 4608));
    }
}
