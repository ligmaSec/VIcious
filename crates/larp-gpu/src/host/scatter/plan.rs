//! Fed-heap uploads have one destination. Only reorder within the disjoint
//! runs proven by the same planner as the copy queue.

use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScatterMode {
    Off,
    Copy,
    Hybrid,
    All,
    Async,
    AsyncAll,
    AsyncSync,
}

impl ScatterMode {
    pub(super) fn parse(value: Option<&str>) -> Self {
        match value
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "copy" => Self::Copy,
            "1" | "hybrid" => Self::Hybrid,
            "all" => Self::All,
            "async" => Self::Async,
            "async-all" => Self::AsyncAll,
            "async-sync" => Self::AsyncSync,
            _ => Self::Off,
        }
    }

    pub(super) fn active(self, pipeline_ready: bool) -> Self {
        match self {
            Self::Hybrid | Self::All if !pipeline_ready => Self::Copy,
            mode if mode.on_compute() && !pipeline_ready => Self::Off,
            _ => self,
        }
    }

    pub(super) fn on_graphics(self) -> bool {
        matches!(self, Self::Copy | Self::Hybrid | Self::All)
    }

    pub(super) fn on_compute(self) -> bool {
        matches!(self, Self::Async | Self::AsyncAll | Self::AsyncSync)
    }

    fn scatters(self, src: u64, dst: u64, len: u64) -> bool {
        (matches!(self, Self::All | Self::AsyncAll)
            || (matches!(self, Self::Hybrid | Self::Async | Self::AsyncSync) && len < 64 * 1024))
            && len != 0
            && (src | dst | len) & 3 == 0
            // Keep the shader's byte address arithmetic within 32 bits.
            && src.max(dst).checked_add(len).is_some_and(|end| end <= 1 << 32)
    }
}

/// One uint4 per group: source, destination and count in dwords, then padding.
pub(super) type Tile = [u32; 4];

pub(super) struct Group {
    pub first: usize,
    pub tiles: Range<usize>,
}

impl Group {
    pub fn dispatches(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        const MAX: usize = 65535;
        self.tiles
            .clone()
            .step_by(MAX)
            .map(|base| (base as u32, (self.tiles.end - base).min(MAX) as u32))
    }
}

#[derive(Default)]
pub(super) struct Run {
    pub groups: Vec<Group>,
    pub copies: Vec<(usize, u64)>, // first record, bytes
}

/// `get` returns the source resource identity and three byte counts
/// (source offset, destination offset, length). A conflicting destination
/// starts a new run before sorting. Tile tails never round up into gaps.
pub(super) fn plan(
    mode: ScatterMode,
    count: usize,
    get: impl Fn(usize) -> (usize, u64, u64, u64),
) -> (Vec<Run>, Vec<Tile>) {
    let ordered = super::super::copy_runs_core(count, |i| {
        let (_, _, dst, len) = get(i);
        (0, dst, len)
    });
    let mut runs = Vec::with_capacity(ordered.len());
    let mut tiles = Vec::new();
    for mut indices in ordered {
        indices.sort_unstable_by_key(|&i| {
            let (source, _, dst, _) = get(i);
            (source, dst)
        });
        let mut run = Run::default();
        for i in indices {
            let (source, src, dst, len) = get(i);
            if len == 0 {
                continue;
            }
            if !mode.scatters(src, dst, len) {
                // Preserve copy-queue coalescing for the control. Only
                // exact adjacency at BOTH ends permits a single copy.
                if let Some((first, bytes)) = run.copies.last_mut()
                    && let (id, from, at, _) = get(*first)
                    && id == source
                    && from + *bytes == src
                    && at + *bytes == dst
                {
                    *bytes += len;
                } else {
                    run.copies.push((i, len));
                }
                continue;
            }
            let start = tiles.len();
            for offset in (0..len).step_by(1024) {
                tiles.push([
                    ((src + offset) / 4) as u32,
                    ((dst + offset) / 4) as u32,
                    ((len - offset).min(1024) / 4) as u32,
                    0,
                ]);
            }
            if let Some(group) = run.groups.last_mut()
                && get(group.first).0 == source
            {
                group.tiles.end = tiles.len();
            } else {
                run.groups.push(Group {
                    first: i,
                    tiles: start..tiles.len(),
                });
            }
        }
        runs.push(run);
    }
    (runs, tiles)
}

