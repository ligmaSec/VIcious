//! Slow Linux counters sampled by the existing Wine worker, never by Present.
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Device {
    pub mhz: Option<u32>,
    pub temp: Option<i32>,
    pub watts: Option<u32>,
    pub percent: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Reading {
    pub cpu: Device,
    pub gpu: Device,
    pub cores: [Option<u8>; 32],
}

static LIVE: Mutex<Option<(Instant, Reading)>> = Mutex::new(None);

pub(super) fn read() -> Reading {
    LIVE.lock()
        .unwrap_or_else(|e| e.into_inner())
        .filter(|(at, _)| at.elapsed().as_secs() < 3)
        .map_or_else(Reading::default, |(_, r)| r)
}

fn number(path: impl AsRef<Path>) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn find(base: impl AsRef<Path>, names: &[&str]) -> Option<PathBuf> {
    std::fs::read_dir(base)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|d| std::fs::read_to_string(d.join("name")).is_ok_and(|s| names.contains(&s.trim())))
}

fn power(uw: Option<u64>, cap: Option<u64>) -> (Option<u32>, Option<u32>) {
    let Some(uw) = uw else { return (None, None) };
    let percent = cap
        .filter(|&c| c != 0)
        .map(|c| (100. * uw as f64 / c as f64).round() as u32);
    (Some((uw as f64 / 1e6).round() as u32), percent)
}

fn device(path: Option<&Path>) -> Device {
    let Some(d) = path else {
        return Device::default();
    };
    let (watts, percent) = power(
        number(d.join("power1_average")).or_else(|| number(d.join("power1_input"))),
        number(d.join("power1_cap")),
    );
    Device {
        mhz: number(d.join("freq1_input"))
            .filter(|v| *v > 0)
            .map(|v| (v / 1_000_000) as u32),
        temp: number(d.join("temp1_input")).map(|v| (v / 1000) as i32),
        watts,
        percent,
    }
}

#[derive(Default)]
pub(super) struct Poll {
    last: [Option<(u64, u64)>; 32],
    energy: Option<(Instant, u64)>,
}

impl Poll {
    pub(super) fn update(&mut self, drm: &str) {
        let sensors = Path::new(r"Z:\sys\class\hwmon");
        let mut r = Reading {
            cpu: device(find(sensors, &["k10temp", "zenpower", "coretemp"]).as_deref()),
            gpu: device(find(Path::new(drm).join("hwmon"), &["amdgpu", "xe", "i915"]).as_deref()),
            ..Default::default()
        };
        // Package energy may be restricted. Never use TDP or iGPU PPT as a CPU cap.
        let pkg = Path::new(r"Z:\sys\class\powercap\intel-rapl:0");
        let now = Instant::now();
        if r.cpu.watts.is_none()
            && std::fs::read_to_string(pkg.join("name")).is_ok_and(|n| n.trim() == "package-0")
            && let Some(uj) = number(pkg.join("energy_uj"))
        {
            if let Some((at, prev)) = self.energy.replace((now, uj)) {
                let elapsed = now.duration_since(at).as_secs_f64();
                if (0.25..3.0).contains(&elapsed) && uj >= prev {
                    let cap = std::fs::read_to_string(pkg.join("constraint_0_name"))
                        .ok()
                        .filter(|s| s.trim() == "long_term")
                        .and_then(|_| number(pkg.join("constraint_0_power_limit_uw")));
                    (r.cpu.watts, r.cpu.percent) =
                        power(Some(((uj - prev) as f64 / elapsed) as u64), cap);
                }
            }
        } else {
            self.energy = None;
        }
        let mut clocks = (0u64, 0u64);
        let mut seen = [false; 32];
        if let Ok(stat) = std::fs::read_to_string(r"Z:\proc\stat") {
            for line in stat.lines() {
                let mut fields = line.split_whitespace();
                let Some(i) = fields
                    .next()
                    .and_then(|s| s.strip_prefix("cpu"))
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|&i| i < seen.len())
                else {
                    continue;
                };
                seen[i] = true;
                let values: Vec<u64> = fields.take(8).filter_map(|s| s.parse().ok()).collect();
                if values.len() < 5 {
                    continue;
                }
                let total = values.iter().sum::<u64>();
                let idle = values[3] + values[4];
                if let Some((prev, was_idle)) = self.last[i].replace((total, idle))
                    && total > prev
                    && idle >= was_idle
                {
                    let busy = (total - prev).saturating_sub(idle - was_idle);
                    r.cores[i] = Some((100 * busy / (total - prev)) as u8);
                }
            }
        }
        for (i, active) in seen.into_iter().enumerate() {
            if !active && i != 0 {
                self.last[i] = None;
                continue;
            }
            let d = PathBuf::from(format!(r"Z:\sys\devices\system\cpu\cpu{i}\cpufreq"));
            if let Some(khz) = number(d.join("cpuinfo_avg_freq"))
                .filter(|v| *v > 0)
                .or_else(|| number(d.join("scaling_cur_freq")))
                .filter(|v| *v > 0)
            {
                clocks.0 += khz;
                clocks.1 += 1;
            }
        }
        r.cpu.mhz = clocks
            .0
            .checked_div(clocks.1)
            .map(|khz| (khz / 1000) as u32);
        *LIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some((now, r));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires Wine and a Linux host with CPU and DRM hardware counters"]
    fn wine_host_counters() {
        let card = std::env::var("LARP_HOST_DRM_CARD").unwrap();
        let mut poll = Poll::default();
        let path = format!(r"Z:\sys\class\drm\{card}\device");
        poll.update(&path);
        std::thread::sleep(std::time::Duration::from_millis(350));
        poll.update(&path);
        let sample = read();
        println!("{sample:?}");
        assert!(sample.cpu.mhz.is_some());
        assert!(sample.cores.iter().any(Option::is_some));
        assert!(sample.gpu.mhz.is_some());
        assert!(sample.gpu.watts.is_some());
    }

    #[test]
    fn percentages_require_a_measured_limit() {
        assert_eq!(power(None, Some(330_000_000)), (None, None));
        assert_eq!(power(Some(271_000_000), None), (Some(271), None));
        assert_eq!(
            power(Some(272_000_000), Some(330_000_000)),
            (Some(272), Some(82))
        );
        assert_eq!(power(Some(300_000_000), Some(0)), (Some(300), None));
    }
}
