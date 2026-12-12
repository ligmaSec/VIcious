//! One shared sampler, six Full layouts. Chart columns represent elapsed time.
//! Each interval participates once in the percentiles, independent of how
//! many columns its width covers.
use super::super::{LAYOUT, hardware, samples};
use super::*;

const WIDTH: u16 = 38;
const WINDOW: f32 = 6000.0;

fn columns(parts: Vec<Vec<Row>>) -> Row {
    Row {
        band: Band::Columns(
            parts
                .into_iter()
                .map(|rows| Panel {
                    columns: WIDTH,
                    rows,
                })
                .collect(),
        ),
        spans: vec![],
    }
}

fn section(width: u16, label: &str, value: &str) -> Row {
    let mut r = line(width, label, value, Tone::Dim);
    r.band = Band::Section;
    r.spans[0].tone = Tone::Value;
    r
}

fn stats(values: &[f32]) -> Option<[f32; 4]> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable_by(f32::total_cmp);
    Some([50, 95, 99, 100].map(|p| {
        let rank = p * (sorted.len() - 1);
        let lo = sorted[rank / 100];
        let hi = sorted[rank.div_ceil(100)];
        lo + (hi - lo) * (rank % 100) as f32 / 100.
    }))
}

fn chart(history: impl DoubleEndedIterator<Item = f32>, width: u16, output: bool) -> Vec<Row> {
    // A long gap can overlap every time bin of alternating short/long
    // presents. Keep both extrema for the outline of each bin.
    let stride = if output { 2 } else { 1 };
    let n = width as usize * 4 / stride;
    let mut points = vec![0.0f32; n * stride];
    let mut values = Vec::new();
    let mut elapsed = 0.0;
    for ms in history.rev().filter(|v| v.is_finite() && *v > 0.0) {
        if elapsed >= WINDOW {
            break;
        }
        values.push(ms);
        let right = n - (n as f32 * elapsed / WINDOW).floor() as usize;
        elapsed = (elapsed + ms).min(WINDOW);
        let left = n - (n as f32 * elapsed / WINDOW).ceil() as usize;
        for bin in points[left * stride..right * stride].chunks_exact_mut(stride) {
            if output && (bin[0] == 0. || bin[0] > ms) {
                bin[0] = ms;
            }
            bin[stride - 1] = bin[stride - 1].max(ms);
        }
    }
    let [med, p95, p99, max] = stats(&values).unwrap_or_default();
    let ceil = [16.667, 33.333, 50., 66.667, 100., 200., 500., 1000.]
        .into_iter()
        .find(|&v| v >= p95 * 1.15)
        .unwrap_or(1000.);
    let height = |ms: f32| ((ms / ceil * 255.).round().clamp(0., 255.) as u8).max(u8::from(ms > 0.));
    let bars = points
        .into_iter()
        .map(|ms| {
            let c = if ms > med * 2.5 {
                Tone::Rgb(RUBY_SPIKE)
            } else if ms > med * 1.5 {
                Tone::Fixed
            } else if output {
                Tone::Later
            } else {
                Tone::Value
            };
            (height(ms), c)
        })
        .collect();
    let title = if output {
        "PRESENT GAPS  min/max"
    } else {
        "FRAME TIME"
    };
    let mut rows = vec![
        section(width, title, &format!("6s / {:.0}ms scale", ceil)),
        Row {
            band: Band::Graph {
                bars,
                ref_line: Some(height(16.667)),
                paired: output,
            },
            spans: vec![],
        },
    ];
    if values.is_empty() {
        rows.push(line(width, "Sample", "Waiting", Tone::Dim));
    } else {
        let label = |v: f32| {
            if v >= 99.95 {
                format!("{v:.0}")
            } else {
                format!("{v:.1}")
            }
        };
        let mut spans = Vec::new();
        for (i, (key, v)) in [("P50", med), ("P95", p95), ("P99", p99), ("MAX", max)]
            .into_iter()
            .enumerate()
        {
            let col = i as u16 * width / 4;
            spans.push(span(col, key, Tone::Dim));
            spans.push(span(
                col + 4,
                label(v),
                if i == 3 { Tone::Fixed } else { Tone::Heading },
            ));
        }
        rows.push(Row {
            band: Band::Percentiles,
            spans,
        })
    }
    rows
}

