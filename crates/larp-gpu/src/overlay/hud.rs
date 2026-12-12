//! Performance HUD only. Reuse the panel upload, output encoding and cache,
//! keeping proportional type and subpixel geometry out of the menu grid.
use super::{
    BACKGROUND, Band, CELL_W, GRAPH_BG, HUD_GROUP_DIV_PAD, HudGroup, HudToken, Look, MARK, Panel,
    Picture, Row, TARGET_MARK, Tone, draw_emblem, hud_token_width, row_height, size, top,
};
mod plot;
mod typeface;
pub(super) use typeface::slot;
use typeface::{
    Face::{Display, Figure, Label, Value},
    Font,
};

type Color = [u8; 3];
const WHITE: Color = [250, 248, 249];
const DIM: Color = [170, 165, 174];
const ACCENT: Color = [255, 79, 92];
const TRACK: Color = [46, 42, 49];
const LINE: Color = [47, 41, 46];

fn color(t: Tone) -> Color {
    match t {
        Tone::Heading => WHITE,
        Tone::Dim => DIM,
        Tone::Text => [225, 222, 228],
        Tone::Value => ACCENT,
        Tone::Later => [255, 160, 169],
        Tone::Now => [255, 203, 205],
        Tone::Fixed => [255, 193, 96],
        Tone::Rgb(c) => c,
    }
}

fn mix(a: Color, b: Color, k: f32) -> Color {
    std::array::from_fn(|i| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * k + 0.5) as u8)
}

struct Canvas {
    pic: Picture,
    look: Look,
    font: Font,
}

pub(super) fn raster(panel: &Panel, look: Look) -> Picture {
    let (w, h) = size(panel, &look);
    let (width, height) = (look.px(w).max(1), look.px(h).max(1));
    let mut canvas = Canvas {
        pic: Picture {
            width,
            height,
            pixels: vec![BACKGROUND; (width * height) as usize],
        },
        look,
        font: Font::new(),
    };
    canvas.rows(panel, look.margin, top(panel, &look), w - 2 * look.margin);
    canvas.pic
}

impl Canvas {
    // Rounded rectangle coverage at pixel centres. Also used for the narrow
    // tracks and swatches, whose ends would otherwise look square at low DPI.
    fn rect(&mut self, bounds: [f32; 4], radius: f32, color: Color) {
        let s = self.look.scale;
        let [l, t, r, b] = bounds.map(|v| v * s);
        if r <= l || b <= t {
            return;
        }
        let rad = (s * radius).min((r - l) * 0.5).min((b - t) * 0.5);
        for y in t as u32..(b.ceil() as u32).min(self.pic.height) {
            let fy = y as f32 + 0.5;
            let dy = (t + rad - fy).max(fy - b + rad).max(0.);
            let row = (y * self.pic.width) as usize;
            for x in l as u32..(r.ceil() as u32).min(self.pic.width) {
                let fx = x as f32 + 0.5;
                let dx = (l + rad - fx).max(fx - r + rad).max(0.);
                let a = if rad == 0. {
                    (r.min(fx + 0.5) - l.max(fx - 0.5)) * (b.min(fy + 0.5) - t.max(fy - 0.5))
                } else {
                    (rad + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0., 1.)
                };
                let p = &mut self.pic.pixels[row + x as usize];
                *p = mix(*p, color, a);
            }
        }
    }

