//! Depth edges put where the picture has them.
//!
//! A depth model sees the picture at a few hundred points a side, and its
//! map is stretched over the picture between those points. Where a near
//! object ends, the stretched map does not step from the object to the
//! background: it slopes, over two or three of the map's points, and the
//! slope is centred only roughly on the object's edge. Rendered as it is,
//! the slope carries a strip of background along with the object in one
//! eye and eats into the object in the other, and the two eyes disagree
//! about where the object ends: a ghost beside it, plainest when the head
//! moves.
//!
//! [`refine_row`] replaces each such slope in a row of the stretched map
//! by a step, and puts the step where the picture's colour changes from
//! the one side's to the other's. Flat areas and gentle slopes (a floor, a
//! wall seen at an angle) stay as they are. It works along rows because
//! that is the direction the views are shifted in.
//!
//! Each row is treated by itself, and that is the method's weak side. Run
//! over the model's maps of real film, the step lies within a pixel of the
//! picture's strongest change of colour in about four slopes of five, and
//! moves from one row to the next no more than the picture's own edge
//! does; but where the colours of object and background say little (a
//! blurred background, a pattern on the object) neighbouring rows put it
//! some pixels apart, and the edge comes out ragged, as streaks where the
//! gap behind the object is filled. On a live screen the step also comes
//! and goes a little more from picture to picture than the slope it
//! replaces. So fine edges are off unless chosen
//! ([`crate::dibr::Params::edges`]).
//!
//! The method follows the "cantos finos" pass of odysseyvk-linux
//! (the-cave-dweller, MIT), which does the same in its weaving shader from
//! the map's sixteen nearest points; here it is done in one dimension on
//! the processor, with the cut chosen for a whole slope at once.

/// How far two neighbouring points of the depth map have to be apart for
/// the slope between them to count as an edge, in pixels of one eye's
/// shift. Below this a step would move the picture by less than the slope
/// smears it, and the slope may as well be the scene's own.
const MIN_SHIFT: f32 = 2.0;
/// How many times [`MIN_SHIFT`] the points have to be apart for the slope
/// to become a step altogether. Between the two it becomes one by a part
/// that grows with the distance: the model's numbers move a little from
/// one picture to the next and from one row to the next, and an edge that
/// lies at the threshold would otherwise be a slope in one and a step in
/// the other, which shows as a flicker and as a torn edge.
const WHOLE: f32 = 2.0;
/// The longest slope taken for an edge, in points of the depth map. The
/// model's edges are two or three points wide; anything longer is a real
/// slope of the scene.
const MAX_POINTS: f32 = 3.5;
/// How much shallower than its steepest part the ends of an edge's slope
/// may be and still belong to it: a model's edge tails off at both ends.
const TAIL: f32 = 0.25;
/// The least difference between the colours of the two sides (summed over
/// red, green and blue, each 0..=255) for the colour to say where the edge
/// is. Below it the step goes to the middle of the slope.
const MIN_CONTRAST: u32 = 24;
/// How many steps of a row are looked at together for a slope to begin
/// among them.
const AHEAD: usize = 16;

/// One slope of a row: the pixels `start..=end` rise or fall from the one
/// flat to the other.
#[derive(Clone, Copy, Debug)]
struct Slope {
    start: usize,
    end: usize,
    /// How much of a step it becomes, 0.0 (none) to 1.0.
    part: f32,
}

/// Working room for [`refine_row`], kept between rows.
#[derive(Debug, Default)]
pub(crate) struct Work {
    slopes: Vec<Slope>,
    /// What the pixels after the end of the slope last treated were before
    /// it moved them.
    beyond: Vec<f32>,
}

/// The mean colour of `pixels`, each channel rounded down.
fn mean(pixels: &[[u8; 4]]) -> Option<[u32; 3]> {
    if pixels.is_empty() {
        return None;
    }
    let mut sum = [0u32; 3];
    for p in pixels {
        for (s, &c) in sum.iter_mut().zip(&p[..3]) {
            *s += u32::from(c);
        }
    }
    let n = pixels.len() as u32;
    Some(sum.map(|s| s / n))
}

fn distance(pixel: &[u8; 4], colour: &[u32; 3]) -> i64 {
    pixel[..3]
        .iter()
        .zip(colour)
        .map(|(&p, &c)| i64::from(u32::from(p).abs_diff(c)))
        .sum()
}

