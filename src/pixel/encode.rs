use super::canvas::{Canvas, Rgb};
use std::fmt::Write;

const PALETTE_SIZE: usize = 200;
const LEVELS: usize = 64;
const BAYER: [[f32; 4]; 4] = [
    [0.0, 8.0, 2.0, 10.0],
    [12.0, 4.0, 14.0, 6.0],
    [3.0, 11.0, 1.0, 9.0],
    [15.0, 7.0, 13.0, 5.0],
];
const TRANSPARENT: u8 = u8::MAX;

#[derive(Default)]
pub struct SixelEncoder {
    counts: Vec<u32>,
    palette_index: Vec<u8>,
}

fn colour_key(levels: [usize; 3]) -> usize {
    (levels[0] * LEVELS + levels[1]) * LEVELS + levels[2]
}

fn levels_of(key: usize) -> [usize; 3] {
    [key / (LEVELS * LEVELS), key / LEVELS % LEVELS, key % LEVELS]
}

impl SixelEncoder {
    pub fn encode(&mut self, canvas: &Canvas) -> String {
        let (width, height) = (canvas.width, canvas.height);
        self.counts.resize(LEVELS.pow(3), 0);
        self.palette_index.resize(LEVELS.pow(3), 0);

        let mut used_keys = Vec::new();
        let mut keys = vec![usize::MAX; width * height];
        for y in 0..height {
            for x in 0..width {
                if !canvas.is_visible(x, y) {
                    continue;
                }
                let nudge = BAYER[y % 4][x % 4] / 16.0;
                let levels = canvas
                    .pixel(x, y)
                    .map(|c| ((c * (LEVELS - 1) as f32 + nudge) as usize).min(LEVELS - 1));
                let key = colour_key(levels);
                if self.counts[key] == 0 {
                    used_keys.push(key);
                }
                self.counts[key] += 1;
                keys[y * width + x] = key;
            }
        }

        let palette = self.choose_palette(&mut used_keys);
        let indexed: Vec<u8> = keys
            .iter()
            .map(|&key| match key {
                usize::MAX => TRANSPARENT,
                key => self.palette_index[key],
            })
            .collect();
        for key in used_keys {
            self.counts[key] = 0;
        }

        let mut sixels = String::with_capacity(width * height / 3);
        let _ = write!(sixels, "\x1bP0;1;0q\"1;1;{width};{height}");
        for (index, [red, green, blue]) in palette.iter().enumerate() {
            let _ = write!(sixels, "#{index};2;{red};{green};{blue}");
        }
        for band_top in (0..height).step_by(6) {
            write_band(
                &mut sixels,
                &indexed,
                width,
                band_top,
                height,
                palette.len(),
            );
        }
        sixels.push_str("\x1b\\");
        sixels
    }

    // Median cut: keep splitting the colour box with the widest weighted spread.
    fn choose_palette(&mut self, used_keys: &mut [usize]) -> Vec<[usize; 3]> {
        struct ColourBox {
            start: usize,
            end: usize,
            channel: usize,
            score: u64,
        }
        let counts = &self.counts;
        let measure = |keys: &[usize], start: usize, end: usize| {
            let mut low = [LEVELS; 3];
            let mut high = [0; 3];
            let mut pixel_count = 0u64;
            for &key in &keys[start..end] {
                let levels = levels_of(key);
                for channel in 0..3 {
                    low[channel] = low[channel].min(levels[channel]);
                    high[channel] = high[channel].max(levels[channel]);
                }
                pixel_count += u64::from(counts[key]);
            }
            let spread = |channel: usize| high[channel].saturating_sub(low[channel]);
            let channel = (0..3).max_by_key(|&c| spread(c)).unwrap_or(0);
            ColourBox {
                start,
                end,
                channel,
                score: (spread(channel) as u64).pow(2) * (pixel_count.isqrt() + 1),
            }
        };
        if used_keys.is_empty() {
            return Vec::new();
        }
        let mut boxes = vec![measure(used_keys, 0, used_keys.len())];
        while boxes.len() < PALETTE_SIZE {
            let Some((widest, _)) = boxes
                .iter()
                .enumerate()
                .filter(|(_, b)| b.score > 0)
                .max_by_key(|(_, b)| b.score)
            else {
                break;
            };
            let ColourBox {
                start,
                end,
                channel,
                ..
            } = boxes.swap_remove(widest);
            let keys = &mut used_keys[start..end];
            keys.sort_unstable_by_key(|&key| levels_of(key)[channel]);
            let total: u64 = keys.iter().map(|&k| u64::from(counts[k])).sum();
            let mut seen = 0;
            let half = keys
                .iter()
                .position(|&key| {
                    seen += u64::from(counts[key]);
                    seen * 2 >= total
                })
                .unwrap_or(0);
            let middle = start + (half + 1).min(end - start - 1);
            boxes.push(measure(used_keys, start, middle));
            boxes.push(measure(used_keys, middle, end));
        }
        boxes
            .iter()
            .enumerate()
            .map(|(index, colour_box)| {
                let mut sums = [0u64; 3];
                let mut total = 0u64;
                for &key in &used_keys[colour_box.start..colour_box.end] {
                    let weight = u64::from(self.counts[key]);
                    for (sum, level) in sums.iter_mut().zip(levels_of(key)) {
                        *sum += level as u64 * weight;
                    }
                    total += weight;
                    self.palette_index[key] = index as u8;
                }
                sums.map(|sum| (sum * 100 / (total.max(1) * (LEVELS as u64 - 1))) as usize)
            })
            .collect()
    }
}