#[cfg(test)]
mod tests {
    use super::{ScatterMode::*, *};

    #[test]
    fn modes() {
        for (value, expected) in [
            (None, Off),
            (Some("0"), Off),
            (Some("off"), Off),
            (Some(""), Off),
            (Some("on"), Off),
            (Some("copy"), Copy),
            (Some("1"), Hybrid),
            (Some("hybrid"), Hybrid),
            (Some("all"), All),
            (Some(" ALL "), All),
            (Some("async"), Async),
            (Some(" Async-All "), AsyncAll),
            (Some("async-sync"), AsyncSync),
            (Some(" ASYNC-Sync "), AsyncSync),
            (Some("async_sync"), Off),
            (Some("async_all"), Off),
        ] {
            assert_eq!(ScatterMode::parse(value), expected);
        }
    }

    #[test]
    fn queue_selection_and_setup_fallback() {
        for mode in [Copy, Hybrid, All] {
            assert_eq!(mode.active(true), mode);
            assert_eq!(mode.active(false), Copy);
            assert!(mode.on_graphics() && !mode.on_compute());
        }
        for mode in [Async, AsyncAll, AsyncSync] {
            assert_eq!(mode.active(true), mode);
            assert_eq!(mode.active(false), Off);
            assert!(mode.on_compute() && !mode.on_graphics());
        }
        assert_eq!(Off.active(false), Off);
    }

    #[test]
    fn exact_tiles_grouped_by_source_then_destination() {
        let input = [(9, 8, 4096, 92), (7, 16, 0, 4), (9, 0, 16, 1028)];
        let (runs, tiles) = plan(Hybrid, input.len(), |i| input[i]);
        assert_eq!(runs.len(), 1);
        assert!(runs[0].copies.is_empty());
        let groups = &runs[0].groups;
        assert_eq!(groups.len(), 2);
        assert_eq!((groups[0].first, groups[0].tiles.clone()), (1, 0..1));
        assert_eq!((groups[1].first, groups[1].tiles.clone()), (2, 1..4));
        assert_eq!(
            tiles,
            [
                [4, 0, 1, 0],
                [0, 4, 256, 0],
                [256, 260, 1, 0],
                [2, 1024, 23, 0]
            ]
        );
    }

    #[test]
    fn alignment_and_hybrid_cutoff() {
        for mode in [Hybrid, All, Async, AsyncAll, AsyncSync] {
            for (src, dst, len) in [
                (1, 0, 4),
                (0, 2, 4),
                (0, 0, 7),
                (0, 0, 65536),
                (0, 0, 65540),
            ] {
                let (runs, tiles) = plan(mode, 1, |_| (1, src, dst, len));
                if matches!(mode, All | AsyncAll) && len >= 65536 {
                    assert!(runs[0].copies.is_empty());
                    assert_eq!(tiles.len() as u64, len.div_ceil(1024));
                } else {
                    assert!(tiles.is_empty());
                    assert_eq!(runs[0].copies, [(0, len)]);
                }
            }
        }
        assert!(Hybrid.scatters(0, 0, 65532));
        assert!(Async.scatters(0, 0, 65532));
        assert!(AsyncSync.scatters(0, 0, 65532));
        assert!(!All.scatters(0, 0, 0));
        assert!(!Copy.scatters(0, 0, 4));
    }

