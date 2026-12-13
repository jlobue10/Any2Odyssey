//! Interleaving a left/right pair for a slanted lenticular panel.
//!
//! A lenticular sheet shows each eye a different set of subpixels: which eye
//! a subpixel belongs to depends only on where it sits under its lens. This
//! module assigns every red, green and blue subpixel of the panel to the left
//! or the right image from three numbers that describe the sheet as the
//! viewer sees it: the lens period along a row, how far the lenses move
//! sideways from one row to the next, and a phase.
//!
//! The model is the textbook one for two views; it is not Samsung's weaver.
//! There is no eye tracking: the picture is right for one head position, and
//! the phase moves it. The numbers come from the user's own calibration
//! (the pattern in [`calibration_pattern`] makes errors visible), and nothing
//! here switches the panel's lens on.

use image::{Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::resample::{resize_into, Part};

/// The lens sheet as seen from the viewer's seat, in panel pixels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Lens {
    /// Lens period along a pixel row, in pixels.
    pub pitch: f64,
    /// Pixels the lenses move to the right from one row to the next row
    /// down. Negative for lenses that lean the other way.
    pub slant: f64,
    /// Where the left view starts under a lens, as a fraction of the period.
    /// Half a period exchanges the eyes.
    pub offset: f64,
    /// Subpixels run blue, green, red from left to right instead of red,
    /// green, blue.
    pub bgr: bool,
}

/// Limits of [`Lens::pitch`]: under two subpixels there is nothing to split
/// between two eyes.
pub const PITCH_RANGE: (f64, f64) = (0.7, 64.0);
/// Limits of [`Lens::slant`].
pub const SLANT_RANGE: (f64, f64) = (-2.0, 2.0);

impl Default for Lens {
    /// A coarse starting point for the calibration screen, not a calibration.
    fn default() -> Lens {
        Lens {
            pitch: 5.4,
            slant: 0.3,
            offset: 0.0,
            bgr: false,
        }
    }
}

impl Lens {
    /// The same lens with every number inside its limits, so values typed by
    /// hand or read from a file can never stall or divide by zero.
    pub fn sanitized(self) -> Lens {
        let fallback = Lens::default();
        let within = |value: f64, range: (f64, f64), fallback: f64| {
            if value.is_finite() {
                value.clamp(range.0, range.1)
            } else {
                fallback
            }
        };
        Lens {
            pitch: within(self.pitch, PITCH_RANGE, fallback.pitch),
            slant: within(self.slant, SLANT_RANGE, fallback.slant),
            offset: if self.offset.is_finite() {
                self.offset.rem_euclid(1.0)
            } else {
                fallback.offset
            },
            bgr: self.bgr,
        }
    }

    /// Whether the subpixel of colour `channel` (0 red, 1 green, 2 blue) in
    /// panel pixel (`x`, `y`) is seen by the right eye.
    pub fn is_right(&self, x: i64, y: i64, channel: usize) -> bool {
        Row::new(self, y).is_right(x, channel)
    }
}

/// One pixel row of a lens: everything about the row worked out once.
struct Row {
    base: f64,
    per_subpixel: f64,
    bgr: bool,
}

impl Row {
    fn new(lens: &Lens, y: i64) -> Row {
        Row {
            base: lens.offset - lens.slant * y as f64 / lens.pitch,
            per_subpixel: 1.0 / (3.0 * lens.pitch),
            bgr: lens.bgr,
        }
    }

    fn is_right(&self, x: i64, channel: usize) -> bool {
        let slot = if self.bgr { 2 - channel } else { channel };
        // The centre of the subpixel, counted in subpixels from the left
        // edge of the panel. Multiplied out each time, never accumulated, so
        // the last column is as exact as the first.
        let position = (3 * x + slot as i64) as f64 + 0.5;
        let phase = self.base + position * self.per_subpixel;
        fraction(phase) >= 0.5
    }
}

