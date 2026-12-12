//! Refreshes of host copies that pass over title memory nothing was written in
//! (`LARP_COLD_SKIP=0` disables, `LARP_COLD_SKIP=alt` alternates; on by default).
//!
//! A refresh walks every 64 KiB page of its range and compares the asking the
//! copy last took the page at with the asking that last found it written
//! (`crate::shadow::Shadow::copy_stale`). A large copy that many submissions
//! refresh is walked whole each time, mostly to find nothing.
//!
//! The write-watch journal keeps, per 2 MiB chunk (`CHUNK_PAGES` 64 KiB pages),
//! a monotonic mark of its last write note. A copy keeps per chunk the mark
//! seen when a walk of the whole chunk left every page [`fresh`]. While that
//! mark has not moved, no page of the chunk can be stale, so the chunk is
//! skipped in O(1).
//!
//! Ported from upstream `skuza-oss/vodka` (`8c65543`, GPL-3.0-or-later).

use std::collections::BTreeMap;
use std::ops::Range;

/// Pages of a chunk: 2 MiB of 64 KiB pages.
pub(crate) const CHUNK_PAGES: usize = 32;

/// Parses `LARP_COLD_SKIP`: 0 off, 1 on (default), 2 alternating (`alt`).
fn parse_mode(val: Option<&str>) -> u8 {
    match val
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("0" | "false" | "off" | "no") => 0,
        Some("alt") => 2,
        _ => 1,
    }
}

/// `LARP_COLD_SKIP`: 0 off, 1 on (default), 2 alternating (`alt`).
pub(crate) fn mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let val = std::env::var("LARP_COLD_SKIP").ok();
        parse_mode(val.as_deref())
    })
}

/// Whether a page taken at asking `taken` (0: never) holds its last write,
/// found at asking `write` (0: none).
pub(crate) fn fresh(taken: u64, write: u64) -> bool {
    taken != 0 && write <= taken
}

/// The journal's written pages (`page -> asking`) together with per-2 MiB
/// chunk write marks when `LARP_COLD_SKIP` is active.
pub(crate) struct Written {
    pages: BTreeMap<usize, u64>,
    marks: BTreeMap<usize, u64>,
    notes: u64,
}

impl Written {
    /// Creates an empty written-page journal.
    pub(crate) const fn new() -> Self {
        Written {
            pages: BTreeMap::new(),
            marks: BTreeMap::new(),
            notes: 0,
        }
    }

    /// Notes `page` found written at `asking`, returning any prior asking.
    pub(crate) fn insert(&mut self, page: usize, asking: u64) -> Option<u64> {
        self.note(page, asking, mode() != 0)
    }

    fn note(&mut self, page: usize, asking: u64, mark: bool) -> Option<u64> {
        if mark {
            self.notes = self.notes.saturating_add(1);
            self.marks.insert(page / CHUNK_PAGES, self.notes);
        }
        self.pages.insert(page, asking)
    }

    /// Appends `[first, last)` written `(page, asking)` entries into `out` and,
    /// when `marks` is `Some`, appends the covering `(chunk, mark)` pairs.
    pub(crate) fn extend_noted(
        &self,
        first: usize,
        last: usize,
        marks: Option<&mut Vec<(usize, u64)>>,
        out: &mut Vec<(usize, u64)>,
    ) {
        if let Some(marks) = marks {
            let chunks = first / CHUNK_PAGES..last.div_ceil(CHUNK_PAGES);
            marks.extend(self.marks.range(chunks).map(|(&c, &m)| (c, m)));
        }
        out.extend(self.pages.range(first..last).map(|(&p, &w)| (p, w)));
    }
}

impl std::ops::Deref for Written {
    type Target = BTreeMap<usize, u64>;

    fn deref(&self) -> &Self::Target {
        &self.pages
    }
}

/// Pages `[first, last]` split at 2 MiB chunk boundaries.
pub(crate) fn spans(first: usize, last: usize) -> impl Iterator<Item = Range<usize>> {
    (first / CHUNK_PAGES..=last / CHUNK_PAGES).map(move |chunk| {
        (chunk * CHUNK_PAGES).max(first)..((chunk + 1) * CHUNK_PAGES).min(last + 1)
    })
}