    #[test]
    fn address_limit_and_mixed_batches() {
        let end = 1u64 << 32;
        let input = [
            (1, end - 4, 0, 4),
            (1, end - 4, 4, 8),
            (1, 0, 12, 65536),
            (1, 0, end - 4, 4),
            (1, 0, end, 4),
        ];
        for mode in [Hybrid, All, Async, AsyncAll, AsyncSync] {
            let (runs, tiles) = plan(mode, input.len(), |i| input[i]);
            assert_eq!(runs.len(), 1);
            let all = matches!(mode, All | AsyncAll);
            assert_eq!(tiles.len(), if all { 66 } else { 2 });
            assert_eq!(runs[0].copies.len(), if all { 2 } else { 3 });
            assert!(runs[0].copies.contains(&(1, 8)));
            assert!(runs[0].copies.contains(&(4, 4)));
            assert!(!mode.scatters(u64::MAX - 3, 0, 4));
        }
    }

    #[test]
    fn dispatch_limit_and_nonzero_base() {
        let input = [(1, 0, 0, 4), (2, 0, 4, 2 * 65535 * 1024 + 4)];
        let (runs, tiles) = plan(All, input.len(), |i| input[i]);
        let chunks: Vec<_> = runs[0].groups[1].dispatches().collect();
        assert_eq!(chunks, [(1, 65535), (65536, 65535), (131071, 1)]);
        assert_eq!(tiles.len(), 131072);
        assert_eq!(tiles.last().unwrap()[2], 1);
    }

    #[test]
    fn control_only_joins_touching_sources_and_destinations() {
        let input = [
            (1, 4, 4, 4),
            (1, 0, 0, 4),
            (1, 8, 10, 4),
            (1, 16, 14, 4),
            (2, 20, 18, 4),
        ];
        let (runs, tiles) = plan(Copy, input.len(), |i| input[i]);
        assert!(tiles.is_empty());
        assert_eq!(runs[0].copies, [(1, 8), (2, 4), (3, 4), (4, 4)]);
    }

    #[test]
    fn disjoint_runs_match_sequential_snapshots_including_gaps() {
        let mut seed = 0x9307_abcd_42ef_u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let sources: [Vec<u8>; 4] =
            std::array::from_fn(|_| (0..8192).map(|_| next() as u8).collect());
        let gpu: Vec<u8> = (0..8192).map(|_| next() as u8).collect();
        for case in 0..1000 {
            let mut input = Vec::new();
            let mut expected = gpu.clone();
            for _ in 0..next() % 80 {
                let id = (next() % 4) as usize;
                let align = if next() % 3 == 0 { 1 } else { 4 };
                let src = next() % 1536 * align;
                let dst = next() % 1536 * align;
                let len = (1 + next() % 512) * align;
                input.push((id, src, dst, len));
                expected[dst as usize..(dst + len) as usize]
                    .copy_from_slice(&sources[id][src as usize..(src + len) as usize]);
            }
            for mode in [Copy, Hybrid, All, Async, AsyncAll, AsyncSync] {
                let (runs, tiles) = plan(mode, input.len(), |i| input[i]);
                let mut actual = gpu.clone();
                for run in runs {
                    let mut written = [false; 8192];
                    let mut write = |id: usize, src: usize, dst: usize, len: usize| {
                        assert!(
                            !written[dst..dst + len].contains(&true),
                            "overlap in case {case}"
                        );
                        written[dst..dst + len].fill(true);
                        actual[dst..dst + len].copy_from_slice(&sources[id][src..src + len]);
                    };
                    for group in run.groups {
                        let id = input[group.first].0;
                        for (base, count) in group.dispatches() {
                            for index in base..base + count {
                                let [src, dst, n, _] = tiles[index as usize];
                                assert!((1..=256).contains(&n));
                                write(id, src as usize * 4, dst as usize * 4, n as usize * 4);
                            }
                        }
                    }
                    for (i, len) in run.copies {
                        let (id, src, dst, _) = input[i];
                        write(id, src as usize, dst as usize, len as usize);
                    }
                }
                assert_eq!(actual, expected, "case {case}, {mode:?}");
            }
        }
    }
}
