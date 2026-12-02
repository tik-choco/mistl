//! The wire pattern is defined by ../stream-lab/pattern.mjs.
use std::str::FromStr;

use serde::Serialize;

pub const CELLS: usize = 32;
pub const BAND_HEIGHT_FRAC: f32 = 1.0 / 12.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bands {
    pub counter: u32,
    pub clock_low32: u32,
}

pub fn check_byte(counter: u32) -> u8 {
    (counter ^ (counter >> 8) ^ (counter >> 16) ^ 0xa5) as u8
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Roi {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl FromStr for Roi {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let v: Vec<u32> = value.split(',').map(str::parse).collect::<Result<_, _>>()?;
        anyhow::ensure!(
            v.len() == 4 && v[2] >= 64 && v[3] >= 24,
            "expected x,y,w,h (w >= 64, h >= 24)"
        );
        Ok(Self {
            x: v[0],
            y: v[1],
            w: v[2],
            h: v[3],
        })
    }
}

/// A borrowed plane, including row pitch and bottom-up RGB32 support.
pub struct Pixels<'a> {
    data: &'a [u8],
    pub w: u32,
    pub h: u32,
    stride: usize,
    bpp: usize,
    bottom_up: bool,
}

impl<'a> Pixels<'a> {
    pub fn new(data: &'a [u8], w: u32, h: u32, stride: i32, bpp: usize) -> anyhow::Result<Self> {
        let pitch = stride.unsigned_abs() as usize;
        anyhow::ensure!(
            w > 0
                && h > 0
                && (bpp == 1 || bpp == 4)
                && pitch >= w as usize * bpp
                && pitch
                    .checked_mul(h as usize)
                    .is_some_and(|n| n <= data.len()),
            "invalid image dimensions or stride"
        );
        Ok(Self {
            data,
            w,
            h,
            stride: pitch,
            bpp,
            bottom_up: stride < 0,
        })
    }

    fn at(&self, x: u32, y: u32) -> f32 {
        let row = if self.bottom_up { self.h - 1 - y } else { y };
        let p = row as usize * self.stride + x as usize * self.bpp;
        if self.bpp == 1 {
            self.data[p] as f32
        } else {
            // BGRA; disregard alpha. Rec. 709 luma coefficients.
            (self.data[p] as f32 * 0.0722)
                + (self.data[p + 1] as f32 * 0.7152)
                + (self.data[p + 2] as f32 * 0.2126)
        }
    }

    fn sample(&self, x: f32, y: f32) -> f32 {
        self.at(
            x.floor().clamp(0., self.w as f32 - 1.) as u32,
            y.floor().clamp(0., self.h as f32 - 1.) as u32,
        )
    }

    pub fn full(&self) -> Roi {
        Roi {
            x: 0,
            y: 0,
            w: self.w,
            h: self.h,
        }
    }

    pub fn contains(&self, r: Roi) -> bool {
        r.w >= 64
            && r.h >= 24
            && r.x.checked_add(r.w).is_some_and(|x| x <= self.w)
            && r.y.checked_add(r.h).is_some_and(|y| y <= self.h)
    }
}

#[derive(Clone, Copy, Debug)]
struct Read {
    bands: Bands,
    score: f32,
}

fn read(p: &Pixels<'_>, r: Roi) -> Option<Read> {
    if !p.contains(r) {
        return None;
    }
    let cw = r.w as f32 / CELLS as f32;
    let bh = r.h as f32 * BAND_HEIGHT_FRAC;
    let mut words = [0u32; 2];
    let mut score = 0.;
    let mut first_threshold = 128.;
    for b in 0..2 {
        let mut cells = [[0.; 5]; CELLS];
        let mut lo = 255f32;
        let mut hi = 0f32;
        for (i, samples) in cells.iter_mut().enumerate() {
            let x = r.x as f32 + (i as f32 + 0.5) * cw;
            let y = r.y as f32 + (b as f32 + 0.5) * bh;
            *samples = [
                p.sample(x, y),
                p.sample(x - 0.16 * cw, y),
                p.sample(x + 0.16 * cw, y),
                p.sample(x, y - 0.16 * bh),
                p.sample(x, y + 0.16 * bh),
            ];
            // Median anchors the adaptive threshold instead of a stray pixel.
            let mut sorted = *samples;
            sorted.sort_unstable_by(f32::total_cmp);
            lo = lo.min(sorted[2]);
            hi = hi.max(sorted[2]);
        }
        let range = hi - lo;
        if b == 0 && range < 24. {
            return None;
        }
        let threshold = if range >= 24. {
            (lo + hi) / 2.
        } else {
            first_threshold
        };
        if b == 0 {
            first_threshold = threshold;
        }
        let mut margin = 0.;
        for (i, samples) in cells.iter().enumerate() {
            if samples.iter().filter(|&&v| v >= threshold).count() >= 3 {
                words[b] |= 1 << i;
            }
            // Reward uniformly classified cell interiors and high contrast.
            for &v in samples {
                margin += (v - threshold).abs().min(range / 2.);
            }
        }
        score += margin / (CELLS * 5) as f32;
        if b == 0 && (words[0] >> 24) as u8 != check_byte(words[0] & 0xffffff) {
            return None;
        }
    }
    Some(Read {
        bands: Bands {
            counter: words[0] & 0xffffff,
            clock_low32: words[1],
        },
        score,
    })
}

