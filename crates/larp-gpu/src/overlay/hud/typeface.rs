//! Inter, Copyright (c) 2016 The Inter Project Authors. See OFL.txt.
//! Printable ASCII coverage from gta6-linux's perf_hud_font.bin at 2x.
//! Faces 0, 1, 3 and 4 (Medium, Semibold, Figure and Display) indexed by
//! code point minus 32. Each 10-byte record stores bitmap width, height,
//! left and top bearings, 1/64 px advance and byte offset to packed R8 rows.
//! Resample a glyph only once per panel raster, including fractional DPI.
use super::{Canvas, Color, mix};

#[derive(Clone, Copy)]
pub(super) enum Face {
    Label,
    Value,
    Figure,
    Display,
}

const FONT: &[u8] = include_bytes!("inter.bin");

struct Glyph {
    w: usize,
    h: usize,
    left: i32,
    top: i32,
    pixels: Vec<u8>,
}

impl Face {
    fn index(self, c: u8) -> usize {
        let c = if (32..=126).contains(&c) { c } else { b'?' };
        self as usize * 95 + (c - 32) as usize
    }

    fn factor(self) -> f32 {
        match self {
            Self::Display => 0.5,
            _ => 2. / 3.,
        }
    }

    fn advance(self, c: u8) -> f32 {
        let at = self.index(c) * 10 + 4;
        u16::from_le_bytes([FONT[at], FONT[at + 1]]) as f32 * (self.factor() / 64.)
    }

    pub(super) fn width(self, text: &str) -> f32 {
        text.bytes().map(|c| self.advance(c)).sum()
    }
}

// Reserve the same slot when a padded numeric token changes digits, decimal
// places or bus units. Its ink is proportional and aligned to the slot's end.
pub(in super::super) fn slot(text: &str) -> u32 {
    let text = if text == "G/s" { "M/s" } else { text };
    let width: f32 = text
        .bytes()
        .map(|c| {
            // Space and decimal points may replace a digit in a live field.
            let key = if matches!(c, b' ' | b'.' | b'0'..=b'9') {
                b'0'
            } else {
                c
            };
            Face::Value.advance(key).max(Face::Label.advance(key))
        })
        .sum();
    width.ceil() as u32
}

impl Glyph {
    fn new(index: usize, k: f32) -> Self {
        let r = &FONT[index * 10..][..10];
        let (w, h) = (r[0] as usize, r[1] as usize);
        let offset = u32::from_le_bytes(r[6..10].try_into().unwrap()) as usize;
        let src = &FONT[offset..offset + w * h];
        let scaled = |v: usize| (v as f32 * k).round().max(1.) as usize;
        let mut glyph = Self {
            w: scaled(w),
            h: scaled(h),
            left: (r[2] as i8 as f32 * k).round() as i32,
            top: (r[3] as i8 as f32 * k).round() as i32,
            pixels: Vec::new(),
        };
        if src.is_empty() {
            glyph.h = 0;
            return glyph;
        }
        let dx = w as f32 / glyph.w as f32;
        let dy = h as f32 / glyph.h as f32;
        glyph.pixels.reserve(glyph.w * glyph.h);
        for y in 0..glyph.h {
            let y0 = y as f32 * dy;
            let y1 = y0 + dy;
            for x in 0..glyph.w {
                let x0 = x as f32 * dx;
                let x1 = x0 + dx;
                let mut coverage = 0.;
                for j in y0 as usize..h.min(y1.ceil() as usize) {
                    let height = y1.min((j + 1) as f32) - y0.max(j as f32);
                    for i in x0 as usize..w.min(x1.ceil() as usize) {
                        let width = x1.min((i + 1) as f32) - x0.max(i as f32);
                        coverage += src[j * w + i] as f32 * width * height;
                    }
                }
                glyph.pixels.push((coverage / (dx * dy)).round() as u8);
            }
        }
        glyph
    }
}

pub(super) struct Font(Vec<Option<Glyph>>);

impl Font {
    pub(super) fn new() -> Self {
        Self((0..4 * 95).map(|_| None).collect())
    }
}

impl Canvas {
    pub(super) fn text(&mut self, face: Face, text: &str, x: f32, cy: f32, color: Color) {
        let scale = self.look.scale;
        let mut pen = x * scale;
        let baseline =
            ((cy + match face {
                Face::Display => 15.,
                Face::Figure => 8.,
                _ => 6.,
            }) * scale)
                .round() as i32;
        let stride = self.pic.width as usize;
        for c in text.bytes() {
            let index = face.index(c);
            let glyph =
                self.font.0[index].get_or_insert_with(|| Glyph::new(index, scale * face.factor()));
            let left = pen.round() as i32 + glyph.left;
            let top = baseline + glyph.top;
            for y in 0..glyph.h {
                let row = (top + y as i32) as usize;
                if row >= self.pic.height as usize {
                    continue;
                }
                for x in 0..glyph.w {
                    let col = (left + x as i32) as usize;
                    let a = glyph.pixels[y * glyph.w + x];
                    if col < stride && a != 0 {
                        let p = &mut self.pic.pixels[row * stride + col];
                        *p = mix(*p, color, a as f32 / 255.);
                    }
                }
            }
            pen += face.advance(c) * scale;
        }
    }
}
