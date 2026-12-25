pub type Rgb = [f32; 3];

pub const fn hex(code: u32) -> Rgb {
    [
        ((code >> 16) & 255) as f32 / 255.0,
        ((code >> 8) & 255) as f32 / 255.0,
        (code & 255) as f32 / 255.0,
    ]
}

pub fn blend(from: Rgb, to: Rgb, amount: f32) -> Rgb {
    let amount = amount.clamp(0.0, 1.0);
    std::array::from_fn(|i| from[i] + (to[i] - from[i]) * amount)
}

pub fn ease_out(progress: f32) -> f32 {
    1.0 - (1.0 - progress.clamp(0.0, 1.0)).powi(3)
}

pub fn scatter(seed: u32) -> f32 {
    let mut bits = seed.wrapping_mul(0x9E37_79B9) ^ 0x5bd1_e995;
    bits = (bits ^ (bits >> 15)).wrapping_mul(0x85eb_ca6b);
    bits = (bits ^ (bits >> 13)).wrapping_mul(0xc2b2_ae35);
    ((bits ^ (bits >> 16)) >> 8) as f32 / 16_777_216.0
}

const CORNER_RADIUS: f32 = 12.0;

// Scenes draw in logical units (a cell is 20 units tall); `scale` maps them to pixels.
pub struct Canvas {
    pub width: usize,
    pub height: usize,
    scale: f32,
    pixels: Vec<Rgb>,
}

impl Canvas {
    pub fn new(width: usize, height: usize, scale: f32) -> Canvas {
        Canvas {
            width,
            height,
            scale,
            pixels: vec![[0.0; 3]; width * height],
        }
    }

    pub fn logical_size(&self) -> (f32, f32) {
        (
            self.width as f32 / self.scale,
            self.height as f32 / self.scale,
        )
    }

    fn pixel_bounds(&self, bounds: [f32; 4]) -> [usize; 4] {
        let start = |at: f32| (at * self.scale - 1.0).max(0.0) as usize;
        let end = |at: f32, size: usize| ((at * self.scale + 2.0).max(0.0) as usize).min(size);
        [
            start(bounds[0]),
            start(bounds[1]),
            end(bounds[2], self.width),
            end(bounds[3], self.height),
        ]
    }

    pub fn pixel(&self, x: usize, y: usize) -> Rgb {
        self.pixels[y * self.width + x]
    }

    // Outside the rounded corners the terminal's own background shows through.
    pub fn is_visible(&self, x: usize, y: usize) -> bool {
        let radius = (CORNER_RADIUS * self.scale).min(self.height as f32 / 4.0);
        let beyond = |at: f32, size: f32| (radius - at).max(at - (size - radius)).max(0.0);
        let dx = beyond(x as f32 + 0.5, self.width as f32);
        let dy = beyond(y as f32 + 0.5, self.height as f32);
        dx * dx + dy * dy <= radius * radius
    }

    pub fn sky(&mut self, top: Rgb, bottom: Rgb) {
        for y in 0..self.height {
            let colour = blend(top, bottom, y as f32 / self.height as f32);
            self.pixels[y * self.width..(y + 1) * self.width].fill(colour);
        }
    }

    // `distance` is negative inside the shape; edges are anti-aliased.
    pub fn shape(
        &mut self,
        bounds: [f32; 4],
        distance: impl Fn(f32, f32) -> f32,
        paint: impl Fn(f32, f32) -> (Rgb, f32),
    ) {
        let [left, top, right, bottom] = self.pixel_bounds(bounds);
        for y in top..bottom {
            for x in left..right {
                let (px, py) = ((x as f32 + 0.5) / self.scale, (y as f32 + 0.5) / self.scale);
                let coverage = (0.5 - distance(px, py) * self.scale).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    let (colour, alpha) = paint(px, py);
                    let pixel = &mut self.pixels[y * self.width + x];
                    *pixel = blend(*pixel, colour, coverage * alpha);
                }
            }
        }
    }

    pub fn disc(&mut self, cx: f32, cy: f32, radius: f32, colour: Rgb, alpha: f32) {
        self.shape(
            [cx - radius, cy - radius, cx + radius, cy + radius],
            |x, y| (x - cx).hypot(y - cy) - radius,
            |_, _| (colour, alpha),
        );
    }

    pub fn ring(&mut self, cx: f32, cy: f32, radius: f32, thickness: f32, colour: Rgb, alpha: f32) {
        let reach = radius + thickness;
        self.shape(
            [cx - reach, cy - reach, cx + reach, cy + reach],
            |x, y| ((x - cx).hypot(y - cy) - radius).abs() - thickness / 2.0,
            |_, _| (colour, alpha),
        );
    }

    pub fn block(
        &mut self,
        [left, top, right, bottom]: [f32; 4],
        radius: f32,
        top_colour: Rgb,
        bottom_colour: Rgb,
        alpha: f32,
    ) {
        if right <= left || bottom <= top {
            return;
        }
        let (cx, cy) = ((left + right) / 2.0, (top + bottom) / 2.0);
        let (half_w, half_h) = ((right - left) / 2.0, (bottom - top) / 2.0);
        let radius = radius.min(half_w).min(half_h);
        self.shape(
            [left, top, right, bottom],
            |x, y| {
                let dx = (x - cx).abs() - half_w + radius;
                let dy = (y - cy).abs() - half_h + radius;
                dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius
            },
            |_, y| {
                let depth = (y - top) / (bottom - top);
                (blend(top_colour, bottom_colour, depth), alpha)
            },
        );
    }

    pub fn line(
        &mut self,
        from: (f32, f32),
        to: (f32, f32),
        thickness: f32,
        colour: Rgb,
        alpha: f32,
    ) {
        let half = thickness / 2.0;
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let length_squared = (dx * dx + dy * dy).max(0.0001);
        self.shape(
            [
                from.0.min(to.0) - half,
                from.1.min(to.1) - half,
                from.0.max(to.0) + half,
                from.1.max(to.1) + half,
            ],
            |x, y| {
                let along =
                    (((x - from.0) * dx + (y - from.1) * dy) / length_squared).clamp(0.0, 1.0);
                (x - from.0 - dx * along).hypot(y - from.1 - dy * along) - half
            },
            |_, _| (colour, alpha),
        );
    }
}
