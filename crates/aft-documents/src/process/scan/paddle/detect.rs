use super::image::{Point, Quad};

// PP-OCRv6_small_det_onnx @ 28fe5895c24fd108c19eb3e8479f4ab385fbfc62,
// inference.yml, PostProcess (DBPostProcess). The short-side guards come from
// PaddleOCR ppocr/postprocess/db_postprocess.py: min_size and min_size + 2.
const THRESHOLD: f32 = 0.2;
const BOX_THRESHOLD: f32 = 0.45;
const UNCLIP_RATIO: f32 = 1.4;
const CANDIDATES: usize = 3000;
const MIN_SIZE: f32 = 3.0;

fn cross(a: Point, b: Point, c: Point) -> f32 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

fn hull(points: &mut Vec<Point>) -> Vec<Point> {
    points.sort_unstable_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    points.dedup();
    let mut hull = Vec::new();
    for pass in [false, true] {
        let first = hull.len();
        for i in 0..points.len() {
            let p = points[if pass { points.len() - 1 - i } else { i }];
            while hull.len() >= first + 2
                && cross(hull[hull.len() - 2], hull[hull.len() - 1], p) <= 0.0
            {
                hull.pop();
            }
            hull.push(p);
        }
        hull.pop();
    }
    hull
}

fn dot(a: Point, b: Point) -> f32 {
    a.x * b.x + a.y * b.y
}

fn minimum_box(points: &[Point]) -> Option<Quad> {
    let mut best: Option<Quad> = None;
    for (&a, &b) in points.iter().zip(points.iter().cycle().skip(1)) {
        let dx = b.x - a.x;
        let dy = b.y - a.y;
        let len = dx.hypot(dy);
        if len <= f32::EPSILON {
            continue;
        }
        // Use the axis closest to horizontal as the top edge of the crop.
        let (x, y) = if dx.abs() >= dy.abs() {
            (dx, dy)
        } else {
            (dy, -dx)
        };
        let sign = x.signum() / len;
        let u = Point {
            x: x * sign,
            y: y * sign,
        };
        let v = Point { x: -u.y, y: u.x };
        let mut quad = Quad {
            u,
            v,
            left: f32::INFINITY,
            right: f32::NEG_INFINITY,
            top: f32::INFINITY,
            bottom: f32::NEG_INFINITY,
        };
        for &p in points {
            let x = dot(p, u);
            let y = dot(p, v);
            quad.left = quad.left.min(x);
            quad.right = quad.right.max(x);
            quad.top = quad.top.min(y);
            quad.bottom = quad.bottom.max(y);
        }
        if best.is_none_or(|old| quad.width() * quad.height() < old.width() * old.height()) {
            best = Some(quad);
        }
    }
    best
}

fn box_score(map: &[f32], width: usize, height: usize, quad: Quad) -> f32 {
    let corners = [
        quad.point(0.0, 0.0),
        quad.point(0.0, 1.0),
        quad.point(1.0, 0.0),
        quad.point(1.0, 1.0),
    ];
    let range = |f: fn(Point) -> f32, end: usize| {
        let lo = corners.iter().copied().map(f).fold(f32::INFINITY, f32::min);
        let hi = corners
            .iter()
            .copied()
            .map(f)
            .fold(f32::NEG_INFINITY, f32::max);
        (lo.floor() as usize).min(end - 1)..=(hi.ceil() as usize).min(end - 1)
    };
    let xs = range(|p| p.x, width);
    let mut sum = 0.0f64;
    let mut count = 0u32;
    for y in range(|p| p.y, height) {
        for x in xs.clone() {
            let p = Point {
                x: x as f32 + 0.5,
                y: y as f32 + 0.5,
            };
            if (quad.left..=quad.right).contains(&dot(p, quad.u))
                && (quad.top..=quad.bottom).contains(&dot(p, quad.v))
            {
                sum += f64::from(map[y * width + x]);
                count += 1;
            }
        }
    }
    (sum / f64::from(count.max(1))) as f32
}

pub(super) fn boxes(map: &[f32], width: usize, height: usize) -> Vec<Quad> {
    let mut mask: Vec<_> = map.iter().map(|&p| p > THRESHOLD).collect();
    let mut queue = Vec::new();
    let mut extents = vec![(usize::MAX, 0); height];
    let mut points = Vec::new();
    let mut result = Vec::new();
    let mut candidates = 0;
    for i in 0..mask.len() {
        if !mask[i] {
            continue;
        }
        candidates += 1;
        if candidates > CANDIDATES {
            break;
        }
        queue.push(i);
        mask[i] = false;
        let (mut top, mut bottom) = (height, 0);
        while let Some(index) = queue.pop() {
            let (x, y) = (index % width, index / width);
            top = top.min(y);
            bottom = bottom.max(y);
            extents[y].0 = extents[y].0.min(x);
            extents[y].1 = extents[y].1.max(x + 1);
            for row in y.saturating_sub(1)..=(y + 1).min(height - 1) {
                for col in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                    let neighbor = row * width + col;
                    if mask[neighbor] {
                        mask[neighbor] = false;
                        queue.push(neighbor);
                    }
                }
            }
        }
        // Only the two ends of each row can be on the convex hull. Use pixel
        // edges so that even a one-pixel component has well-defined measure.
        points.clear();
        for (y, extent) in extents.iter_mut().enumerate().take(bottom + 1).skip(top) {
            let (left, right) = std::mem::replace(extent, (usize::MAX, 0));
            if left < right {
                for x in [left, right] {
                    for y in [y, y + 1] {
                        points.push(Point {
                            x: x as f32,
                            y: y as f32,
                        });
                    }
                }
            }
        }
        let Some(quad) = minimum_box(&hull(&mut points)) else {
            continue;
        };
        if quad.width().min(quad.height()) < MIN_SIZE
            || box_score(map, width, height, quad) < BOX_THRESHOLD
        {
            continue;
        }
        let quad = quad.unclip(UNCLIP_RATIO);
        if quad.width().min(quad.height()) >= MIN_SIZE + 2.0 {
            result.push(quad.scaled(width as f32, height as f32));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_paddle_db_unclips_a_strong_region_and_rejects_a_weak_one() {
        let mut map = vec![0.0; 64 * 32];
        for y in 8..14 {
            for x in 16..40 {
                map[y * 64 + x] = 0.9;
            }
        }
        for y in 20..26 {
            for x in 16..40 {
                map[y * 64 + x] = 0.4;
            }
        }
        let boxes = boxes(&map, 64, 32);
        assert_eq!(boxes.len(), 1);
        let [left, bottom, right, top] = boxes[0].bounds();
        assert!(left < 16.0 / 64.0 && right > 40.0 / 64.0);
        assert!(bottom < 1.0 - 14.0 / 32.0 && top > 1.0 - 8.0 / 32.0);
    }
}