fn write_band(
    sixels: &mut String,
    indexed: &[u8],
    width: usize,
    top: usize,
    height: usize,
    colours: usize,
) {
    let mut masks = vec![0u8; colours * width];
    let mut spans = vec![(usize::MAX, 0usize); colours];
    for row in 0..6.min(height - top) {
        for x in 0..width {
            let colour = indexed[(top + row) * width + x];
            if colour != TRANSPARENT {
                let colour = usize::from(colour);
                masks[colour * width + x] |= 1 << row;
                spans[colour] = (spans[colour].0.min(x), spans[colour].1.max(x));
            }
        }
    }
    for (colour, &(first, last)) in spans.iter().enumerate() {
        if first == usize::MAX {
            continue;
        }
        let _ = write!(sixels, "#{colour}");
        push_run(sixels, '?', first);
        let row = &masks[colour * width..(colour + 1) * width];
        let mut x = first;
        while x <= last {
            let run = row[x..=last].iter().take_while(|&&m| m == row[x]).count();
            push_run(sixels, char::from(row[x] + 63), run);
            x += run;
        }
        sixels.push('$');
    }
    sixels.push('-');
}

fn push_run(sixels: &mut String, symbol: char, count: usize) {
    if count > 3 {
        let _ = write!(sixels, "!{count}{symbol}");
    } else {
        sixels.extend(std::iter::repeat_n(symbol, count));
    }
}

// Bit order: top-left, top-right, bottom-left, bottom-right.
const QUADRANTS: [char; 16] = [
    ' ', '▘', '▝', '▀', '▖', '▌', '▞', '▛', '▗', '▚', '▐', '▜', '▄', '▙', '▟', '█',
];

pub fn encode_blocks(
    canvas: &Canvas,
    columns: usize,
    rows: usize,
    has_true_colour: bool,
) -> Vec<String> {
    let sample = |column: usize, row: usize| -> Rgb {
        let left = column * canvas.width / (columns * 2);
        let right = ((column + 1) * canvas.width / (columns * 2))
            .max(left + 1)
            .min(canvas.width);
        let top = row * canvas.height / (rows * 2);
        let bottom = ((row + 1) * canvas.height / (rows * 2))
            .max(top + 1)
            .min(canvas.height);
        let mut sum = [0.0; 3];
        for y in top..bottom {
            for x in left..right {
                let pixel = canvas.pixel(x, y);
                sum = std::array::from_fn(|i| sum[i] + pixel[i]);
            }
        }
        sum.map(|s| s / ((right - left) * (bottom - top)).max(1) as f32)
    };
    (0..rows)
        .map(|row| {
            let mut text = String::new();
            for column in 0..columns {
                let corners: [Rgb; 4] =
                    std::array::from_fn(|i| sample(column * 2 + i % 2, row * 2 + i / 2));
                let (shape, front, back) = split_cell(&corners);
                push_colour(&mut text, 38, front, has_true_colour);
                push_colour(&mut text, 48, back, has_true_colour);
                text.push(QUADRANTS[shape]);
            }
            text.push_str("\x1b[0m");
            text
        })
        .collect()
}