/// Per-chunk verification cursor for a single `copy_stale` pass.
pub(crate) struct Chunks<'a> {
    pages: Range<usize>,
    verified: &'a mut Vec<u64>,
    marks: &'a [(usize, u64)],
}

impl<'a> Chunks<'a> {
    /// Initializes a chunk cursor over `pages` using `verified` and journal `marks`.
    pub(crate) fn new(
        verified: &'a mut Vec<u64>,
        pages: Range<usize>,
        marks: &'a [(usize, u64)],
    ) -> Self {
        let count = pages
            .end
            .div_ceil(CHUNK_PAGES)
            .saturating_sub(pages.start / CHUNK_PAGES);
        verified.resize(count, 0);
        Chunks {
            pages,
            verified,
            marks,
        }
    }

    fn of(&self, page: usize) -> (usize, u64) {
        let chunk = page / CHUNK_PAGES;
        let mark = self
            .marks
            .binary_search_by_key(&chunk, |m| m.0)
            .map_or(0, |i| self.marks[i].1);
        (chunk.saturating_sub(self.pages.start / CHUNK_PAGES), mark)
    }

    /// True if every page of `span` was verified fresh and its chunk mark has
    /// not advanced since.
    pub(crate) fn unchanged(&self, span: &Range<usize>) -> bool {
        let (at, mark) = self.of(span.start);
        self.verified.get(at).is_some_and(|&v| v != 0 && mark < v)
    }

    /// Records completion of `span`: stores `mark + 1` monotonically if all
    /// pages in the copy's slice of this chunk were walked and left fresh.
    pub(crate) fn walked(&mut self, span: &Range<usize>, all_fresh: bool) {
        let chunk = span.start / CHUNK_PAGES;
        let whole = span.start <= (chunk * CHUNK_PAGES).max(self.pages.start)
            && span.end >= ((chunk + 1) * CHUNK_PAGES).min(self.pages.end);
        if all_fresh && whole {
            let (at, mark) = self.of(span.start);
            if let (Some(slot), Some(next)) = (self.verified.get_mut(at), mark.checked_add(1)) {
                *slot = (*slot).max(next);
            }
        }
    }
}