/// `phase - phase.floor()`, the same value, without the call into the maths
/// library that `floor` is in a build for any x86-64 processor: this is
/// asked for every subpixel of the panel, 25 million times for one picture.
/// Cutting towards zero is one instruction; below zero it lands one above
/// the floor, which the `+ 1.0` makes up for (the difference to the whole
/// number is exact either way, so the one rounding is the same one).
#[inline]
fn fraction(phase: f64) -> f64 {
    // Beyond this every value is whole, or not a number.
    if phase.is_nan() || phase.abs() >= 4_503_599_627_370_496.0 {
        return phase - phase.floor();
    }
    let part = phase - (phase as i64) as f64;
    if part < 0.0 {
        part + 1.0
    } else {
        part
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WeaveError {
    #[error("There is no picture to interleave.")]
    Empty,
    #[error("The left and right images must have the same size.")]
    SizeMismatch,
}

/// Interleave `left` and `right`, which must both be exactly as large as the
/// area they will cover on the panel. `origin` is the panel pixel under the
/// top left corner of that area, (0, 0) for a full-screen picture.
pub fn weave(
    left: &RgbaImage,
    right: &RgbaImage,
    lens: &Lens,
    origin: (i64, i64),
) -> Result<RgbaImage, WeaveError> {
    if left.width() == 0 || left.height() == 0 {
        return Err(WeaveError::Empty);
    }
    if left.dimensions() != right.dimensions() {
        return Err(WeaveError::SizeMismatch);
    }
    let lens = lens.sanitized();
    let mut out = RgbaImage::new(left.width(), left.height());
    let row_bytes = left.width() as usize * 4;
    let (left, right) = (left.as_raw(), right.as_raw());
    // Every row is woven by itself (a calibration key weaves the whole
    // panel again at each step), so the rows are shared out over threads.
    in_bands(&mut out, row_bytes, |first_row, band| {
        for (index, dst) in band.chunks_exact_mut(row_bytes).enumerate() {
            let y = first_row + index;
            let row = Row::new(&lens, origin.1 + y as i64);
            let of_row = y * row_bytes..(y + 1) * row_bytes;
            let pixels = dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(left[of_row.clone()].as_chunks::<4>().0)
                .zip(right[of_row].as_chunks::<4>().0);
            for (x, ((dst, l), r)) in pixels.enumerate() {
                let x = origin.0 + x as i64;
                for channel in 0..3 {
                    dst[channel] = if row.is_right(x, channel) {
                        r[channel]
                    } else {
                        l[channel]
                    };
                }
                dst[3] = 255;
            }
        }
    });
    Ok(out)
}

/// The rows of `out` in bands on as many threads as a picture of its size
/// is worth (`dibr::in_bands`).
fn in_bands(out: &mut RgbaImage, row_bytes: usize, weave: impl Fn(usize, &mut [u8]) + Sync) {
    let threads = crate::dibr::threads_for(out.width() as usize, out.height() as usize);
    crate::dibr::in_bands(out, row_bytes, threads, weave);
}

/// The calibration pattern: white for the left eye and black for the right.
/// With the lens on and the numbers right, the screen looks evenly bright
/// with the right eye closed and evenly dark with the left eye closed. Bands
/// mean pitch or slant is off; the wrong eye being bright means the offset
/// is half a period out.
pub fn calibration_pattern(width: u32, height: u32) -> (RgbaImage, RgbaImage) {
    (
        RgbaImage::from_pixel(width, height, Rgba([255, 255, 255, 255])),
        RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 255])),
    )
}

/// [`weave`] of the [`calibration_pattern`] for an area of `width` x
/// `height` panel pixels at `origin`, without making the two plain images
/// first: a subpixel is simply lit or dark by the eye it belongs to. The
/// pattern is woven again at every step of a calibration key.
pub fn weave_pattern(
    width: u32,
    height: u32,
    lens: &Lens,
    origin: (i64, i64),
) -> Result<RgbaImage, WeaveError> {
    if width == 0 || height == 0 {
        return Err(WeaveError::Empty);
    }
    let lens = lens.sanitized();
    let mut out = RgbaImage::new(width, height);
    let row_bytes = width as usize * 4;
    in_bands(&mut out, row_bytes, |first_row, band| {
        for (index, dst) in band.chunks_exact_mut(row_bytes).enumerate() {
            let row = Row::new(&lens, origin.1 + (first_row + index) as i64);
            for (x, dst) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let x = origin.0 + x as i64;
                for (channel, value) in dst[..3].iter_mut().enumerate() {
                    *value = if row.is_right(x, channel) { 0 } else { 255 };
                }
                dst[3] = 255;
            }
        }
    });
    Ok(out)
}

/// `image` scaled to fit a `width` x `height` area without distortion and
/// centred on black. `stretch_x` widens the image first: 2.0 for one eye of
/// a half-width pair, 1.0 otherwise.
pub fn fit(image: &RgbaImage, width: u32, height: u32, stretch_x: f64) -> RgbaImage {
    fit_part(Part::of(image, 0, image.width()), width, height, stretch_x)
}

