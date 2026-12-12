//! Time bins stay anchored to their sample positions. Join their extrema
//! directly so a short spike never disappears into a moving average.
use super::{Canvas, Color, GRAPH_BG, Tone, mix};

#[derive(Clone, Copy)]
struct Point {
    x: f32,
    y: f32,
    color: Color,
}

impl Canvas {
    // Visit only the short vertical interval crossed in each pixel column.
    // Distance to the segment gives an antialiased stroke even on steep edges.
    fn stroke(&mut self, a: Point, b: Point, r: f32) {
        let dx = b.x - a.x;
        let dy = b.y - a.y;
        let len2 = (dx * dx + dy * dy).max(0.001);
        let pad = r + 0.5;
        let y_at = |x: f32| a.y + dy * ((x - a.x) / dx.max(0.001)).clamp(0., 1.);
        for x in (a.x - pad) as u32..((b.x + pad).ceil() as u32).min(self.pic.width) {
            let cx = x as f32 + 0.5;
            let (y0, y1) = (y_at(cx - pad), y_at(cx + pad));
            for y in
                (y0.min(y1) - pad) as u32..((y0.max(y1) + pad).ceil() as u32).min(self.pic.height)
            {
                let (u, v) = (cx - a.x, y as f32 + 0.5 - a.y);
                let t = ((u * dx + v * dy) / len2).clamp(0., 1.);
                let d = ((u - dx * t).powi(2) + (v - dy * t).powi(2)).sqrt();
                if d < pad {
                    let p = &mut self.pic.pixels[(y * self.pic.width + x) as usize];
                    *p = mix(*p, mix(a.color, b.color, t), (pad - d).min(1.));
                }
            }
        }
    }

    pub(super) fn plot(
        &mut self,
        rect: [f32; 4],
        bins: &[(u8, Tone)],
        paired: bool,
        reference: Option<u8>,
        small: bool,
    ) {
        let scale = self.look.scale;
        let [left, top, right, bottom] = rect.map(|v| (v * scale).round());
        let radius = if small { 0.8 } else { 1.15 } * scale;
        let pad = radius.max(0.75);
        let base = bottom - pad;
        let span = (base - top - pad).max(0.);
        let at = |v: u8| base - span * v as f32 / 255.;
        let stride = if paired { 2 } else { 1 };
        let count = bins.len() / stride;
        if count == 0 || right - left <= 2. * pad {
            return;
        }
        let step = (right - left - 2. * pad) / count.saturating_sub(1).max(1) as f32;
        let point = |i: usize, low: bool| {
            let (v, t) = bins[i * stride + usize::from(paired && !low)];
            let color = if low {
                [255, 184, 184]
            } else {
                super::color(t)
            };
            Point {
                x: left + pad + i as f32 * step,
                y: at(v),
                color,
            }
        };
        // Zero-height leading bins are history we haven't collected yet.
        let first = (0..count)
            .find(|i| bins[i * stride + stride - 1].0 > 0)
            .unwrap_or(count);
        let guide = reference.map(|r| at(r) as u32);
        let dash = (scale * 4.).max(2.) as u32;
        for x in left as u32..(right as u32).min(self.pic.width) {
            let pos = ((x as f32 + 0.5 - left - pad) / step).clamp(0., (count - 1) as f32);
            let i = pos as usize;
            let j = (i + 1).min(count - 1);
            let a = point(i, false);
            let b = point(j, false);
            let upper = a.y + (b.y - a.y) * pos.fract();
            let lower = if paired {
                point(i, true).y * (1. - pos.fract()) + point(j, true).y * pos.fract()
            } else {
                bottom
            };
            let ink = mix(a.color, b.color, pos.fract());
            for y in top as u32..(bottom as u32).min(self.pic.height) {
                let mut bg = if small { super::BACKGROUND } else { GRAPH_BG };
                let fy = y as f32 + 0.5;
                if i >= first && fy >= upper && fy < lower && lower > upper {
                    let opacity = 0.07 + 0.31 * (lower - fy) / (lower - upper);
                    bg = mix(bg, ink, opacity);
                }
                if Some(y) == guide && (x - left as u32) / dash % 2 == 0 {
                    bg = mix(bg, [222, 208, 212], 0.36);
                }
                self.pic.pixels[(y * self.pic.width + x) as usize] = bg;
            }
        }
        if first == count {
            return;
        }
        for low in [true, false] {
            if low && !paired {
                continue;
            }
            let mut last = point(first, low);
            for i in first + 1..count {
                let next = point(i, low);
                self.stroke(last, next, radius.max(0.62));
                last = next;
            }
            if first + 1 == count {
                self.stroke(last, last, pad);
            }
        }
    }
}