// Keep capability gaps in their own column. An absent CPU power counter
// must never make GPU power or utilization look like a CPU reading.
const ENDS: [u16; 5] = [9, 18, 24, 30, WIDTH];

fn hardware_head() -> Row {
    Row {
        band: Band::Hardware,
        spans: ENDS.into_iter()
            .zip(["Load", "Clock", "Temp", "Power", "% of limit"])
            .map(|(end, name)| span(end, name, Tone::Dim))
            .collect(),
    }
}

fn device(label: &str, load: f32, d: hardware::Device) -> Row {
    let mut spans = vec![span(0, label, Tone::Text)];
    let readings = [
        load.is_finite().then(|| format!("{load:.0}%")),
        d.mhz.map(|v| format!("{v} MHz")),
        d.temp.map(|v| format!("{v} C")),
        d.watts.map(|v| format!("{v} W")),
        d.percent.map(|v| format!("{v}%")),
    ];
    for (end, reading) in ENDS.into_iter().zip(readings) {
        spans.push(match reading {
            Some(value) => span(end, value, if end == WIDTH { Tone::Rgb(ROSE) } else { Tone::Heading }),
            None => span(end, "-", Tone::Dim),
        });
    }
    Row { band: Band::Hardware, spans }
}

fn busy_times(ms: f32, gpu: f32) -> [Option<f32>; 4] {
    let [game, render, submit] = samples::busy();
    [
        game,
        render,
        submit,
        gpu.is_finite().then_some(gpu * ms / 100.),
    ]
}

fn fraction(ms: f32, total: f32) -> u8 {
    if total > 0. {
        (ms / total * 255.).clamp(0., 255.) as u8
    } else {
        0
    }
}

fn threads(ms: f32, gpu: f32, lanes: &VecDeque<(Instant, [u8; 4])>, history: bool) -> Vec<Row> {
    let mut rows = vec![section(
        WIDTH,
        "THREAD BUSY",
        if history {
            "6s / ms per frame"
        } else {
            "ms / frame"
        },
    )];
    let colors = [Tone::Value, Tone::Later, Tone::Later, Tone::Value];
    let now = Instant::now();
    for (i, (name, time)) in ["Game", "Render", "Submit", "GPU ~"]
        .into_iter()
        .zip(busy_times(ms, gpu))
        .enumerate()
    {
        let mut row = line(
            WIDTH,
            name,
            time.map_or_else(|| "-".into(), |v| format!("{v:.1} ms")),
            Tone::Heading,
        );
        if let Some(time) = time.filter(|_| ms > 0.) {
            let fraction = fraction(time, ms);
            let mut plot = Vec::new();
            if history {
                plot.resize(24, 0);
                for &(at, sample) in lanes {
                    let age = now.duration_since(at).as_millis() / 250;
                    if age < 24 {
                        plot[23 - age as usize] = sample[i];
                    }
                }
            }
            row.band = Band::Load {
                fraction,
                tone: if fraction >= 230 {
                    Tone::Fixed
                } else {
                    colors[i]
                },
                history: plot,
            };
        }
        rows.push(row);
    }
    rows
}