pub fn decode(p: &Pixels<'_>, r: Roi) -> Option<Bands> {
    read(p, r).map(|v| v.bands)
}

/// Signed difference modulo 2^32, identical to expandClock near receivedAt.
pub fn latency_ms(clock_low32: u32, received_at: u64) -> i64 {
    (received_at as u32).wrapping_sub(clock_low32) as i32 as i64
}

/// Best-effort locator for a mostly front-facing 16:9 (or 4:3) video.
/// Look for a horizontal strip of two-tone runs, then test the band geometry.
/// Clock plausibility is used only for live auto-location, not explicit ROIs.
pub fn locate(p: &Pixels<'_>, now: Option<u64>) -> Option<(Roi, Bands)> {
    let mut best: Option<(Roi, Read)> = None;
    let plausible =
        |v: Read| now.is_none_or(|t| latency_ms(v.bands.clock_low32, t).abs() <= 300_000);
    let mut consider = |r: Roi| {
        if let Some(v) = read(p, r)
            && plausible(v)
            && v.score >= 25.
            && best.is_none_or(|(_, old)| v.score > old.score)
        {
            best = Some((r, v));
        }
    };
    consider(p.full());
    // Locate on a sparse row grid. Mid-tone gaps bracket the band in most
    // scenes; adjacent high/low runs need not be equal (consecutive bits).
    let y_step = (p.h / 180).max(2);
    let x_step = (p.w / 1000).max(1);
    for y in (0..p.h).step_by(y_step as usize) {
        let row: Vec<f32> = (0..p.w)
            .step_by(x_step as usize)
            .map(|x| p.at(x, y))
            .collect();
        let lo = row.iter().copied().fold(255., f32::min);
        let hi = row.iter().copied().fold(0., f32::max);
        let range = hi - lo;
        if range < 45. {
            continue;
        }
        let class = |v: f32| {
            if v < lo + range * 0.25 {
                -1
            } else if v > hi - range * 0.25 {
                1
            } else {
                0
            }
        };
        let mut start = 0;
        let mut end = 0;
        let mut prev = 0;
        let mut edges = Vec::new();
        let mut strips = Vec::new();
        for (i, &v) in row.iter().enumerate() {
            let c = class(v);
            if c == 0 {
                continue;
            }
            if prev == 0 || i - end > (6 / x_step).max(2) as usize {
                if edges.len() >= 6 {
                    strips.push((start, end, std::mem::take(&mut edges)));
                }
                edges.clear();
                start = i;
            } else if c != prev {
                edges.push((i + end) as f32 * 0.5 * x_step as f32);
            }
            prev = c;
            end = i;
        }
        if edges.len() >= 6 {
            strips.push((start, end, edges));
        }
        for (start, end, edges) in strips {
            let a = (start * x_step as usize) as f32;
            let z = ((end + 1) * x_step as usize).min(p.w as usize) as f32;
            let mut spans = vec![(a, z - a)];
            // If a band blends into the background, infer its cell pitch
            // from nearby transitions, then try the possible grid origins.
            let mut gaps: Vec<_> = edges
                .windows(2)
                .map(|e| e[1] - e[0])
                .filter(|d| *d >= 2.)
                .collect();
            gaps.sort_unstable_by(f32::total_cmp);
            if gaps.len() >= 5 {
                let pitch = gaps[gaps.len() / 4];
                let first = edges[0];
                let last = *edges.last().unwrap();
                let cells = ((last - first) / pitch).round();
                if (7. ..=31.).contains(&cells) {
                    let pitch = (last - first) / cells;
                    let width = pitch * 32.;
                    let aligned = edges
                        .iter()
                        .filter(|&&e| {
                            let n = (e - first) / pitch;
                            (n - n.round()).abs() < 0.22
                        })
                        .count();
                    if aligned * 5 >= edges.len() * 4 {
                        for k in 1..=(32 - cells as u32) {
                            spans.push((first - k as f32 * pitch, width));
                        }
                    }
                }
            }
            for (left, width) in spans {
                if left < 0. || width < 96. || left + width > p.w as f32 + 1. {
                    continue;
                }
                for aspect in [16. / 9., 4. / 3.] {
                    let height = width / aspect;
                    let bh = height / 12.;
                    // Mostly clock-band rows (the clock has more transitions).
                    for band_pos in [1.5, 1.2, 1.8, 0.5] {
                        let top = y as f32 - bh * band_pos;
                        if top < 0. || top + height > p.h as f32 + 1. {
                            continue;
                        }
                        consider(Roi {
                            x: left.round() as u32,
                            y: top.round() as u32,
                            w: width.round() as u32,
                            h: height.round() as u32,
                        });
                    }
                }
            }
        }
    }
    best.map(|(r, v)| (r, v.bands))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GrayImage, Luma, imageops};

    const EXPECTED: Bands = Bands {
        counter: 0x123456,
        clock_low32: 0x89abcdef,
    };

    fn render(w: u32, h: u32, corrupt: bool) -> GrayImage {
        let c = EXPECTED.counter;
        let words = [
            c | (((check_byte(c) ^ u8::from(corrupt)) as u32) << 24),
            EXPECTED.clock_low32,
        ];
        // Match floor/ceil canvas rectangles; later cells overwrite earlier.
        let mut img = GrayImage::from_pixel(w, h, Luma([110]));
        for (b, word) in words.into_iter().enumerate() {
            let bh = h as f64 / 12.;
            let cw = w as f64 / 32.;
            for i in 0..32 {
                let x = (i as f64 * cw).floor() as u32;
                let y = (b as f64 * bh).floor() as u32;
                for yy in y..(y + bh.ceil() as u32).min(h) {
                    for xx in x..(x + cw.ceil() as u32).min(w) {
                        img.put_pixel(xx, yy, Luma([if word & (1 << i) != 0 { 255 } else { 0 }]));
                    }
                }
            }
        }
        img
    }

    fn pixels(img: &GrayImage) -> Pixels<'_> {
        Pixels::new(
            img.as_raw(),
            img.width(),
            img.height(),
            img.width() as i32,
            1,
        )
        .unwrap()
    }

    #[test]
    fn exact_and_corrupt() {
        for corrupt in [false, true] {
            let im = render(963, 541, corrupt);
            let p = pixels(&im);
            assert_eq!(decode(&p, p.full()), (!corrupt).then_some(EXPECTED));
        }
    }

    #[test]
    fn scale_blur_and_grade() {
        let im = render(960, 540, false);
        let im = imageops::resize(&im, 384, 216, imageops::FilterType::Triangle);
        let mut im = imageops::blur(&im, 2.0);
        for px in im.pixels_mut() {
            px.0[0] = (150. + px.0[0] as f32 * 0.35) as u8;
        }
        let p = pixels(&im);
        assert_eq!(decode(&p, p.full()), Some(EXPECTED));
    }

    #[test]
    fn mild_perspective() {
        let src = render(640, 360, false);
        // A mild projective warp: x-scale varies with y, and the horizontal
        // band edges tilt slightly. Keep the original bounding ROI.
        let im = GrayImage::from_fn(640, 360, |x, y| {
            let scale = 1.0 + 0.016 * (y as f32 / 360. - 0.5);
            let sx = (x as f32 - 320.) / scale + 320.;
            let sy = y as f32 + (x as f32 / 640. - 0.5) * 9.;
            *src.get_pixel(sx.clamp(0., 639.) as u32, sy.clamp(0., 359.) as u32)
        });
        let p = pixels(&im);
        assert_eq!(decode(&p, p.full()), Some(EXPECTED));
    }

    #[test]
    fn embedded() {
        let mut im = GrayImage::from_pixel(1000, 700, Luma([105]));
        let src = render(640, 360, false);
        imageops::replace(&mut im, &src, 123, 181);
        let p = pixels(&im);
        let roi = Roi {
            x: 123,
            y: 181,
            w: 640,
            h: 360,
        };
        assert_eq!(decode(&p, roi), Some(EXPECTED));
        assert_eq!(locate(&p, None).map(|(_, b)| b), Some(EXPECTED));
    }

    #[test]
    fn scaled_graded_embedded() {
        let src = render(960, 540, false);
        let src = imageops::resize(&src, 384, 216, imageops::FilterType::Triangle);
        let mut src = imageops::blur(&src, 1.4);
        for px in src.pixels_mut() {
            px.0[0] = (35. + px.0[0] as f32 * 0.7) as u8;
        }
        let mut im = GrayImage::from_pixel(900, 600, Luma([110]));
        imageops::replace(&mut im, &src, 192, 174);
        let p = pixels(&im);
        let roi = Roi {
            x: 192,
            y: 174,
            w: 384,
            h: 216,
        };
        assert_eq!(decode(&p, roi), Some(EXPECTED));
        assert_eq!(
            locate(&p, Some(EXPECTED.clock_low32 as u64 + 40)).map(|(_, b)| b),
            Some(EXPECTED)
        );
    }

    #[test]
    fn wrapped_clock() {
        assert_eq!(latency_ms(u32::MAX - 3, (1u64 << 32) + 5), 9);
    }
}