    fn rows(&mut self, panel: &Panel, left: u32, mut y: u32, width: u32) {
        let (l, r) = (left as f32, (left + width) as f32);
        for row in &panel.rows {
            let h = row_height(&row.band, &self.look);
            let (t, b) = (y as f32, (y + h) as f32);
            let cy = (t + b) * 0.5;
            match &row.band {
                Band::Columns(parts) => {
                    let mut x = left;
                    for p in parts {
                        if x != left {
                            let mid = (x - CELL_W) as f32;
                            self.rect([mid, t, mid + 1., b], 0., LINE);
                        }
                        let w = p.columns as u32 * CELL_W;
                        self.rows(p, x, y, w);
                        x += w + 2 * CELL_W;
                    }
                }
                Band::HudBar { groups, right } => self.bar(groups, right, l, r, cy),
                Band::Rule => self.rect([l, cy, r, cy + 1.], 0., LINE),
                Band::Graph {
                    bars,
                    paired,
                    ref_line,
                } => self.plot([l, t + 3., r, b - 3.], bars, *paired, *ref_line, false),
                Band::Cores(bars) => {
                    let step = (r - l) / 16.;
                    for (i, &(v, tone)) in bars.iter().enumerate() {
                        let x = l + step * i as f32;
                        let base = b - 23.;
                        self.rect([x + 3., t + 3., x + step - 3., base], 3., TRACK);
                        self.rect(
                            [
                                x + 3.,
                                base - (base - t - 3.) * v as f32 / 255.,
                                x + step - 3.,
                                base,
                            ],
                            3.,
                            color(tone),
                        );
                    }
                    for span in &row.spans {
                        let mid = l + step * (span.column as f32 + 0.5);
                        self.text(
                            Label,
                            &span.text,
                            mid - Label.width(&span.text) / 2.,
                            b - 10.,
                            color(span.tone),
                        );
                    }
                }
                Band::DualMeter {
                    parts,
                    target,
                    budget,
                    thick,
                } => {
                    let half = *thick as f32 * 0.5;
                    self.rect([l, cy - half, r, cy + half], half, TRACK);
                    let pos = |n: u16| l + (r - l) * n as f32 / u16::MAX as f32;
                    let mut at = 0u16;
                    for &(len, c) in parts {
                        let end = at.saturating_add(len);
                        self.rect(
                            [pos(at), cy - half, pos(end), cy + half],
                            if parts.len() == 1 { half } else { 1. },
                            c,
                        );
                        at = end;
                    }
                    for (marker, c) in [(*target, TARGET_MARK), (*budget, MARK)] {
                        if let Some(n) = marker {
                            let x = pos(n).min(r - 1.);
                            self.rect([x, t, x + 1., b], 0., c);
                        }
                    }
                }
                Band::PoolRow { left, right } => {
                    let half = (r - l - 18.) * 0.5;
                    for (x, (name, val, c)) in std::iter::once((l, left))
                        .chain(right.as_ref().map(|p| (l + half + 18., p)))
                    {
                        self.rect([x, cy - 4., x + 8., cy + 4.], 3., *c);
                        self.text(Label, name, x + 16., cy, DIM);
                        self.text(Value, val, x + half - Value.width(val), cy, WHITE);
                    }
                }
                Band::Head => {
                    let mut x = l;
                    for (i, span) in row.spans.iter().enumerate() {
                        if span.tone == Tone::Value
                            && let Some(number) = span.text.strip_suffix(" ms")
                        {
                            let unit = r - Label.width("ms");
                            self.text(
                                Figure,
                                number,
                                unit - 6. - Figure.width(number),
                                cy + 4.,
                                WHITE,
                            );
                            self.text(Label, "ms", unit, cy + 6., DIM);
                            continue;
                        }
                        let face = if i == 0 { Display } else { Value };
                        let w = face.width(&span.text);
                        self.text(
                            face,
                            &span.text,
                            x,
                            if i == 0 { cy } else { cy + 7. },
                            color(span.tone),
                        );
                        x += w + 10.;
                    }
                }
                Band::Hardware => {
                    for s in &row.spans {
                        let face = if s.tone == Tone::Dim { Label } else { Value };
                        let x = if s.column == 0 {
                            l
                        } else {
                            l + s.column as f32 * CELL_W as f32 - face.width(&s.text)
                        };
                        self.text(face, &s.text, x, cy, color(s.tone));
                    }
                }
                Band::Percentiles => {
                    for (i, pair) in row.spans.chunks_exact(2).enumerate() {
                        let x = l + (r - l) * i as f32 / 4.;
                        self.text(Label, &pair[0].text, x, cy, DIM);
                        self.text(Value, &pair[1].text, x + 48., cy, color(pair[1].tone));
                    }
                }
                Band::Load {
                    fraction,
                    tone,
                    history,
                } => {
                    let mut x = l + 80.;
                    let end = r - 100.;
                    if !history.is_empty() {
                        let bins: Vec<_> = history.iter().map(|v| (*v, *tone)).collect();
                        self.plot([x, t + 2., x + 96., b - 2.], &bins, false, None, true);
                        x += 108.;
                    }
                    self.rect([x, cy - 4., end, cy + 4.], 4., TRACK);
                    self.rect(
                        [
                            x,
                            cy - 4.,
                            x + (end - x) * (*fraction as f32 / 255.),
                            cy + 4.,
                        ],
                        4.,
                        color(*tone),
                    );
                    self.line(row, l, r, cy);
                }
                Band::Section | Band::Plain => self.line(row, l, r, cy),
                _ => {}
            }
            y += h;
        }
    }

    fn line(&mut self, row: &Row, mut l: f32, r: f32, cy: f32) {
        let header = row.band == Band::Section;
        if header {
            self.rect([l, cy - 7., l + 4., cy + 7.], 2., ACCENT);
            l += 13.;
        }
        for (i, s) in row.spans.iter().enumerate() {
            let face = match (header, i) {
                (true, 0) | (false, 1) => Value,
                _ => Label,
            };
            let x = if i == 0 { l } else { r - face.width(&s.text) };
            self.text(face, &s.text, x, cy, color(s.tone));
        }
    }