fn cores(data: hardware::Reading) -> Vec<Row> {
    let peak = data
        .cores
        .iter()
        .flatten()
        .max()
        .map_or_else(String::new, |v| format!("peak {v}%"));
    let mut rows = vec![section(WIDTH, "LOGICAL CPU LOAD", &peak)];
    for (i, chunk) in data.cores.chunks(16).enumerate() {
        if chunk.iter().all(Option::is_none) {
            continue;
        }
        let bars = chunk
            .iter()
            .enumerate()
            .map(|(j, p)| {
                let v = p.unwrap_or(0);
                let tone = if v >= 90 {
                    Tone::Fixed
                } else if j % 2 == 0 {
                    Tone::Value
                } else {
                    Tone::Later
                };
                ((u16::from(v) * 255 / 100) as u8, tone)
            })
            .collect();
        let mut spans = Vec::new();
        for (j, value) in chunk.iter().enumerate() {
            if let Some(v) = value {
                spans.push(span(
                    j as u16,
                    format!("{:02}", i * 16 + j),
                    if *v >= 90 { Tone::Fixed } else { Tone::Dim },
                ));
            }
        }
        rows.push(Row {
            band: Band::Cores(bars),
            spans,
        });
    }
    if rows.len() == 1 {
        rows.push(line(WIDTH, "Per-CPU samples", "Unavailable", Tone::Dim))
    }
    rows
}

fn p95(samples: &[f32]) -> String {
    stats(samples).map_or_else(|| "-".to_string(), |v| format!("{:.1} ms", v[1]))
}

fn pacing(d: &samples::Delivery) -> Vec<Row> {
    if d.gaps.is_empty() {
        return vec![section(WIDTH, "PACING", "No local Present data")];
    }
    let mut rows = vec![
        section(WIDTH, "PACING", "6s"),
        line(WIDTH, "Present wait P95", p95(&d.waits), Tone::Fixed),
        line(WIDTH, "Wake delay P95", p95(&d.wakes), Tone::Rgb(ROSE)),
    ];
    let short = d.gaps.iter().filter(|v| **v < 8.).count();
    let long = d.gaps.iter().filter(|v| **v > 25.).count();
    rows.push(line(
        WIDTH,
        "Gaps <8 / >25 ms",
        format!("{short} / {long}"),
        Tone::Heading,
    ));
    rows.push(line(
        WIDTH,
        "Late / dropped",
        if crate::dlssfg::running().is_none() {
            "-".into()
        } else {
            format!("{} / {}", d.late, d.dropped)
        },
        Tone::Heading,
    ));
    rows
}

impl Sampler {
    pub(super) fn sample_lanes(&mut self) {
        let now = Instant::now();
        if self
            .lanes
            .back()
            .is_some_and(|(at, _)| now.duration_since(*at) < REFRESH)
        {
            return;
        }
        let ms = self.current_pacing().1.unwrap_or(0.);
        let gpu = f32::from_bits(GPU_BUSY.load(Ordering::Relaxed));
        let sample = busy_times(ms, gpu).map(|time| fraction(time.unwrap_or(0.), ms));
        if self.lanes.len() == 24 {
            self.lanes.pop_front();
        }
        self.lanes.push_back((now, sample));
    }