fn split_cell(corners: &[Rgb; 4]) -> (usize, Rgb, Rgb) {
    let mean = |shape: usize, wanted: bool| {
        let mut sum = [0.0; 3];
        let mut count = 0.0f32;
        for (i, corner) in corners.iter().enumerate() {
            if (shape >> i & 1 == 1) == wanted {
                sum = std::array::from_fn(|c| sum[c] + corner[c]);
                count += 1.0;
            }
        }
        sum.map(|s| s / count.max(1.0))
    };
    let error = |shape: usize, front: Rgb, back: Rgb| -> f32 {
        corners
            .iter()
            .enumerate()
            .map(|(i, corner)| {
                let chosen = if shape >> i & 1 == 1 { front } else { back };
                (0..3).map(|c| (corner[c] - chosen[c]).powi(2)).sum::<f32>()
            })
            .sum()
    };
    (8..16)
        .map(|shape| (shape, mean(shape, true), mean(shape, false)))
        .min_by(|a, b| error(a.0, a.1, a.2).total_cmp(&error(b.0, b.1, b.2)))
        .unwrap_or((15, corners[0], corners[0]))
}

fn push_colour(text: &mut String, layer: u8, colour: Rgb, has_true_colour: bool) {
    let [red, green, blue] = colour.map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u32);
    let _ = if has_true_colour {
        write!(text, "\x1b[{layer};2;{red};{green};{blue}m")
    } else {
        let index = nearest_of_256([red, green, blue]);
        write!(text, "\x1b[{layer};5;{index}m")
    };
}

// The 256 colours are a 6x6x6 cube and, from 232, a ramp of greys.
fn nearest_of_256(colour: [u32; 3]) -> u32 {
    const CUBE_LEVELS: [u32; 6] = [0, 95, 135, 175, 215, 255];
    let distance =
        |shown: [u32; 3]| -> u32 { (0..3).map(|i| shown[i].abs_diff(colour[i]).pow(2)).sum() };
    let steps = colour.map(|wanted| {
        (0..6)
            .min_by_key(|&step| CUBE_LEVELS[step].abs_diff(wanted))
            .unwrap_or(0)
    });
    let average = colour.iter().sum::<u32>() / 3;
    let grey_step = (average.saturating_sub(3) / 10).min(23);
    if distance([8 + 10 * grey_step; 3]) < distance(steps.map(|step| CUBE_LEVELS[step])) {
        232 + grey_step
    } else {
        16 + (36 * steps[0] + 6 * steps[1] + steps[2]) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixels_declare_their_size_and_end_cleanly() {
        let mut canvas = Canvas::new(60, 24, 1.0);
        canvas.sky([0.1, 0.2, 0.3], [0.9, 0.5, 0.1]);
        let sixels = SixelEncoder::default().encode(&canvas);
        assert!(sixels.starts_with("\x1bP0;1;0q\"1;1;60;24#0;2;"));
        assert!(sixels.ends_with("-\x1b\\"));
        assert_eq!(sixels.matches('-').count(), 4);
    }

    #[test]
    fn the_palette_stays_within_what_terminals_accept() {
        let mut canvas = Canvas::new(120, 60, 1.0);
        canvas.sky([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]);
        for i in 0..40 {
            let hue = i as f32 / 40.0;
            let centre = i as f32 * 3.0;
            canvas.shape(
                [centre - 25.0, 5.0, centre + 25.0, 55.0],
                |x, y| (x - centre).hypot(y - 30.0) - 25.0,
                |x, _| ([hue, 1.0 - hue, hue * hue], (x - centre).abs() / 25.0),
            );
        }
        let sixels = SixelEncoder::default().encode(&canvas);
        let defined = sixels.matches(";2;").count();
        assert!(defined <= PALETTE_SIZE, "{defined} colours");
    }

    #[test]
    fn one_colour_and_reused_encoders_work() {
        let mut encoder = SixelEncoder::default();
        let canvas = Canvas::new(12, 12, 1.0);
        assert_eq!(encoder.encode(&canvas), encoder.encode(&canvas));
    }

    #[test]
    fn dark_greys_stay_grey_with_256_colours() {
        assert_eq!(nearest_of_256([0x17, 0x19, 0x1f]), 234);
        assert_eq!(nearest_of_256([0, 0, 0]), 16);
        assert_eq!(nearest_of_256([255, 255, 255]), 231);
        assert_eq!(nearest_of_256([255, 135, 0]), 208);
    }

    #[test]
    fn blocks_fill_every_cell() {
        let mut canvas = Canvas::new(80, 40, 1.0);
        canvas.sky([1.0, 0.0, 0.0], [0.0, 0.0, 1.0]);
        for has_true_colour in [true, false] {
            let lines = encode_blocks(&canvas, 8, 2, has_true_colour);
            assert_eq!(lines.len(), 2);
            for line in lines {
                let glyphs = line.chars().filter(|c| QUADRANTS.contains(c)).count();
                assert_eq!(glyphs, 8);
            }
        }
    }
}