/// Put the depth edges of one row where the picture has them.
///
/// `nearness` is the row of the stretched depth map, `pixels` the same row
/// of the picture. `scale` is the disparity in pixels between nearness 0
/// and 1 (each eye is shifted by half of it) and `cell` the picture's
/// pixels for each point of the depth map along the row. A map that is not
/// stretched (`cell` of 1 or less) has its edges where it has them and is
/// left alone, and so is a row at a strength too small to show an edge.
/// Values that are not numbers are never part of a slope.
pub(crate) fn refine_row(
    pixels: &[[u8; 4]],
    nearness: &mut [f32],
    scale: f32,
    cell: f32,
    work: &mut Work,
) {
    let w = nearness.len().min(pixels.len());
    let scale = scale.abs();
    if w < 4 || cell <= 1.0 || !cell.is_finite() || !(scale > 0.0 && scale.is_finite()) {
        return;
    }
    // Each eye moves by half the disparity. Between two points of the map
    // the stretched map changes by the same amount from each pixel to the
    // next, so the step from pixel to pixel says how far the points are
    // apart.
    let steep = 2.0 * MIN_SHIFT / scale / cell;
    let tail = steep * TAIL;
    let longest = (MAX_POINTS * cell).ceil() as usize;

    // Whether the step from one pixel to the next is part of a slope. Asked
    // this way round, a step to or from a value that is not a number is
    // none: asked as "is it flatter than a tail", it was one, the slope ran
    // on through the value and carried it to the pixels beside it.
    let sloping = |step: f32| step.abs() >= tail;

    work.slopes.clear();
    work.beyond.clear();
    let mut x = 0;
    while x + 1 < w {
        // Most of most rows is flat, and a desktop of windows nearly all of
        // it. The steps ahead are looked at several together, which the
        // processor does in one go, and passed where none is a slope's:
        // looked at one after the other, finding no edge in a picture took
        // four fifths of the time of treating all the edges of a film's.
        if let Some(ahead) = nearness[x..w].first_chunk::<{ AHEAD + 1 }>() {
            let any = ahead[1..]
                .iter()
                .zip(&ahead[..AHEAD])
                .fold(false, |any, (next, here)| any | sloping(next - here));
            if !any {
                x += AHEAD;
                continue;
            }
            // On to the first of them that is.
            x += ahead
                .windows(2)
                .position(|pair| sloping(pair[1] - pair[0]))
                .unwrap_or(0);
        }
        let step = nearness[x + 1] - nearness[x];
        if !sloping(step) {
            x += 1;
            continue;
        }
        let start = x;
        let mut steepest = 0.0f32;
        while x + 1 < w {
            let next = nearness[x + 1] - nearness[x];
            if !sloping(next) || (next > 0.0) != (step > 0.0) {
                break;
            }
            steepest = steepest.max(next.abs());
            x += 1;
        }
        if steepest >= steep && x - start <= longest {
            let part = ((steepest / steep - 1.0) / (WHOLE - 1.0)).clamp(0.0, 1.0);
            work.slopes.push(Slope {
                start,
                end: x,
                part,
            });
        }
    }

    let margin = cell.ceil() as usize;
    let sample = margin.clamp(2, 8);
    for index in 0..work.slopes.len() {
        let Slope { start, end, part } = work.slopes[index];
        // Nothing of the neighbouring edges is searched or sampled.
        let floor = match index.checked_sub(1) {
            Some(before) => work.slopes[before].end + 1,
            None => 0,
        };
        let ceiling = match work.slopes.get(index + 1) {
            Some(after) => after.start,
            None => w,
        };
        let first = start.saturating_sub(margin).max(floor);
        let last = (end + margin).min(ceiling - 1);
        let (before, after) = (nearness[start], nearness[end]);
        let middle = (start + end).div_ceil(2);
        let sides = (
            mean(&pixels[first.saturating_sub(sample).max(floor)..first]),
            mean(&pixels[last + 1..(last + 1 + sample).min(ceiling)]),
        );
        // The pixels before `cut` belong to the side the slope starts on.
        let cut = match sides {
            (Some(left), Some(right))
                if left
                    .iter()
                    .zip(&right)
                    .map(|(&l, &r)| l.abs_diff(r))
                    .sum::<u32>()
                    >= MIN_CONTRAST =>
            {
                // The cut that leaves every pixel with the side it looks
                // like at the least cost; of equal ones, the one nearest
                // the middle of the slope.
                let (mut best, mut least, mut cost) = (first, 0i64, 0i64);
                for (at, pixel) in pixels[first..=last].iter().enumerate() {
                    cost += distance(pixel, &left) - distance(pixel, &right);
                    let cut = first + at + 1;
                    if cost < least
                        || (cost == least && cut.abs_diff(middle) < best.abs_diff(middle))
                    {
                        (best, least) = (cut, cost);
                    }
                }
                best
            }
            _ => middle,
        };
        // The whole step where the points are far enough apart, and else
        // that part of the way from the slope to it.
        let put = |near: &mut f32, side: f32| {
            if part >= 1.0 {
                *near = side;
            } else {
                *near += (side - *near) * part;
            }
        };
        // A pixel between two edges that both say which side it is on is
        // moved once, by the later of them: what the edge before made of it
        // is taken back first. Moved by both, it went three quarters of the
        // way where each edge was to take it half.
        if cut < start {
            let from = cut.max(first);
            let was = work.beyond.iter().skip(from - floor);
            for (near, &was) in nearness[from..start].iter_mut().zip(was) {
                *near = was;
            }
        }
        work.beyond.clear();
        if let Some(after_end) = nearness.get(end + 1..=last) {
            work.beyond.extend_from_slice(after_end);
        }
        for (at, near) in nearness[first..=last].iter_mut().enumerate() {
            let at = first + at;
            if at < cut {
                if at >= start {
                    put(near, before);
                }
            } else if at <= end {
                put(near, after);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BACK: [u8; 4] = [20, 40, 60, 255];
    const FRONT: [u8; 4] = [220, 180, 40, 255];

    /// A row `w` wide with a near object from `edge` on, and its depth as a
    /// model gives it: a map of one point every `cell` pixels, stretched,
    /// with the object's edge `off` pixels away from where the picture has
    /// it.
    fn row(w: usize, edge: usize, cell: usize, off: isize) -> (Vec<[u8; 4]>, Vec<f32>) {
        let pixels = (0..w)
            .map(|x| if x >= edge { FRONT } else { BACK })
            .collect();
        let points: Vec<f32> = (0..w / cell + 2)
            .map(|p| {
                let centre = (p * cell + cell / 2) as isize;
                if centre >= edge as isize + off {
                    1.0
                } else {
                    0.0
                }
            })
            .collect();
        let nearness = (0..w)
            .map(|x| {
                let at = ((x as f32 + 0.5) / cell as f32 - 0.5).max(0.0);
                let left = at.floor() as usize;
                let t = at - left as f32;
                points[left] + (points[left + 1] - points[left]) * t
            })
            .collect();
        (pixels, nearness)
    }

    fn first_near(nearness: &[f32]) -> usize {
        nearness.iter().position(|&n| n > 0.5).unwrap()
    }

    #[test]
    fn a_slope_becomes_a_step_at_the_pictures_edge_wherever_the_map_had_it() {
        for cell in [3usize, 4, 7] {
            for off in [-(cell as isize), -2, 0, 3, cell as isize] {
                let (pixels, mut nearness) = row(200, 97, cell, off);
                // Before: a slope several pixels long.
                let sloped = nearness.iter().filter(|&&n| n > 0.01 && n < 0.99).count();
                assert!(sloped >= cell - 1, "cell {cell}, off {off}: {sloped}");
                refine_row(
                    &pixels,
                    &mut nearness,
                    50.0,
                    cell as f32,
                    &mut Work::default(),
                );
                assert!(
                    nearness.iter().all(|&n| n == 0.0 || n == 1.0),
                    "cell {cell}, off {off}: {nearness:?}"
                );
                assert_eq!(first_near(&nearness), 97, "cell {cell}, off {off}");
                assert!(nearness[97..].iter().all(|&n| n == 1.0));
            }
        }
    }

    #[test]
    fn a_partial_step_extending_beyond_the_slope_blends_each_pixel_once() {
        // A four-pixel ramp with a colour edge two pixels outside it.
        // At this scale the depth correction is exactly halfway to the step.
        for edge in [8, 16] {
            let pixels: Vec<_> = (0..24)
                .map(|x| if x < edge { BACK } else { FRONT })
                .collect();
            let original: Vec<_> = (0..24)
                .map(|x| ((x as f32 - 10.0) / 4.0).clamp(0.0, 1.0))
                .collect();
            let mut depth = original.clone();
            refine_row(&pixels, &mut depth, 6.0, 4.0, &mut Work::default());
            for (x, near) in depth.into_iter().enumerate() {
                let target = if x < edge { 0.0 } else { 1.0 };
                assert_eq!(near, (original[x] + target) * 0.5, "edge {edge}, x {x}");
            }
        }
    }

    #[test]
    fn a_pixel_that_two_edges_both_move_is_moved_once() {
        // The map has a near thing in pixels 14..=20, its edges a slope of
        // four pixels each; the picture has nothing there but two thin
        // lines, at pixels 15 and 19. Both edges then say of the pixels
        // 16..=18 that they belong to the far side. At this scale each edge
        // is to take its pixels half the way, and those three went three
        // quarters: first by the one edge, then, from where that had left
        // them, by the other.
        let pixels: Vec<_> = (0..40)
            .map(|x| if x == 15 || x == 19 { FRONT } else { BACK })
            .collect();
        let original: Vec<f32> = (0..40)
            .map(|x| {
                let x = x as f32;
                ((x - 10.0) / 4.0).clamp(0.0, 1.0) * ((24.0 - x) / 4.0).clamp(0.0, 1.0)
            })
            .collect();
        let mut depth = original.clone();
        refine_row(&pixels, &mut depth, 6.0, 4.0, &mut Work::default());
        for (x, near) in depth.into_iter().enumerate() {
            assert_eq!(near, original[x] * 0.5, "pixel {x}");
        }
    }

    #[test]
    fn both_edges_of_a_thin_object_are_found_without_reaching_into_each_other() {
        let w = 120;
        let pixels: Vec<[u8; 4]> = (0..w)
            .map(|x| if (50..62).contains(&x) { FRONT } else { BACK })
            .collect();
        // The map has the object two pixels to the right and blurred.
        let mut nearness: Vec<f32> = (0..w)
            .map(|x| {
                let x = x as f32;
                ((x - 48.0) / 6.0).clamp(0.0, 1.0) * ((68.0 - x) / 6.0).clamp(0.0, 1.0)
            })
            .collect();
        refine_row(&pixels, &mut nearness, 60.0, 4.0, &mut Work::default());
        for (x, &near) in nearness.iter().enumerate() {
            let want = if (50..62).contains(&x) { 1.0 } else { 0.0 };
            assert_eq!(near, want, "pixel {x}: {nearness:?}");
        }
    }

    #[test]
    fn flat_areas_gentle_slopes_and_unstretched_maps_stay_as_they_are() {
        let pixels: Vec<[u8; 4]> = (0..300).map(|x| [(x % 256) as u8, 90, 30, 255]).collect();
        // A floor: the whole range over the whole row.
        let floor: Vec<f32> = (0..300).map(|x| x as f32 / 299.0).collect();
        let mut nearness = floor.clone();
        refine_row(&pixels, &mut nearness, 60.0, 4.0, &mut Work::default());
        assert_eq!(nearness, floor);
        // A step too small to see at this strength.
        let (pixels, slope) = row(200, 97, 4, 1);
        let mut nearness: Vec<f32> = slope.iter().map(|n| n * 0.05).collect();
        let small = nearness.clone();
        refine_row(&pixels, &mut nearness, 60.0, 4.0, &mut Work::default());
        assert_eq!(nearness, small);
        // A map of the picture's own size, and no strength at all.
        for (scale, cell) in [(60.0, 1.0), (0.0, 4.0), (f32::NAN, 4.0), (60.0, f32::NAN)] {
            let mut nearness = slope.clone();
            refine_row(&pixels, &mut nearness, scale, cell, &mut Work::default());
            assert_eq!(nearness, slope, "scale {scale}, cell {cell}");
        }
    }

    #[test]
    fn a_slope_just_over_the_threshold_becomes_a_step_by_a_part_only() {
        let (pixels, slope) = row(200, 97, 4, 1);
        // The largest change made to the row, as a share of the height of
        // its edge, when that edge moves each eye's picture by `shift`.
        let moved = |shift: f32| {
            let depth = shift * 2.0 / 60.0;
            let mut nearness: Vec<f32> = slope.iter().map(|n| n * depth).collect();
            let before = nearness.clone();
            refine_row(&pixels, &mut nearness, 60.0, 4.0, &mut Work::default());
            let most = nearness
                .iter()
                .zip(&before)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            most / depth
        };
        // Under the threshold nothing, from twice the threshold the whole
        // step, however much deeper the edge is.
        assert_eq!(moved(MIN_SHIFT * 0.98), 0.0);
        let whole = moved(MIN_SHIFT * WHOLE * 1.01);
        assert!(whole > 0.3, "{whole}");
        assert!((moved(MIN_SHIFT * WHOLE * 4.0) - whole).abs() < 1e-3);
        // Between them a part that grows evenly: no depth at which a
        // little more of it changes the row by a jump.
        assert!((moved(MIN_SHIFT * 1.5) - whole * 0.5).abs() < 0.02);
        let mut last = moved(MIN_SHIFT * 1.001);
        assert!(last < whole * 0.02, "{last}");
        for step in 1..=21 {
            let now = moved(MIN_SHIFT * (1.0 + step as f32 * 0.05));
            assert!(
                now >= last - 1e-4 && now - last < whole * 0.07,
                "{step}: {last} {now}"
            );
            last = now;
        }
    }

    #[test]
    fn a_value_that_is_not_a_number_stays_where_it_is_and_reaches_no_other_pixel() {
        // A hole in the map before an edge, in it, after it, and at either
        // end of the row; the edge rising, and falling. Next to a falling
        // edge the hole was taken for the start of the slope and filled with
        // the depth beside it, and at the end of the row it was taken for
        // the slope's far side and written over the pixels before it.
        let (pixels, rising) = row(200, 97, 4, 1);
        let mirrored: Vec<[u8; 4]> = pixels.iter().rev().copied().collect();
        let falling: Vec<f32> = rising.iter().rev().copied().collect();
        for (pixels, slope) in [(&pixels, &rising), (&mirrored, &falling)] {
            for hole in (0..200).filter(|x| *x < 3 || *x > 196 || (88..112).contains(x)) {
                let mut nearness = slope.clone();
                nearness[hole] = f32::NAN;
                refine_row(pixels, &mut nearness, 50.0, 4.0, &mut Work::default());
                for (x, near) in nearness.iter().enumerate() {
                    assert_eq!(near.is_nan(), x == hole, "hole {hole}, pixel {x}");
                }
            }
        }
        // A row that ends in one, as short as a row can be.
        let pixels = vec![BACK; 7];
        let mut nearness = vec![0.5, 0.75, 0.0, 0.25, 0.75, 0.0, f32::NAN];
        refine_row(&pixels, &mut nearness, 6.0, 7.41, &mut Work::default());
        assert!(nearness[..6].iter().all(|n| !n.is_nan()), "{nearness:?}");
        assert!(nearness[6].is_nan());
    }

    #[test]
    fn where_the_colour_does_not_tell_the_step_goes_to_the_middle_of_the_slope() {
        let (_, mut nearness) = row(200, 97, 4, 0);
        let slope: Vec<usize> = (0..200)
            .filter(|&x| nearness[x] > 0.01 && nearness[x] < 0.99)
            .collect();
        let middle = (slope[0] + slope[slope.len() - 1]) / 2;
        let pixels = vec![BACK; 200];
        refine_row(&pixels, &mut nearness, 60.0, 4.0, &mut Work::default());
        assert!(nearness.iter().all(|&n| n == 0.0 || n == 1.0));
        assert!(first_near(&nearness).abs_diff(middle) <= 1);
    }

    #[test]
    fn a_change_of_colour_too_faint_to_tell_the_sides_apart_does_not_place_the_step() {
        // The two sides differ by five in each colour, less than the grain
        // of a film, and the map has its edge three pixels from where they
        // meet: the step goes to the middle of the slope, not to the grain.
        let (_, mut nearness) = row(200, 97, 4, 3);
        let slope: Vec<usize> = (0..200)
            .filter(|&x| nearness[x] > 0.01 && nearness[x] < 0.99)
            .collect();
        let middle = (slope[0] + slope[slope.len() - 1]) / 2;
        assert!(middle >= 99, "{middle}");
        let pixels: Vec<[u8; 4]> = (0..200)
            .map(|x| if x >= 97 { [25, 45, 65, 255] } else { BACK })
            .collect();
        refine_row(&pixels, &mut nearness, 60.0, 4.0, &mut Work::default());
        assert!(nearness.iter().all(|&n| n == 0.0 || n == 1.0));
        assert!(first_near(&nearness).abs_diff(middle) <= 1);
    }

    #[test]
    fn of_places_the_colours_like_equally_the_step_takes_the_one_nearest_the_slopes_middle() {
        // A soft edge in the picture: dark, then eight pixels halfway
        // between, then light. The step costs the same anywhere in the
        // band; it goes to the middle of the map's slope (pixel 32), not to
        // where the band begins (28).
        let pixels: Vec<[u8; 4]> = (0..60)
            .map(|x| match x {
                0..=27 => [0, 0, 0, 255],
                28..=35 => [100, 100, 100, 255],
                _ => [200, 200, 200, 255],
            })
            .collect();
        let mut nearness: Vec<f32> = (0..60)
            .map(|x| ((x as f32 - 30.0) / 4.0).clamp(0.0, 1.0))
            .collect();
        refine_row(&pixels, &mut nearness, 60.0, 4.0, &mut Work::default());
        assert!(nearness.iter().all(|&n| n == 0.0 || n == 1.0));
        assert_eq!(first_near(&nearness), 32);
    }

    #[test]
    fn a_map_of_the_pictures_own_size_keeps_its_edges_where_it_has_them() {
        // The map steps one pixel beside the picture's edge. With a point
        // of the map for every pixel of the picture, or more, that is where
        // the map has its edge and it stays; stretched to twice the size,
        // the same row has its step put on the picture's edge. (A live
        // screen's rows come here whatever the map's size: nothing but this
        // keeps a map of the screen's own size as it is.)
        let pixels: Vec<[u8; 4]> = (0..60)
            .map(|x| if x >= 30 { FRONT } else { BACK })
            .collect();
        let map: Vec<f32> = (0..60).map(|x| if x >= 31 { 1.0 } else { 0.0 }).collect();
        for cell in [1.0, 0.5] {
            let mut nearness = map.clone();
            refine_row(&pixels, &mut nearness, 60.0, cell, &mut Work::default());
            assert_eq!(nearness, map, "cell {cell}");
        }
        let mut nearness = map.clone();
        refine_row(&pixels, &mut nearness, 60.0, 2.0, &mut Work::default());
        assert_eq!(first_near(&nearness), 30);
    }

    #[test]
    fn a_slope_longer_than_a_models_edge_is_the_scenes_own_and_stays() {
        // From far to near over five points of the map, steep enough at
        // this strength to count: a wall seen at an angle, with a line
        // painted on it. It stays a slope. The same over three points is a
        // model's edge and becomes a step at the line.
        let pixels: Vec<[u8; 4]> = (0..80)
            .map(|x| if x >= 40 { FRONT } else { BACK })
            .collect();
        let ramp = |length: f32| -> Vec<f32> {
            (0..80)
                .map(|x| ((x as f32 - 30.0) / length).clamp(0.0, 1.0))
                .collect()
        };
        let wall = ramp(20.0);
        let mut nearness = wall.clone();
        refine_row(&pixels, &mut nearness, 60.0, 4.0, &mut Work::default());
        assert_eq!(nearness, wall);
        let mut nearness = ramp(12.0);
        refine_row(&pixels, &mut nearness, 60.0, 4.0, &mut Work::default());
        assert!(nearness.iter().all(|&n| n == 0.0 || n == 1.0));
        assert_eq!(first_near(&nearness), 40);
    }

    #[test]
    fn a_rise_followed_at_once_by_a_fall_is_two_edges_and_what_lies_between_stays_near() {
        // Something one point of the map wide: the map rises to it and
        // falls again with no flat between. Taken for one slope, from far
        // to far, it would be levelled.
        let pixels: Vec<[u8; 4]> = (0..50)
            .map(|x| if (22..=26).contains(&x) { FRONT } else { BACK })
            .collect();
        let mut nearness: Vec<f32> = (0..50)
            .map(|x| (1.0 - (x as f32 - 24.0).abs() / 4.0).max(0.0))
            .collect();
        refine_row(&pixels, &mut nearness, 60.0, 4.0, &mut Work::default());
        assert!(nearness.iter().all(|&n| n == 0.0 || n == 1.0));
        assert_eq!(nearness[24], 1.0);
        let near = nearness.iter().filter(|&&n| n == 1.0).count();
        assert!((3..=5).contains(&near), "{near}: {nearness:?}");
        assert!(nearness[..20]
            .iter()
            .chain(&nearness[29..])
            .all(|&n| n == 0.0));
    }

    #[test]
    fn an_edge_takes_neither_colours_nor_its_step_from_beyond_the_edge_beside_it() {
        // A thin thing before two backgrounds: dark on its one side, nearly
        // its own colour on the other. In the map its two edges are two
        // pixels apart. Were an edge to look past the other for the colour
        // of the thing's side, it would find the dark background there,
        // take the thing itself for the background it resembles, and level
        // it. Seen from both sides: each edge is once the first of the row
        // and once the second.
        const LIKE: [u8; 4] = [200, 170, 60, 255];
        let pixels: Vec<[u8; 4]> = (0..50)
            .map(|x| match x {
                0..=21 => BACK,
                22..=28 => FRONT,
                _ => LIKE,
            })
            .collect();
        let map: Vec<f32> = (0..50)
            .map(|x| {
                let x = x as f32;
                ((x - 20.0) / 4.0).clamp(0.0, 1.0) * ((31.0 - x) / 4.0).clamp(0.0, 1.0)
            })
            .collect();
        for mirrored in [false, true] {
            let (mut pixels, mut nearness) = (pixels.clone(), map.clone());
            if mirrored {
                pixels.reverse();
                nearness.reverse();
            }
            refine_row(&pixels, &mut nearness, 60.0, 4.0, &mut Work::default());
            assert!(nearness.iter().all(|&n| n == 0.0 || n == 1.0));
            let near = nearness.iter().filter(|&&n| n == 1.0).count();
            assert!(
                (6..=8).contains(&near),
                "mirrored {mirrored}: {near} pixels near, the thing has 7: {nearness:?}"
            );
        }
    }

    #[test]
    fn where_in_its_row_an_edge_lies_does_not_change_what_is_made_of_it() {
        // The flat parts of a row are passed several pixels at a time. The
        // same thin thing, its edges some pixels off the picture's and one
        // of them at part strength, is put at every place from one such
        // stride to three: it comes out the same, moved along.
        let scene = |lead: usize| -> (Vec<[u8; 4]>, Vec<f32>) {
            let pixels = (0..lead + 90)
                .map(|x| {
                    if (lead + 32..lead + 47).contains(&x) {
                        FRONT
                    } else {
                        BACK
                    }
                })
                .collect();
            let nearness = (0..lead + 90)
                .map(|x| {
                    let x = x as f32 - lead as f32;
                    ((x - 29.0) / 4.0).clamp(0.0, 1.0) * ((51.0 - x) / 9.0).clamp(0.0, 1.0)
                })
                .collect();
            (pixels, nearness)
        };
        let (pixels, mut first) = scene(0);
        let flat = first.clone();
        refine_row(&pixels, &mut first, 14.0, 4.0, &mut Work::default());
        assert!(first != flat);
        for lead in 1..=3 * AHEAD {
            let (pixels, mut nearness) = scene(lead);
            refine_row(&pixels, &mut nearness, 14.0, 4.0, &mut Work::default());
            assert!(nearness[..lead].iter().all(|&n| n == 0.0), "lead {lead}");
            assert_eq!(nearness[lead..], first[..], "lead {lead}");
        }
    }

    #[test]
    fn rows_of_every_length_and_content_are_refined_without_a_panic() {
        // A cheap generator: the same rows every run.
        let mut state = 0x2545_f491u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut work = Work::default();
        for w in 0..70usize {
            for _ in 0..40 {
                let pixels: Vec<[u8; 4]> = (0..w)
                    .map(|_| {
                        let v = next();
                        [v as u8, (v >> 8) as u8, (v >> 16) as u8, 255]
                    })
                    .collect();
                let mut nearness: Vec<f32> = (0..w).map(|_| (next() % 5) as f32 / 4.0).collect();
                let cell = 1.5 + (next() % 12) as f32;
                refine_row(&pixels, &mut nearness, 40.0, cell, &mut work);
                assert!(nearness.iter().all(|n| (0.0..=1.0).contains(n)));
            }
        }
    }
}