    fn bar(&mut self, groups: &[HudGroup], right: &[HudToken], l: f32, r: f32, cy: f32) {
        let y = if self.look.accent_rail_top == Some(true) {
            0.
        } else {
            cy + 18.
        };
        self.rect([0., y, r + l, y + 2.], 0., [199, 38, 53]);
        let mut x = l;
        for (i, tokens) in groups
            .iter()
            .map(|g| g.tokens.as_slice())
            .chain((!right.is_empty()).then_some(right))
            .enumerate()
        {
            if i == groups.len() {
                x = r
                    - tokens.iter().map(hud_token_width).sum::<u32>() as f32
                    - (2 * HUD_GROUP_DIV_PAD + 1) as f32;
            }
            if i != 0 {
                x += HUD_GROUP_DIV_PAD as f32;
                self.rect([x, cy - 10., x + 1., cy + 10.], 0., LINE);
                x += HUD_GROUP_DIV_PAD as f32 + 1.;
            }
            for token in tokens {
                let end = x + hud_token_width(token) as f32;
                match token {
                    HudToken::Emblem => {
                        let s = self.look.scale;
                        draw_emblem(
                            &mut self.pic.pixels,
                            self.pic.width,
                            self.pic.height,
                            (x + 11.) * s,
                            cy * s,
                            20. * s,
                        );
                    }
                    HudToken::Text { text, tone, .. } => {
                        let face = if *tone == Tone::Dim { Label } else { Value };
                        self.text(face, text, end - face.width(text), cy, color(*tone));
                    }
                    HudToken::Dot { .. } => {
                        self.rect([end - 3., cy - 1.5, end, cy + 1.5], 1.5, DIM)
                    }
                    HudToken::Pill {
                        text,
                        fg,
                        bg,
                        border,
                        gap_before,
                    } => {
                        let left = x + *gap_before as f32;
                        self.rect([left, cy - 12., end, cy + 12.], 7., *border);
                        self.rect([left + 1., cy - 11., end - 1., cy + 11.], 6., *bg);
                        self.text(Value, text, (left + end - Value.width(text)) / 2., cy, *fg);
                    }
                    HudToken::Spark {
                        bars,
                        slots,
                        ref_line,
                        gap_before,
                    } => {
                        let slots = (*slots).clamp(16, 48) as usize;
                        let mut bins = vec![(0, Tone::Value); slots.saturating_sub(bars.len())];
                        bins.extend_from_slice(&bars[bars.len().saturating_sub(slots)..]);
                        self.plot(
                            [x + *gap_before as f32, cy - 12., end, cy + 12.],
                            &bins,
                            false,
                            *ref_line,
                            true,
                        );
                    }
                }
                x = end;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas() -> Canvas {
        Canvas {
            pic: Picture {
                width: 100,
                height: 40,
                pixels: vec![BACKGROUND; 4000],
            },
            look: Look::corner(1.0),
            font: Font::new(),
        }
    }

    #[test]
    fn trace_keeps_a_one_bin_spike_and_skips_uncollected_history() {
        let mut c = canvas();
        let bins = [0, 0, 40, 255, 40, 40, 40].map(|v| (v, Tone::Value));
        c.plot([0., 0., 100., 40.], &bins, false, None, false);
        assert!(
            c.pic
                .pixels
                .chunks_exact(100)
                .all(|row| row[..25].iter().all(|p| *p == GRAPH_BG))
        );
        assert!(c.pic.pixels[48..52].iter().any(|p| p[0] > 100));
        assert!((34..99).all(|x| c.pic.pixels[x..].iter().step_by(100).any(|p| p[0] > 100)));
    }

    #[test]
    fn gap_envelope_has_two_strokes_and_no_fill_below_the_minimum() {
        let mut c = canvas();
        let bins = [64, 192, 64, 192].map(|v| (v, Tone::Value));
        c.plot([0., 0., 100., 40.], &bins, true, None, false);
        let column: Vec<_> = c.pic.pixels[50..].iter().step_by(100).collect();
        assert!(column[10][0] > 180 && column[29][0] > 180);
        assert!(column[20][0] > GRAPH_BG[0] && column[20][0] < 150);
        assert_eq!(*column[35], GRAPH_BG);
    }

    #[test]
    fn meter_has_solid_center_and_antialiased_caps() {
        let mut c = canvas();
        c.rect([10., 10., 90., 20.], 5., ACCENT);
        assert_eq!(c.pic.pixels[1515], ACCENT);
        assert_eq!(c.pic.pixels[1010], BACKGROUND);
        assert!(
            c.pic.pixels[1010..1015]
                .iter()
                .any(|p| *p != BACKGROUND && *p != ACCENT)
        );
    }
}