/// [`fit`] for some columns of an image, so that one eye of a pair is
/// fitted from where it lies in the pair.
fn fit_part(part: Part<'_>, width: u32, height: u32, stretch_x: f64) -> RgbaImage {
    let mut canvas = RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 255]));
    let (part_w, part_h) = part.size();
    if part_w == 0 || part_h == 0 || width == 0 || height == 0 {
        return canvas;
    }
    let stretch = if stretch_x.is_finite() && stretch_x > 0.0 {
        stretch_x
    } else {
        1.0
    };
    let shown_w = part_w as f64 * stretch;
    let shown_h = part_h as f64;
    let scale = (width as f64 / shown_w).min(height as f64 / shown_h);
    let w = ((shown_w * scale).round() as u32).clamp(1, width);
    let h = ((shown_h * scale).round() as u32).clamp(1, height);
    // Resized row by row straight into the canvas, the rows shared out
    // over the cores, or copied where the size is its own (`resample`: the
    // bytes the image crate's triangle resize and replace gave, without a
    // whole resized picture in between).
    resize_into(
        &mut canvas,
        part,
        &[(width - w) / 2],
        (height - h) / 2,
        w,
        h,
    );
    canvas
}

/// The two eyes of a side-by-side `pair` (left eye in the left half), each
/// fitted to an area of `width` x `height` panel pixels; `stretch_x` is as
/// in [`fit`]. This is the part of [`weave_pair`] that does not depend on
/// the lens, so a caller that weaves the same picture again for other lens
/// numbers keeps it and calls [`weave`].
pub fn fit_pair(
    pair: &RgbaImage,
    width: u32,
    height: u32,
    stretch_x: f64,
) -> Result<(RgbaImage, RgbaImage), WeaveError> {
    if pair.width() < 2 || pair.height() == 0 || width == 0 || height == 0 {
        return Err(WeaveError::Empty);
    }
    let eye = pair.width() / 2;
    let fitted = |x: u32| fit_part(Part::of(pair, x, eye), width, height, stretch_x);
    let right_x = pair.width() - eye;
    // Each eye has a canvas of its own to make and fill, which for the
    // panel's size is a good part of the work: the two are made at the same
    // time where there are cores for it and the area is worth a thread.
    // (The rows of each are shared out over the cores besides.)
    if crate::dibr::threads_for(width as usize, height as usize) < 2 {
        return Ok((fitted(0), fitted(right_x)));
    }
    Ok(std::thread::scope(|scope| {
        let right = scope.spawn(|| fitted(right_x));
        let left = fitted(0);
        let right = right
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (left, right)
    }))
}