/// Plans contiguous stale page runs in `[from, to)` for a copy spanning
/// `[start, start + len)` (with page size `page_size`), updating `copied` and
/// optionally skipping unchanged 2 MiB chunks via `verified` + `marks`.
/// Returns `(runs, walked_pages, passed_pages)` where each run is a byte range
/// `[a, b)` inside `[from, to)` to copy.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_stale_runs(
    start: usize,
    len: usize,
    page_size: usize,
    copied: &mut [u64],
    verified: Option<(&mut Vec<u64>, &[(usize, u64)])>,
    from: usize,
    to: usize,
    now: u64,
    written: &[(usize, u64)],
    mut on_stale_page: impl FnMut(usize, bool),
) -> (Vec<(usize, usize)>, usize, usize) {
    let base = start / page_size;
    let end = start + len;
    let pages = base..base + copied.len();
    let mut chunks = verified.map(|(v, marks)| Chunks::new(v, pages, marks));
    let mut writes = written.iter().peekable();
    let (mut runs, mut run): (Vec<(usize, usize)>, Option<usize>) = (Vec::new(), None);
    let (mut walked, mut passed) = (0usize, 0usize);
    let last = (to - 1) / page_size;
    for span in spans(from / page_size, last) {
        if chunks.as_ref().is_some_and(|c| c.unchanged(&span)) {
            if let Some(first) = run.take() {
                runs.push(((first * page_size).max(from), (span.start * page_size).min(to)));
            }
            passed += span.len();
            continue;
        }
        // Advance past historical writes inside any skipped chunks so `writes.peek()`
        // stays aligned with `span.start`.
        while writes.peek().is_some_and(|&&(p, _)| p < span.start) {
            writes.next();
        }
        let mut all_fresh = true;
        for page in span.clone() {
            walked += 1;
            let write = match writes.peek() {
                Some(&&(p, w)) if p == page => {
                    writes.next();
                    w
                }
                _ => 0,
            };
            let at = &mut copied[page - base];
            if *at == 0 || write > *at {
                on_stale_page(page, *at == 0);
                // A page only partly in the range is copied in part: it
                // stays stale for the rest.
                if (page * page_size).max(start) >= from
                    && ((page + 1) * page_size).min(end) <= to
                {
                    *at = (*at).max(now);
                }
                all_fresh &= fresh(*at, write);
                run.get_or_insert(page);
            } else {
                all_fresh &= fresh(*at, write);
                if let Some(first) = run.take() {
                    runs.push(((first * page_size).max(from), (page * page_size).min(to)));
                }
            }
        }
        if let Some(c) = chunks.as_mut() {
            c.walked(&span, all_fresh);
        }
    }
    if let Some(first) = run {
        runs.push(((first * page_size).max(from), ((last + 1) * page_size).min(to)));
    }
    (runs, walked, passed)
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;

    const PAGE: usize = 64 << 10;

    struct Rig {
        start: usize,
        len: usize,
        copied: Vec<u64>,
        verified: Vec<u64>,
        written: Written,
        asked: u64,
    }

    impl Rig {
        fn new(base: usize, pages: usize) -> Self {
            Rig {
                start: base * PAGE,
                len: pages * PAGE,
                copied: vec![0; pages],
                verified: Vec::new(),
                written: Written::new(),
                asked: 0,
            }
        }

        fn ask(&mut self) -> u64 {
            self.asked += 1;
            self.asked
        }

        fn write(&mut self, page: usize) {
            let asking = self.ask();
            self.written.note(page, asking, true);
        }

        fn refresh_bytes(
            &mut self,
            now: u64,
            from: usize,
            to: usize,
            skip: bool,
        ) -> (Vec<(usize, usize)>, usize) {
            let first = from / PAGE;
            let last = to.div_ceil(PAGE);
            let mut marks = Vec::new();
            let mut noted = Vec::new();
            self.written
                .extend_noted(first, last, skip.then_some(&mut marks), &mut noted);
            let verified = skip.then_some((&mut self.verified, marks.as_slice()));
            let (runs, _walked, passed) = plan_stale_runs(
                self.start,
                self.len,
                PAGE,
                &mut self.copied,
                verified,
                from,
                to,
                now,
                &noted,
                |_, _| {},
            );
            (runs, passed)
        }

        fn refresh_pages(&mut self, first: usize, last: usize, skip: bool) -> (Vec<(usize, usize)>, usize) {
            let now = self.ask();
            self.refresh_bytes(now, first * PAGE, (last + 1) * PAGE, skip)
        }
    }

    #[test]
    fn parse_mode_defaults_on_and_handles_off_and_alt() {
        assert_eq!(parse_mode(None), 1);
        assert_eq!(parse_mode(Some("")), 1);
        assert_eq!(parse_mode(Some("1")), 1);
        assert_eq!(parse_mode(Some("0")), 0);
        assert_eq!(parse_mode(Some(" FALSE ")), 0);
        assert_eq!(parse_mode(Some("off")), 0);
        assert_eq!(parse_mode(Some("no")), 0);
        assert_eq!(parse_mode(Some("alt")), 2);
        assert_eq!(parse_mode(Some(" ALT ")), 2);
    }

    #[test]
    fn a_write_has_its_chunk_walked_and_no_other() {
        let mut r = Rig::new(0, 128);
        r.refresh_pages(0, 127, true);
        r.write(70);
        assert_eq!(
            r.refresh_pages(0, 127, true),
            (vec![(70 * PAGE, 71 * PAGE)], 96)
        );
        assert_eq!(r.refresh_pages(0, 127, true), (vec![], 128));
    }

    #[test]
    fn skipped_chunk_with_historical_write_does_not_desync_later_chunk() {
        let mut r = Rig::new(0, 128);
        // Historical write in chunk 0 (page 5), then full refresh marks all chunks clean.
        r.write(5);
        assert_eq!(
            r.refresh_pages(0, 127, true),
            (vec![(0, 128 * PAGE)], 0)
        );
        // New write in chunk 2 (page 70); chunk 0 still has (5, 1) in `noted` and is skipped!
        r.write(70);
        assert_eq!(
            r.refresh_pages(0, 127, true),
            (vec![(70 * PAGE, 71 * PAGE)], 96)
        );
    }

    #[test]
    fn a_chunk_walked_in_part_is_not_remembered() {
        let mut r = Rig::new(0, 64);
        r.refresh_pages(0, 39, true);
        assert_eq!(
            r.refresh_pages(0, 63, true),
            (vec![(40 * PAGE, 64 * PAGE)], 32)
        );
    }

    #[test]
    fn a_page_taken_in_part_keeps_its_chunk_walked() {
        let mut r = Rig::new(0, 32);
        let now = r.ask();
        // Leave last 1 byte of page 31 out so page 31 stays partial and chunk 0 stays unverified.
        r.refresh_bytes(now, 0, 32 * PAGE - 1, true);
        assert_eq!(
            r.refresh_pages(0, 31, true),
            (vec![(31 * PAGE, 32 * PAGE)], 0)
        );
    }

    #[test]
    fn a_write_numbered_after_the_standing_asking_keeps_its_chunk_walked() {
        let mut r = Rig::new(0, 32);
        r.refresh_pages(0, 31, true);
        let standing = r.ask();
        r.write(3);
        for _ in 0..2 {
            assert_eq!(
                r.refresh_bytes(standing, 0, 32 * PAGE, true),
                (vec![(3 * PAGE, 4 * PAGE)], 0)
            );
        }
        assert_eq!(
            r.refresh_pages(0, 31, true),
            (vec![(3 * PAGE, 4 * PAGE)], 0)
        );
        assert_eq!(r.refresh_pages(0, 31, true), (vec![], 32));
    }

    #[test]
    fn a_passed_over_chunk_ends_a_run_where_it_starts() {
        let mut r = Rig::new(0, 96);
        r.refresh_pages(32, 63, true);
        assert_eq!(
            r.refresh_pages(0, 95, true),
            (vec![(0, 32 * PAGE), (64 * PAGE, 96 * PAGE)], 32)
        );
    }

    #[test]
    fn the_same_runs_with_and_without_the_skip() {
        let (mut on, mut off) = (Rig::new(17, 300), Rig::new(17, 300));
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let (mut standing, mut passed) = (None, 0);
        for _ in 0..20_000 {
            match next(8) {
                0 | 1 => {
                    let p = 17 + next(300);
                    on.write(p);
                    off.write(p);
                }
                2 => {
                    let asking = on.ask();
                    assert_eq!(asking, off.ask());
                    standing = Some(asking);
                }
                3 => standing = None,
                _ => {
                    let a = 17 + next(300);
                    let b = (a + next(200)).min(316);
                    let new = on.ask();
                    assert_eq!(new, off.ask());
                    let now = standing.unwrap_or(new);
                    let head_off = if next(2) == 0 { 128 } else { 0 };
                    let tail_cut = if next(2) == 0 { 128 } else { 0 };
                    let from = a * PAGE + head_off;
                    let to = (b + 1) * PAGE - tail_cut;
                    let (runs_on, skipped) = on.refresh_bytes(now, from, to, true);
                    let (runs_off, none) = off.refresh_bytes(now, from, to, false);
                    assert_eq!(runs_on, runs_off);
                    assert_eq!(on.copied, off.copied);
                    assert_eq!(none, 0);
                    passed += skipped;
                }
            }
        }
        assert!(passed > 0);
    }

    #[test]
    fn every_note_moves_its_chunks_mark_and_none_while_off() {
        let mut w = Written::new();
        w.note(3, 9, false);
        let mut marks = Vec::new();
        let mut noted = Vec::new();
        w.extend_noted(0, 64, Some(&mut marks), &mut noted);
        assert_eq!(noted, [(3, 9)]);
        assert!(marks.is_empty());
        w.note(3, 9, true);
        w.note(33, 9, true);
        noted.clear();
        w.extend_noted(0, 64, Some(&mut marks), &mut noted);
        assert_eq!(marks, [(0, 1), (1, 2)]);
        w.note(3, 9, true);
        marks.clear();
        noted.clear();
        w.extend_noted(0, 32, Some(&mut marks), &mut noted);
        assert_eq!(marks, [(0, 3)]);
        assert_eq!(w.get(&33), Some(&9), "read as the map it holds");
    }
}
