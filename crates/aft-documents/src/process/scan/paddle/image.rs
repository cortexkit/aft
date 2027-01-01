use super::super::pixels::Raster;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Point {
    pub x: f32,
    pub y: f32,
}

// u and v are perpendicular unit vectors. Bounds are projections on those axes.
#[derive(Clone, Copy, Debug)]
pub(super) struct Quad {
    pub u: Point,
    pub v: Point,
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
}

impl Quad {
    pub fn width(self) -> f32 {
        self.right - self.left
    }

    pub fn height(self) -> f32 {
        self.bottom - self.top
    }

    pub fn point(self, x: f32, y: f32) -> Point {
        let u = self.left + x * self.width();
        let v = self.top + y * self.height();
        Point {
            x: u * self.u.x + v * self.v.x,
            y: u * self.u.y + v * self.v.y,
        }
    }

    pub fn unclip(self, ratio: f32) -> Self {
        // The DB offset is area * ratio / perimeter. The minimum-area box
        // around the rounded offset of a rectangle expands equally on all sides.
        let margin = self.width() * self.height() * ratio / (2.0 * (self.width() + self.height()));
        Self {
            left: self.left - margin,
            right: self.right + margin,
            top: self.top - margin,
            bottom: self.bottom + margin,
            ..self
        }
    }

    pub fn bounds(self) -> [f64; 4] {
        let mut bounds = [1.0f64, 1.0, 0.0, 0.0];
        for (x, y) in [(0.0, 0.0), (0.0, 1.0), (1.0, 0.0), (1.0, 1.0)] {
            let p = self.point(x, y);
            bounds[0] = bounds[0].min(f64::from(p.x));
            bounds[1] = bounds[1].min(1.0 - f64::from(p.y));
            bounds[2] = bounds[2].max(f64::from(p.x));
            bounds[3] = bounds[3].max(1.0 - f64::from(p.y));
        }
        bounds.map(|side| side.clamp(0.0, 1.0))
    }

    pub fn scaled(self, width: f32, height: f32) -> Self {
        // Detector axes are measured in pixels. Transform the axes, not their
        // projections, because rounding each side to 32 changes the aspect ratio.
        let map = |p: Point| Point {
            x: p.x / width,
            y: p.y / height,
        };
        Self {
            u: map(self.u),
            v: map(self.v),
            ..self
        }
    }

    pub fn page_ratio(self, raster: &Raster) -> f32 {
        let length = |p: Point| (p.x * raster.width as f32).hypot(p.y * raster.height as f32);
        self.width() * length(self.u) / (self.height() * length(self.v))
    }
}

pub(super) fn sample(raster: &Raster, point: Point) -> f32 {
    let coordinate = |value: f32, size: u32| {
        let pixel = (value * size as f32 - 0.5).clamp(0.0, (size - 1) as f32);
        let first = pixel as usize;
        (
            first,
            (first + 1).min(size as usize - 1),
            pixel - first as f32,
        )
    };
    let (x0, x1, dx) = coordinate(point.x, raster.width);
    let (y0, y1, dy) = coordinate(point.y, raster.height);
    let at = |x, y| f32::from(raster.gray[y * raster.width as usize + x]);
    let mix = |a, b, weight| a + (b - a) * weight;
    mix(
        mix(at(x0, y0), at(x1, y0), dx),
        mix(at(x0, y1), at(x1, y1), dx),
        dy,
    )
}

pub(super) fn turn(raster: &Raster, turns: u8) -> Raster {
    let (width, height) = if turns % 2 == 0 {
        (raster.width, raster.height)
    } else {
        (raster.height, raster.width)
    };
    let mut gray = Vec::with_capacity(raster.gray.len());
    for y in 0..height {
        for x in 0..width {
            let (sx, sy) = match turns % 4 {
                1 => (raster.width - 1 - y, x),
                2 => (raster.width - 1 - x, raster.height - 1 - y),
                3 => (y, raster.height - 1 - x),
                _ => (x, y),
            };
            gray.push(raster.gray[(sy * raster.width + sx) as usize]);
        }
    }
    Raster {
        width,
        height,
        gray,
    }
}