    pub(super) fn telemetry_card(&self, full: bool) -> Panel {
        let layout = if full {
            LAYOUT.load(Ordering::Acquire)
        } else {
            u8::MAX
        };
        let combined = layout == 5;
        let with_threads = layout == 3 || combined;
        let with_pacing = layout == 2 || combined;
        let slim = layout == 1;
        let ribbon = layout == 4;
        let single = slim || !full;
        let width = if single || ribbon {
            WIDTH
        } else {
            WIDTH * 2 + 2
        };
        let (fps, ms, out) = self.current_pacing();
        let data = hardware::read();
        let cpu = f32::from_bits(CPU_BUSY.load(Ordering::Relaxed));
        let gpu = f32::from_bits(GPU_BUSY.load(Ordering::Relaxed));
        let draws = f32::from_bits(DRAW_CALLS.load(Ordering::Relaxed));
        let mut rows = Vec::new();
        let mut head = vec![];
        let rate = fps.map_or_else(|| "-".into(), |v| format!("{v:.0}"));
        let after = rate.len() as u16 * 2 + 1;
        head.push(span(0, rate, Tone::Heading));
        head.push(span(after, "fps", Tone::Dim));
        if let Some(shown) = out {
            let estimate =
                crate::fsrfg::proxy() && crate::dlssfg::running() == Some(Generator::Fsr);
            head.push(span(
                after + 5,
                format!("{}{shown:.0} out", if estimate { "~" } else { "" }),
                Tone::Now,
            ));
        }
        if let Some(v) = ms {
            head.push(right(width, format!("{v:.1} ms"), Tone::Value))
        }
        rows.push(Row {
            band: Band::Head,
            spans: head,
        });
        rows.extend(chart(self.times.iter().copied(), width, false));
        let delivery = if with_pacing {
            samples::delivery()
        } else {
            Default::default()
        };
        if !delivery.gaps.is_empty() {
            rows.extend(chart(delivery.gaps.iter().copied(), width, true))
        }
        rows.push(rule());
        let mut left = threads(ms.unwrap_or(0.), gpu, &self.lanes, with_threads);
        if with_threads {
            left.push(rule());
            left.extend(cores(data));
        }
        if layout == 2 {
            left.push(rule());
            left.extend(pacing(&delivery));
        }
        if !slim {
            left.push(rule());
            let specs = specs::get();
            left.push(section(
                WIDTH,
                "HARDWARE",
                &format!("{} / {}", specs.cpu_short, specs.gpu_tiny),
            ));
            left.push(hardware_head());
            left.push(device("CPU", cpu, data.cpu));
            left.push(device("GPU", gpu, data.gpu));
            if let Some(v) = specs::live_mclk_mhz() {
                left.push(line(
                    WIDTH,
                    "VRAM clock",
                    format!("{v} MHz"),
                    Tone::Rgb(ROSE),
                ))
            }
        } else {
            let pct = |v: f32| {
                if v.is_finite() {
                    format!("{v:.0}%")
                } else {
                    "-".into()
                }
            };
            left.push(line(
                WIDTH,
                "CPU / GPU load",
                format!("{} / {}", pct(cpu), pct(gpu)),
                Tone::Text,
            ));
        }
        let mut right = Vec::new();
        if combined {
            right.extend(pacing(&delivery));
            right.push(rule());
        }
        right.push(section(WIDTH, "RENDERER", "per frame"));
        if draws.is_finite() {
            right.push(line(
                WIDTH,
                "Draw calls",
                format!("{draws:.0}"),
                Tone::Value,
            ))
        }
        right.extend(self.memory(WIDTH, full && !slim && !ribbon));
        let mut lows = self.lows(WIDTH);
        if !lows.is_empty() {
            lows.insert(0, section(WIDTH, "LOWS", "60s"));
            lows.insert(0, rule());
        }
        if ribbon {
            rows.extend(lows);
            Panel {
                columns: WIDTH * 3 + 4,
                rows: vec![columns(vec![rows, left, right])],
            }
        } else if single {
            rows.extend(left);
            rows.push(rule());
            rows.extend(right);
            rows.extend(lows);
            Panel {
                columns: width,
                rows,
            }
        } else {
            if with_pacing || with_threads {
                right.extend(lows)
            } else {
                left.extend(lows)
            }
            rows.push(columns(vec![left, right]));
            Panel {
                columns: width,
                rows,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires D3D12 adapter and memory counters"]
    fn all_hud_layouts_rasterize() {
        use crate::overlay::perf;
        use crate::overlay::{Look, raster};
        let now = Instant::now();
        let times: VecDeque<_> = (0..256)
            .map(|n| {
                if n % 47 == 0 {
                    53.0
                } else {
                    23.0 + ((n * 7) % 11) as f32 * 0.4
                }
            })
            .collect();
        let sampler = Sampler {
            generation: 0,
            last: now,
            minute: times.clone(),
            lanes: VecDeque::new(),
            minute_ms: times.iter().sum(),
            times,
            refreshed: Some(now),
            presents: Default::default(),
            last_static_bar: None,
        };
        perf::second(94., Some(46.), 40., 38., 1., 0.2, 0.1, 8580.);
        for layout in 0..8 {
            perf::layout(layout);
            let panel = if layout == 7 {
                sampler.stage1_bar()
            } else {
                sampler.telemetry_card(layout != 6)
            };
            if layout == 5 {
                let Band::Columns(columns) = &panel.rows.last().unwrap().band else { panic!("combined") };
                let labels: Vec<_> = columns.iter().flat_map(|c| &c.rows)
                    .flat_map(|r| r.spans.iter().map(|s| s.text.as_str())).collect();
                for label in ["THREAD BUSY", "LOGICAL CPU LOAD", "PACING", "HARDWARE", "RENDERER"] {
                    assert!(labels.contains(&label), "missing {label}");
                }
            }
            for scale in [0.625, 1.0, 1.5, 2.0] {
                let look = if layout == 7 {
                    Look::bar(scale, true)
                } else {
                    Look::corner(scale)
                };
                let pic = raster(&panel, look);
                assert_eq!(pic.pixels.len(), (pic.width * pic.height) as usize);
                assert!(pic.pixels.iter().any(|&p| p != crate::overlay::BACKGROUND));
                if layout != 7 {
                    assert_eq!(pic.pixels[0], crate::overlay::BACKGROUND);
                }
            }
        }
        perf::layout(0);
    }

    #[test]
    fn load_and_power_limit_have_separate_stable_columns() {
        let head = hardware_head();
        let cpu = device("CPU", 61., hardware::Device::default());
        let gpu = device("GPU", 95., hardware::Device {
            mhz: Some(3210), temp: Some(55), watts: Some(264), percent: Some(91),
        });
        for (i, title) in head.spans.iter().enumerate() {
            assert_eq!(title.column, cpu.spans[i + 1].column);
            assert_eq!(title.column, gpu.spans[i + 1].column);
        }
        assert_eq!(head.spans[0].text, "Load");
        assert_eq!(head.spans[4].text, "% of limit");
        assert_eq!(cpu.spans[1].text, "61%");
        assert_eq!(cpu.spans[5].text, "-");
        assert_eq!(gpu.spans[1].text, "95%");
        assert_eq!(gpu.spans[4].text, "264 W");
        assert_eq!(gpu.spans[5].text, "91%");
    }

    #[test]
    fn stall_has_duration_but_only_one_percentile_vote() {
        let mut history = vec![10.; 590];
        history.push(100.);
        assert_eq!(stats(&history), Some([10., 10., 10., 100.]));
        let r = chart(history.into_iter(), WIDTH, false);
        let Band::Graph { bars, .. } = &r[1].band else {
            panic!()
        };
        assert_eq!(
            bars.iter().filter(|b| b.1 == Tone::Rgb(RUBY_SPIKE)).count(),
            3
        );
    }
    #[test]
    fn very_old_stalls_drop_out_and_uneven_presents_remain_visible() {
        let rows = chart(
            std::iter::once(500.)
                .chain(std::iter::repeat_n(10., 600))
                .collect::<Vec<_>>()
                .into_iter(),
            WIDTH,
            false,
        );
        assert_eq!(rows.last().unwrap().spans.last().unwrap().text, "10.0");
        let gaps = [5., 22.].repeat(222);
        assert_eq!(stats(&gaps), Some([13.5, 22., 22., 22.]));
        let r = chart(gaps.into_iter(), 2 * WIDTH + 2, true);
        let Band::Graph { bars, .. } = &r[1].band else {
            panic!()
        };
        assert_eq!(bars.len(), 312);
        assert!(bars.chunks_exact(2).all(|pair| pair[0].0 < pair[1].0));
        assert_eq!(p95(&[]), "-");
    }
}