/// Interleave a side-by-side `pair` (left eye in the left half) for an area
/// of `width` x `height` panel pixels at `origin`. Each eye is fitted to the
/// area first; `stretch_x` is as in [`fit`].
pub fn weave_pair(
    pair: &RgbaImage,
    width: u32,
    height: u32,
    stretch_x: f64,
    lens: &Lens,
    origin: (i64, i64),
) -> Result<RgbaImage, WeaveError> {
    let (left, right) = fit_pair(pair, width, height, stretch_x)?;
    weave(&left, &right, lens, origin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::imageops;

    fn lens(pitch: f64, slant: f64, offset: f64) -> Lens {
        Lens {
            pitch,
            slant,
            offset,
            bgr: false,
        }
    }

    #[test]
    fn the_fraction_is_what_floor_gives() {
        let mut values = vec![
            0.0,
            -0.0,
            0.5,
            -0.5,
            1.0,
            -1.0,
            -3.0,
            1e-20,
            -1e-20,
            0.499_999_999_999_999_94,
            -0.500_000_000_000_000_1,
            123_456.75,
            -123_456.75,
            4_503_599_627_370_495.5,
            -4_503_599_627_370_495.5,
            4_503_599_627_370_496.0,
            1e300,
            -1e300,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        // And what a panel asks: every subpixel of a slanted row.
        let lens = lens(4.737, 0.21, -7.3);
        for y in [0i64, 1, 1079, 2159] {
            let row = Row::new(&lens, y);
            values.extend((0..3840 * 3).map(|i| row.base + (i as f64 + 0.5) * row.per_subpixel));
        }
        for phase in values {
            let (ours, floor) = (fraction(phase), phase - phase.floor());
            assert!(
                ours == floor || (ours.is_nan() && floor.is_nan()),
                "{phase}: {ours} {floor}"
            );
        }
        assert!(fraction(f64::NAN).is_nan());
    }

    /// The eye of each subpixel of row `y`, left to right, as a string.
    fn row(lens: &Lens, y: i64, pixels: i64) -> String {
        (0..pixels)
            .flat_map(|x| (0..3).map(move |c| (x, c)))
            .map(|(x, c)| if lens.is_right(x, y, c) { 'R' } else { 'L' })
            .collect()
    }

    #[test]
    fn a_two_pixel_lens_gives_each_eye_three_subpixels_in_turn() {
        // Six subpixels per lens: the first half left, the second half right.
        assert_eq!(row(&lens(2.0, 0.0, 0.0), 0, 4), "LLLRRRLLLRRR");
        // Half a period exchanges the eyes.
        assert_eq!(row(&lens(2.0, 0.0, 0.5), 0, 4), "RRRLLLRRRLLL");
        // A whole period changes nothing.
        assert_eq!(
            row(&lens(2.0, 0.0, 1.0).sanitized(), 0, 4),
            row(&lens(2.0, 0.0, 0.0), 0, 4)
        );
    }

    #[test]
    fn the_split_happens_inside_a_pixel_when_the_lens_asks_for_it() {
        // One pixel per lens: red is left, blue is right, green sits on the
        // boundary (its centre is exactly half way) and goes right.
        assert_eq!(row(&lens(1.0, 0.0, 0.0), 0, 2), "LRRLRR");
        let white = RgbaImage::from_pixel(2, 1, Rgba([255, 255, 255, 255]));
        let black = RgbaImage::from_pixel(2, 1, Rgba([0, 0, 0, 255]));
        let woven = weave(&white, &black, &lens(1.0, 0.0, 0.0), (0, 0)).unwrap();
        assert_eq!(woven.get_pixel(0, 0).0, [255, 0, 0, 255]);
        // A blue-green-red panel has the subpixels in the opposite order.
        let bgr = Lens {
            bgr: true,
            ..lens(1.0, 0.0, 0.0)
        };
        let woven = weave(&white, &black, &bgr, (0, 0)).unwrap();
        assert_eq!(woven.get_pixel(0, 0).0, [0, 0, 255, 255]);
    }

    #[test]
    fn slant_moves_the_pattern_sideways_row_by_row() {
        // One pixel of slant per row: row 1 is row 0 moved one pixel right.
        let slanted = lens(2.0, 1.0, 0.0);
        let first = row(&slanted, 0, 6);
        let second = row(&slanted, 1, 6);
        assert_eq!(&second[3..], &first[..first.len() - 3]);
        // A slant the other way moves it left.
        let other = lens(2.0, -1.0, 0.0);
        let second = row(&other, 1, 6);
        assert_eq!(&second[..second.len() - 3], &first[3..]);
        // And a third of a pixel per row moves it one subpixel.
        let fine = lens(2.0, 1.0 / 3.0, 0.0);
        let third = row(&fine, 3, 6);
        assert_eq!(&third[3..], &first[..first.len() - 3]);
    }

    #[test]
    fn the_far_edge_of_a_4k_row_is_as_exact_as_the_near_edge() {
        // 5.4 pixels per lens repeats every 27 pixels (five lenses), so
        // pixel 3834 = 27 * 142 must look exactly like pixel 0.
        let l = lens(5.4, 0.0, 0.0);
        for x in 0..6 {
            for c in 0..3 {
                assert_eq!(l.is_right(x, 0, c), l.is_right(x + 3834, 0, c), "{x} {c}");
            }
        }
        // Both eyes get half of the subpixels over a whole number of lenses.
        let right = row(&l, 0, 27).matches('R').count();
        assert!((39..=42).contains(&right), "{right} of 81");
    }

    #[test]
    fn a_window_away_from_the_corner_continues_the_panel_pattern() {
        let l = lens(5.4, 0.29, 0.13);
        let left = RgbaImage::from_pixel(40, 30, Rgba([255, 255, 255, 255]));
        let right = RgbaImage::from_pixel(40, 30, Rgba([0, 0, 0, 255]));
        let full = weave(&left, &right, &l, (0, 0)).unwrap();
        let part_l = RgbaImage::from_pixel(10, 8, Rgba([255, 255, 255, 255]));
        let part_r = RgbaImage::from_pixel(10, 8, Rgba([0, 0, 0, 255]));
        let part = weave(&part_l, &part_r, &l, (17, 9)).unwrap();
        for (x, y, pixel) in part.enumerate_pixels() {
            assert_eq!(pixel, full.get_pixel(x + 17, y + 9), "{x},{y}");
        }
    }

    #[test]
    fn each_subpixel_comes_from_the_image_of_its_eye() {
        let left = RgbaImage::from_fn(6, 2, |x, y| Rgba([10 + x as u8, 20 + y as u8, 30, 7]));
        let right = RgbaImage::from_fn(6, 2, |x, y| Rgba([110 + x as u8, 120 + y as u8, 130, 9]));
        let l = lens(1.7, 0.4, 0.2);
        let woven = weave(&left, &right, &l, (0, 0)).unwrap();
        for (x, y, pixel) in woven.enumerate_pixels() {
            for c in 0..3 {
                let from = if l.is_right(x as i64, y as i64, c) {
                    right.get_pixel(x, y)
                } else {
                    left.get_pixel(x, y)
                };
                assert_eq!(pixel.0[c], from.0[c]);
            }
            assert_eq!(pixel.0[3], 255, "the output is opaque");
        }
    }

    #[test]
    fn mismatched_and_empty_images_are_refused() {
        let a = RgbaImage::new(4, 4);
        assert_eq!(
            weave(&a, &RgbaImage::new(4, 3), &Lens::default(), (0, 0)),
            Err(WeaveError::SizeMismatch)
        );
        assert_eq!(
            weave(
                &RgbaImage::new(0, 0),
                &RgbaImage::new(0, 0),
                &Lens::default(),
                (0, 0)
            ),
            Err(WeaveError::Empty)
        );
        assert_eq!(
            weave_pair(&RgbaImage::new(1, 4), 8, 8, 1.0, &Lens::default(), (0, 0)),
            Err(WeaveError::Empty)
        );
    }

    #[test]
    fn numbers_out_of_range_are_brought_back_inside() {
        let wild = Lens {
            pitch: 0.0,
            slant: f64::NAN,
            offset: -0.25,
            bgr: true,
        }
        .sanitized();
        assert_eq!(wild.pitch, PITCH_RANGE.0);
        assert_eq!(wild.slant, Lens::default().slant);
        assert_eq!(wild.offset, 0.75);
        assert!(wild.bgr);
        let huge = lens(f64::INFINITY, 9.0, 3.5).sanitized();
        assert_eq!(huge.pitch, Lens::default().pitch);
        assert_eq!(huge.slant, SLANT_RANGE.1);
        assert_eq!(huge.offset, 0.5);
        // Weaving sanitizes for itself: a zero pitch cannot divide by zero.
        let a = RgbaImage::new(3, 3);
        assert!(weave(&a, &a, &lens(0.0, 0.0, 0.0), (0, 0)).is_ok());
    }

    #[test]
    fn a_lens_file_round_trips_and_tolerates_missing_fields() {
        let l = lens(5.416, 0.2903, 0.37);
        let text = serde_json::to_string(&l).unwrap();
        assert_eq!(serde_json::from_str::<Lens>(&text).unwrap(), l);
        let partial: Lens = serde_json::from_str(r#"{"pitch": 6.5}"#).unwrap();
        assert_eq!(
            partial,
            Lens {
                pitch: 6.5,
                ..Lens::default()
            }
        );
    }

    #[test]
    fn an_eye_is_fitted_centred_and_a_half_width_eye_is_widened() {
        let red = RgbaImage::from_pixel(4, 4, Rgba([255, 0, 0, 255]));
        // A square in a 8x4 area: 4x4 in the middle, black at the sides.
        let fitted = fit(&red, 8, 4, 1.0);
        assert_eq!(fitted.get_pixel(0, 0).0, [0, 0, 0, 255]);
        assert_eq!(fitted.get_pixel(2, 0).0, [255, 0, 0, 255]);
        assert_eq!(fitted.get_pixel(5, 3).0, [255, 0, 0, 255]);
        assert_eq!(fitted.get_pixel(6, 3).0, [0, 0, 0, 255]);
        // The same square as one eye of a half-width pair fills the area.
        let widened = fit(&red, 8, 4, 2.0);
        assert!(widened.pixels().all(|p| p.0 == [255, 0, 0, 255]));
        // Nothing to draw is black, not a panic.
        assert!(fit(&RgbaImage::new(0, 0), 2, 2, 1.0)
            .pixels()
            .all(|p| p.0 == [0, 0, 0, 255]));
    }

    #[test]
    fn the_pattern_woven_directly_is_the_woven_pattern() {
        for l in [
            lens(5.4, 0.3, 0.0),
            lens(1.0, 0.0, 0.5),
            lens(0.7, -2.0, 0.37),
            Lens {
                bgr: true,
                ..lens(6.123, 0.2903, 0.81)
            },
            // Numbers out of range are sanitized the same way.
            lens(0.0, f64::NAN, -3.25),
        ] {
            for (size, origin) in [((1, 1), (0, 0)), ((64, 9), (0, 0)), ((31, 17), (1913, -7))] {
                let (white, black) = calibration_pattern(size.0, size.1);
                assert_eq!(
                    weave_pattern(size.0, size.1, &l, origin).unwrap(),
                    weave(&white, &black, &l, origin).unwrap(),
                    "{l:?} {size:?} {origin:?}"
                );
            }
        }
        assert_eq!(
            weave_pattern(0, 4, &Lens::default(), (0, 0)),
            Err(WeaveError::Empty)
        );
        assert_eq!(
            weave_pattern(4, 0, &Lens::default(), (0, 0)),
            Err(WeaveError::Empty)
        );
    }

    #[test]
    fn a_picture_woven_on_threads_is_woven_subpixel_by_subpixel() {
        // Past the size that is kept on one thread, with a height the bands
        // do not divide and an origin away from the panel's corner.
        let (width, height, origin) = (331u32, 263u32, (1913i64, -7i64));
        let mut noise = 0x7f4a_7c15u32;
        let mut picture = || {
            RgbaImage::from_fn(width, height, |_, _| {
                noise ^= noise << 13;
                noise ^= noise >> 17;
                noise ^= noise << 5;
                Rgba(noise.to_le_bytes())
            })
        };
        let (left, right) = (picture(), picture());
        for l in [
            lens(5.4, 0.3, 0.0),
            Lens {
                bgr: true,
                ..lens(6.123, -0.2903, 0.81)
            },
        ] {
            let woven = weave(&left, &right, &l, origin).unwrap();
            let pattern = weave_pattern(width, height, &l, origin).unwrap();
            for y in 0..height {
                for x in 0..width {
                    let (px, py) = (origin.0 + i64::from(x), origin.1 + i64::from(y));
                    // Alpha is not a subpixel: it is opaque for either eye.
                    let subpixel = |channel: usize, left: u8, right: u8| match channel {
                        3 => 255,
                        _ if l.is_right(px, py, channel) => right,
                        _ => left,
                    };
                    let (in_left, in_right) = (left.get_pixel(x, y).0, right.get_pixel(x, y).0);
                    let expected = [0, 1, 2, 3].map(|c| subpixel(c, in_left[c], in_right[c]));
                    let lit = [0, 1, 2, 3].map(|c| subpixel(c, 255, 0));
                    assert_eq!(woven.get_pixel(x, y).0, expected, "({x}, {y}) {l:?}");
                    assert_eq!(pattern.get_pixel(x, y).0, lit, "({x}, {y}) {l:?}");
                }
            }
        }
    }

    #[test]
    fn eyes_fitted_once_weave_like_a_pair_split_and_copied_each_time() {
        let mut noise = 0x1234_5678u32;
        // An odd width leaves the middle column out of both eyes.
        for (width, height) in [(8, 2), (9, 4), (64, 18), (40, 30)] {
            let pair = RgbaImage::from_fn(width, height, |_, _| {
                noise ^= noise << 13;
                noise ^= noise >> 17;
                noise ^= noise << 5;
                Rgba(noise.to_le_bytes())
            });
            let eye = width / 2;
            let left = imageops::crop_imm(&pair, 0, 0, eye, height).to_image();
            let right = imageops::crop_imm(&pair, width - eye, 0, eye, height).to_image();
            // Areas the eye fits exactly, is shrunk into and is enlarged to.
            for (w, h) in [(eye, height), (16, 9), (7, 5), (96, 54)] {
                for stretch in [1.0, 2.0] {
                    let (l, r) = fit_pair(&pair, w, h, stretch).unwrap();
                    assert_eq!(l, fit(&left, w, h, stretch));
                    assert_eq!(r, fit(&right, w, h, stretch));
                    let lens = lens(5.4, 0.3, 0.2);
                    assert_eq!(
                        weave_pair(&pair, w, h, stretch, &lens, (3, 4)).unwrap(),
                        weave(&l, &r, &lens, (3, 4)).unwrap()
                    );
                }
            }
        }
        assert_eq!(
            fit_pair(&RgbaImage::new(1, 4), 8, 8, 1.0),
            Err(WeaveError::Empty)
        );
    }

    /// [`fit`] as it was while the image crate made the whole resized
    /// picture, which was then copied into the canvas.
    fn fit_with_the_image_crate(
        image: &RgbaImage,
        width: u32,
        height: u32,
        stretch_x: f64,
    ) -> RgbaImage {
        let mut canvas = RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 255]));
        if image.width() == 0 || image.height() == 0 || width == 0 || height == 0 {
            return canvas;
        }
        let stretch = if stretch_x.is_finite() && stretch_x > 0.0 {
            stretch_x
        } else {
            1.0
        };
        let shown_w = image.width() as f64 * stretch;
        let shown_h = image.height() as f64;
        let scale = (width as f64 / shown_w).min(height as f64 / shown_h);
        let w = ((shown_w * scale).round() as u32).clamp(1, width);
        let h = ((shown_h * scale).round() as u32).clamp(1, height);
        let (left, top) = (((width - w) / 2) as i64, ((height - h) / 2) as i64);
        if (w, h) == image.dimensions() {
            imageops::replace(&mut canvas, image, left, top);
        } else {
            let resized = imageops::resize(image, w, h, imageops::FilterType::Triangle);
            imageops::replace(&mut canvas, &resized, left, top);
        }
        canvas
    }

    #[test]
    fn a_picture_fitted_row_by_row_has_the_bytes_the_image_crate_gave() {
        let mut noise = 0x51de_ca5eu32;
        for (sw, sh) in [(64, 36), (37, 91), (1, 1), (320, 180), (3, 500), (96, 54)] {
            let image = RgbaImage::from_fn(sw, sh, |_, _| {
                noise ^= noise << 13;
                noise ^= noise >> 17;
                noise ^= noise << 5;
                Rgba(noise.to_le_bytes())
            });
            // Areas the picture is enlarged to, shrunk into and fits as it
            // is, wider and taller than it, and one large enough for its
            // rows to be shared out over several threads.
            for (w, h) in [(128, 72), (31, 17), (sw, sh), (9, 300), (640, 360), (1, 1)] {
                for stretch in [1.0, 2.0, 0.5] {
                    assert!(
                        fit(&image, w, h, stretch)
                            == fit_with_the_image_crate(&image, w, h, stretch),
                        "{sw}x{sh} into {w}x{h}, stretch {stretch}"
                    );
                }
            }
            if sw >= 2 {
                let eye = sw / 2;
                let left = imageops::crop_imm(&image, 0, 0, eye, sh).to_image();
                let right = imageops::crop_imm(&image, sw - eye, 0, eye, sh).to_image();
                let (l, r) = fit_pair(&image, 200, 120, 2.0).unwrap();
                assert!(l == fit_with_the_image_crate(&left, 200, 120, 2.0));
                assert!(r == fit_with_the_image_crate(&right, 200, 120, 2.0));
            }
        }
    }

    #[test]
    fn the_eyes_of_an_area_worth_two_threads_are_fitted_as_one_after_the_other() {
        let mut noise = 0x0bad_5eedu32;
        let pair = RgbaImage::from_fn(96, 40, |_, _| {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            Rgba(noise.to_le_bytes())
        });
        let left = imageops::crop_imm(&pair, 0, 0, 48, 40).to_image();
        let right = imageops::crop_imm(&pair, 48, 0, 48, 40).to_image();
        // 512 x 256 is past the size that is kept on one thread.
        for (w, h, stretch) in [(512, 256, 1.0), (512, 256, 2.0), (300, 300, 1.0)] {
            let (l, r) = fit_pair(&pair, w, h, stretch).unwrap();
            assert!(l == fit(&left, w, h, stretch), "left {w}x{h} {stretch}");
            assert!(r == fit(&right, w, h, stretch), "right {w}x{h} {stretch}");
        }
    }

    #[test]
    fn a_pair_is_split_fitted_and_interleaved() {
        // Left eye white, right eye black: the result is the pattern.
        let pair = RgbaImage::from_fn(8, 2, |x, _| {
            if x < 4 {
                Rgba([255, 255, 255, 255])
            } else {
                Rgba([0, 0, 0, 255])
            }
        });
        let l = lens(2.0, 0.0, 0.0);
        let woven = weave_pair(&pair, 4, 2, 1.0, &l, (0, 0)).unwrap();
        let (white, black) = calibration_pattern(4, 2);
        assert_eq!(woven, weave(&white, &black, &l, (0, 0)).unwrap());
        assert_eq!(woven.get_pixel(0, 0).0, [255, 255, 255, 255]);
        assert_eq!(woven.get_pixel(1, 0).0, [0, 0, 0, 255]);
    }

    /// The rectangle of `image` that is `colour`, as (left, top, width,
    /// height), every pixel outside it being opaque black.
    fn coloured(image: &RgbaImage, colour: [u8; 4]) -> (u32, u32, u32, u32) {
        let inside: Vec<(u32, u32)> = image
            .enumerate_pixels()
            .filter(|(_, _, pixel)| pixel.0 == colour)
            .map(|(x, y, _)| (x, y))
            .collect();
        let left = inside.iter().map(|p| p.0).min().unwrap();
        let top = inside.iter().map(|p| p.1).min().unwrap();
        let width = inside.iter().map(|p| p.0).max().unwrap() - left + 1;
        let height = inside.iter().map(|p| p.1).max().unwrap() - top + 1;
        assert_eq!(inside.len() as u32, width * height, "one full rectangle");
        let black = image.pixels().filter(|p| p.0 == [0, 0, 0, 255]).count();
        assert_eq!(black + inside.len(), image.pixels().count());
        (left, top, width, height)
    }

    #[test]
    fn a_fitted_image_is_scaled_by_the_tighter_side_and_centred_on_both() {
        let red = [255, 0, 0, 255];
        let image = |w, h| RgbaImage::from_pixel(w, h, Rgba(red));
        // Enlarged three times to the area's width, bars above and below.
        assert_eq!(coloured(&fit(&image(3, 2), 9, 10, 1.0), red), (0, 2, 9, 6));
        // Enlarged to the area's height, bars at the sides.
        assert_eq!(coloured(&fit(&image(2, 3), 10, 9, 1.0), red), (2, 0, 6, 9));
        // Shrunk, by the width and by the height.
        assert_eq!(coloured(&fit(&image(12, 4), 6, 8, 1.0), red), (0, 3, 6, 2));
        assert_eq!(coloured(&fit(&image(4, 12), 8, 6, 1.0), red), (3, 0, 2, 6));
        // Native size in a larger area is only centred.
        assert_eq!(coloured(&fit(&image(4, 4), 4, 8, 1.0), red), (0, 2, 4, 4));
        // A half-width eye is twice as wide as its pixels say.
        assert_eq!(
            coloured(&fit(&image(3, 4), 12, 10, 2.0), red),
            (0, 1, 12, 8)
        );
    }

    #[test]
    fn a_stretch_that_is_no_width_at_all_counts_as_none() {
        let image = RgbaImage::from_pixel(4, 4, Rgba([255, 0, 0, 255]));
        let plain = fit(&image, 8, 4, 1.0);
        for stretch in [0.0, -2.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(fit(&image, 8, 4, stretch) == plain, "{stretch}");
        }
    }

    #[test]
    fn nothing_to_draw_or_nowhere_to_draw_it_is_black_or_refused_not_a_panic() {
        let image = RgbaImage::from_pixel(4, 4, Rgba([255, 0, 0, 255]));
        let black = |image: &RgbaImage| image.pixels().all(|p| p.0 == [0, 0, 0, 255]);
        for (w, h) in [(0, 5), (5, 0)] {
            let fitted = fit(&RgbaImage::new(w, h), 3, 2, 1.0);
            assert_eq!(fitted.dimensions(), (3, 2));
            assert!(black(&fitted));
            assert_eq!(fit(&image, w, h, 1.0).dimensions(), (w, h));
            assert_eq!(fit_pair(&image, w, h, 1.0), Err(WeaveError::Empty));
            let empty = RgbaImage::new(w, h);
            assert_eq!(
                weave(&empty, &empty, &Lens::default(), (0, 0)),
                Err(WeaveError::Empty)
            );
        }
        assert_eq!(
            fit_pair(&RgbaImage::new(4, 0), 8, 8, 1.0),
            Err(WeaveError::Empty)
        );
        // The narrowest pair there is has one column for each eye.
        let pair = RgbaImage::from_fn(2, 1, |x, _| Rgba([x as u8 * 255, 0, 0, 255]));
        let (left, right) = fit_pair(&pair, 2, 2, 1.0).unwrap();
        assert!(black(&left));
        assert!(right.pixels().all(|p| p.0 == [255, 0, 0, 255]));
    }
}
