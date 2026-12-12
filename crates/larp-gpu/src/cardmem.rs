//! The card's memory as one budget for the whole layer: what the system
//! allows, what the layer aims to stay under, and what each pool may be
//! asked to give up for it.
//!
//! The system accounts a budget of the card's own memory to the process and
//! does not refuse what goes past it: it moves the excess to the PC's
//! memory, the card then reads it from there, and frames take seconds until
//! the device is removed (two release runs on a card with a budget of
//! 7.1 GB, as a Series S: 11.8 and 13.6 GB in use at the removal). Nothing
//! of the title's sizes itself by the host's card (its budgets are constants
//! by console), so the bound is the layer's to keep. `crate::hostmem` is
//! the account of what each pool holds; this module is what is done with it.
//!
//! **The figures.** The system's budget and use ([`figures`]) are asked once
//! a frame and held: every reader in a frame goes by the same figures, and
//! a copy made on a title thread costs no call into the system. The launch
//! may name a lower budget (`larp run --card-budget`, [`ask`]): for a
//! card other programs share, and for a run on a large card that is to
//! behave as a small one.
//!
//! **The target** is the budget less a margin ([`Figures::target`]): the
//! system's budget moves by hundreds of MB while a title runs, and what no
//! pool names (the runtime's and the driver's own) grows with it. The layer
//! aims to keep the use at or under the target.
//!
//! **The classes.** A pool is of one class ([`Class`]), which says what is
//! done with it when the use nears the target, in this order:
//! - a cache is dropped (the kept mip textures, `crate::mips` `Store::trim`;
//!   free space of the layer's heaps);
//! - what can be placed in the PC's memory instead is placed there
//!   ([`try_place`], asked when a copy is made);
//! - the title's own demand is left to the title, which bounds it by its
//!   stream budget: that budget stepped down while the world ran had the
//!   title retry refused loads tens of thousands of times a frame and shed
//!   slowly, so nothing here moves it; the player can ask for coarser
//!   streamed textures (the texture detail, [`ask_texture_drop`]), which the
//!   title then streams by its own level choice;
//! - the rest is required and is never refused.
//!
//! What was given up is counted in every build and said with the account's
//! line ([`line`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::hostmem::Pool;

/// What may be done with a pool's memory when the use nears the target
/// (module comment), in the order it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Class {
    /// Held to save work, made again from what the title or the layer still
    /// has: dropped first.
    Cache = 0,
    /// On the card for speed, with a variant in the PC's memory.
    Placeable,
    /// What the title streams, bounded by its own stream budget.
    TitleDemand,
    /// What the title's frame cannot do without.
    Required,
}

/// Every class, in [`Class`]'s order, with its name in the line.
pub(crate) const CLASSES: [(Class, &str); 4] = [
    (Class::Cache, "cache"),
    (Class::Placeable, "placeable"),
    (Class::TitleDemand, "the title's streaming"),
    (Class::Required, "required"),
];

/// The class of `pool`'s memory on the card. The streamed textures are two
/// classes in one pool: the kept ones are a cache, counted apart by the
/// caller (`crate::mips::kept_bytes`).
pub(crate) fn class(pool: Pool) -> Class {
    match pool {
        Pool::Streamed | Pool::Geometry => Class::TitleDemand,
        Pool::Copies | Pool::Bind => Class::Placeable,
        Pool::Textures
        | Pool::FedHeap
        | Pool::RayTracing
        | Pool::FrameGen
        | Pool::Sharpen
        | Pool::RayReconstruction
        | Pool::Upload
        | Pool::ReadBack
        | Pool::Diagnostics
        | Pool::AliasPool => Class::Required,
    }
}

/// The budget the launch asked for, in bytes; 0: the system's.
static ASKED: AtomicU64 = AtomicU64::new(0);

/// The launch names a budget of the card's memory (`larp run
/// --card-budget`), in bytes: it takes the place of the system's where it
/// is lower. Call before the title runs.
pub fn ask(budget: Option<u64>) {
    ASKED.store(budget.unwrap_or(0), Relaxed);
    if let Some(b) = budget {
        tracing::info!("card memory: budget {} MB (--card-budget); the lower of it and the system's holds", b >> 20);
    }
}

/// The card's memory as the layer goes by it, in bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Figures {
    /// The budget: the system's, or the launch's where that is lower.
    pub(crate) budget: u64,
    /// The system's own budget.
    pub(crate) system: u64,
    /// The card's own memory in use, by the system's count.
    pub(crate) used: u64,
}

impl Figures {
    /// What the layer aims to stay under: the budget less a sixteenth of
    /// it, at least [`MARGIN_LEAST`].
    pub(crate) fn target(&self) -> u64 {
        self.budget.saturating_sub((self.budget / 16).max(MARGIN_LEAST))
    }

    /// The free space the streamed textures' heaps are held at while the
    /// use is near the target (`crate::mips` `Store::trim`): what the
    /// textures of the next frames take with no heap made. A sixteenth of
    /// the budget, between [`RESERVE_LEAST`] and [`RESERVE_MOST`].
    pub(crate) fn reserve(&self) -> u64 {
        (self.budget / 16).clamp(RESERVE_LEAST, RESERVE_MOST)
    }
}

/// The least margin between the budget and the target.
pub(crate) const MARGIN_LEAST: u64 = 256 << 20;
/// The bounds of [`Figures::reserve`].
const RESERVE_LEAST: u64 = 256 << 20;
const RESERVE_MOST: u64 = 1 << 30;

/// How long figures are held when no frame begins (a load).
const HELD: Duration = Duration::from_millis(50);

/// The last look at the system: the frame and the time of it, what it
/// gave, and the bytes of the streamed textures' heaps then; and where the
/// stretch [`settled`] judges began: its time, frame, draws and streamed
/// textures' bytes.
struct Look {
    frame: u64,
    at: Option<Instant>,
    figures: Option<Figures>,
    heaps: u64,
    stretch: Option<(Instant, u64, u64, u64)>,
    epoch: u64,
}

static LOOK: Mutex<Look> = Mutex::new(Look { frame: 0, at: None, figures: None, heaps: 0, stretch: None, epoch: 0 });

/// The world has run settled ([`settled`]): from then on for the run.
static SETTLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The bytes of the streamed textures' heaps at the last look, and the
/// most they have been. The heaps, not the textures in them: the use
/// counts the heaps whole, and the free space kept in them for the next
/// textures (`crate::mips` `Store::trim`) is no room for a copy.
static STREAMED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// How long a stretch [`settled`] judges lasts, the frames and the draws a
/// frame it takes for the world (as `crate::capture` takes 500 draws for
/// its first frame), the share of the budget the streamed textures must
/// hold at its end, and the share they may grow by in it.
const STRETCH: Duration = Duration::from_secs(10);
const WORLD_FRAMES: u64 = 100;
const WORLD_DRAWS: u64 = 500;
const WORLD_STREAMED: u64 = 16;
const SETTLED_GROWTH: u64 = 64;

/// Whether a stretch of frames from `(frame0, drawn0, taken0)` to `(frame,
/// drawn, taken)` (`taken`: the streamed textures' bytes) was the world
/// running settled: [`WORLD_FRAMES`] frames or more (not one heavy frame
/// and a long wait), [`WORLD_DRAWS`] draws a frame or more, the streamed
/// textures at a [`WORLD_STREAMED`]th of `budget` or more (a 3D menu or
/// an intro streams little), and grown by a [`SETTLED_GROWTH`]th of it at
/// most (a world still loading grows them by gigabytes).
fn settled(budget: u64, [frame0, drawn0, taken0]: [u64; 3], [frame, drawn, taken]: [u64; 3]) -> bool {
    let frames = frame.saturating_sub(frame0);
    frames >= WORLD_FRAMES
        && drawn.saturating_sub(drawn0) / frames >= WORLD_DRAWS
        && taken >= budget / WORLD_STREAMED
        && taken.saturating_sub(taken0) <= budget / SETTLED_GROWTH
}

fn refresh_look(l: &mut Look, frame: u64) {
    if l.at.is_some_and(|at| l.frame == frame && at.elapsed() < HELD) {
        return;
    }
    let [heaps, taken] = crate::texheap::bytes().unwrap_or_default();
    let own_card = crate::hostmem::card_total(heaps);
    let asked = ASKED.load(Relaxed);
    l.figures = crate::host::host().and_then(|h| h.video_memory()).map(|[system, used, ..]| Figures {
        budget: if asked == 0 { system } else { system.min(asked) },
        system,
        used: used.max(own_card),
    });
    l.heaps = heaps;
    l.epoch = l.epoch.wrapping_add(1);
    PLACED_SINCE.store(0, Relaxed);
    let now = Instant::now();
    (l.frame, l.at) = (frame, Some(now));
    STREAMED[0].store(heaps, Relaxed);
    STREAMED[1].fetch_max(heaps, Relaxed);
    let drawn = crate::draw::drawn();
    match l.stretch {
        Some((since, frame0, drawn0, taken0)) if now.duration_since(since) >= STRETCH => {
            if let Some(f) = l.figures
                && !SETTLED.load(Relaxed)
                && settled(f.budget, [frame0, drawn0, taken0], [frame, drawn, taken])
            {
                SETTLED.store(true, Relaxed);
                tracing::info!(
                    frame,
                    used_mb = f.used >> 20,
                    target_mb = f.target() >> 20,
                    budget_mb = f.budget >> 20,
                    streamed_mb = taken >> 20,
                    "card memory: the world runs settled; copies of title memory go to the card's memory up to the \
                     target from now on, less the room the streamed textures had at their most"
                );
            }
            l.stretch = Some((now, frame, drawn, taken));
        }
        Some(_) => {}
        None => l.stretch = Some((now, frame, drawn, taken)),
    }
    add(LOOKS, 1);
    if l.figures.is_some_and(|f| f.used > f.target()) {
        add(LOOKS_OVER, 1);
    }
}

/// The figures of this frame and the streamed textures' heaps' bytes at the
/// look that gave them; the system is asked at the first call of a frame
/// (and after [`HELD`] where none begins). `None`: the system reports none.
fn look() -> (Option<Figures>, u64) {
    let frame = crate::frame::current();
    let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut l, frame);
    (l.figures, l.heaps)
}

/// The card's memory as the layer goes by it this frame; `None`: the
/// system reports no figures.
pub(crate) fn figures() -> Option<Figures> {
    look().0
}

/// Cleanup may run between budget samples. Charge growth and reservations
/// the same way as placement. Slack within texture heaps can absorb texture
/// churn but cannot pay for other allocations or extend the driver's budget.
pub(crate) fn sweep_budget() -> Option<(Figures, u64)> {
    let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut l, crate::frame::current());
    let mut f = l.figures?;
    let heaps = crate::texheap::bytes();
    f.used = current_use(f.used, l.heaps, heaps).saturating_add(PLACED_SINCE.load(Relaxed));
    Some((f, heaps.map_or(0, |[all, taken]| all.saturating_sub(taken))))
}

/// The texture detail the player asked for (`larp_game` `settings.rs`
/// `Target::TextureDetail`): how many levels below the title's choice every
/// streamed texture is asked for, 0 to 2. The title's own band choice is
/// replaced whole by one that takes this many bands off its answer
/// (`apps/larp` `hooks.rs` `stream_band`); the title then drops the
/// levels through its own jobs and sets its own views. Textures loaded
/// whole with their resource have no bands and keep every level.
static TEXTURE_DROP: AtomicU64 = AtomicU64::new(0);

/// Whether the title's band choice is the layer's (`stream_band` placed).
static TEXTURE_DROP_PLACED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The player's texture detail: `levels` below the title's choice.
pub fn ask_texture_drop(levels: u32) {
    let levels = levels.min(MOST_TEXTURE_DROP);
    if TEXTURE_DROP.swap(u64::from(levels), Relaxed) != u64::from(levels) {
        tracing::info!("card memory: streamed textures {levels} levels below the title's choice");
    }
}

/// The most levels [`ask_texture_drop`] takes: the bands are four, and the
/// coarsest stays.
const MOST_TEXTURE_DROP: u32 = 2;

/// The levels below the title's choice; read at every band the title
/// chooses.
pub fn texture_drop() -> u32 {
    TEXTURE_DROP.load(Relaxed) as u32
}

/// The title's band choice is the layer's: [`ask_texture_drop`] reaches it.
pub fn texture_drop_placed() {
    TEXTURE_DROP_PLACED.store(true, Relaxed);
}

/// The texture detail's line for the menu: empty when it takes effect.
pub fn texture_drop_status() -> String {
    if TEXTURE_DROP_PLACED.load(Relaxed) {
        String::new()
    } else {
        "not in effect: the title's band choice is not the layer's on this build".to_owned()
    }
}

/// Whether the streamed textures' heaps may grow by `bytes`: the use, with
/// what those heaps grew by since the frame's look, stays at or under the
/// target. With no figures, they may.
pub(crate) fn may_grow(bytes: u64) -> bool {
    let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut l, crate::frame::current());
    let Some(f) = l.figures else { return true };
    // Copies and textures share the same headroom between budget samples.
    current_use(f.used, l.heaps, crate::texheap::bytes())
        .saturating_add(PLACED_SINCE.load(Relaxed))
        .saturating_add(bytes) <= f.target()
}

fn current_use(used: u64, at_look: u64, textures: Option<[u64; 2]>) -> u64 {
    used.saturating_add(textures.map_or(0, |[heaps, _]| heaps.saturating_sub(at_look)))
}

/// A tentative reservation of card-memory placement budget from [`try_place`].
/// Call [`Placement::commit`] once the allocation is confirmed to have landed on
/// the card; dropping an uncommitted `Placement` refunds the reserved bytes if
/// the same look window is still active.
pub(crate) struct Placement {
    bytes: u64,
    epoch: u64,
}

impl Placement {
    /// Confirms that the reserved allocation landed on the card, keeping the
    /// budget debited.
    pub(crate) fn commit(mut self) {
        self.bytes = 0;
    }
}

impl Drop for Placement {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if l.epoch == self.epoch {
            release_placement(&PLACED_SINCE, self.bytes);
        }
    }
}

/// [`try_place`] under the `LOOK` lock: the limit is [`place_limit`]'s, and
/// a refusal is said ([`refused`], which takes no lock) with `what`.
fn try_place_locked(l: &Look, bytes: u64, what: &'static str) -> Option<Placement> {
    let Some(f) = l.figures else {
        return Some(Placement { bytes: 0, epoch: l.epoch });
    };
    let limit = place_limit(&f, SETTLED.load(Relaxed), [0, 1].map(|i| STREAMED[i].load(Relaxed)));
    // Construct `Placement` only after `reserve_placement` succeeds: eager
    // construction (e.g. `bool::then_some`) drops `Placement` on refusal while
    // `LOOK` is held, self-deadlocking in `Placement::drop`.
    let used = current_use(f.used, l.heaps, crate::texheap::bytes());
    if reserve_placement(&PLACED_SINCE, used, limit, bytes) {
        Some(Placement { bytes, epoch: l.epoch })
    } else {
        refused(what, bytes, &Figures { used, ..f }, PLACED_SINCE.load(Relaxed), limit);
        None
    }
}

/// Reserves `bytes` of card-memory placement budget and returns a [`Placement`]
/// guard that refunds the reservation on drop unless [`Placement::commit`] is
/// called after the allocation is confirmed to land on the card.
///
/// `what` names the copy for the line that says a refusal ([`refused`]).
pub(crate) fn try_place(bytes: u64, what: &'static str) -> Option<Placement> {
    let frame = crate::frame::current();
    let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut l, frame);
    try_place_locked(&l, bytes, what)
}

fn reserve_placement(placed: &AtomicU64, used: u64, limit: u64, bytes: u64) -> bool {
    placed.fetch_update(Relaxed, Relaxed, |current| {
        let next = current.checked_add(bytes)?;
        (next <= limit.checked_sub(used)?).then_some(next)
    }).is_ok()
}

fn release_placement(placed: &AtomicU64, bytes: u64) {
    let _ = placed.fetch_update(Relaxed, Relaxed, |current| Some(current.saturating_sub(bytes)));
}

/// The use a copy of title memory may bring the card's to ([`try_place`]).
///
/// Until the world has run settled (`settled`, [`settled`]): four fifths
/// of the budget. The first copies are made as the world loads, before its
/// textures and targets are on the card, and the use then does not count
/// them: the fifth is theirs.
///
/// Once it has, the textures and targets are on the card and in the use,
/// and four fifths left every copy asked later in the PC's memory, where
/// it stays for the run (a card at 88% of its budget after the title's
/// frame reset, its new windows in the PC's memory: from 30 frames a
/// second to 9 to 13). The limit is then the target, less what the
/// streamed textures' heaps (`[now, most]`, [`STREAMED`]) are short of
/// the most they held: a load later in the run (a fast travel) gives
/// their heaps back and streams them again, and that room stays theirs.
/// Never under four fifths.
fn place_limit(f: &Figures, settled: bool, [streamed, most]: [u64; 2]) -> u64 {
    let load = f.budget / 10 * 8;
    if !settled {
        return load;
    }
    load.max(f.target().saturating_sub(most.saturating_sub(streamed)))
}

/// Copies [`try_place`] left in the PC's memory for room, since the start.
pub(crate) static REFUSED: AtomicU64 = AtomicU64::new(0);

/// Says a copy [`try_place`] left in the PC's memory for room: the first
/// [`REFUSED_SAID`] one by one, then each that doubles the count. A copy
/// there stays there for the run, and the card reads it over the bus.
#[cold]
fn refused(what: &'static str, bytes: u64, f: &Figures, placed: u64, limit: u64) {
    let nth = REFUSED.fetch_add(1, Relaxed) + 1;
    if nth <= REFUSED_SAID || nth.is_power_of_two() {
        let mb = |b: u64| b >> 20;
        tracing::info!(
            what,
            kb = bytes >> 10,
            used_mb = mb(f.used),
            placed_since_look_mb = mb(placed),
            limit_mb = mb(limit),
            target_mb = mb(f.target()),
            budget_mb = mb(f.budget),
            frame = crate::frame::current(),
            settled = SETTLED.load(Relaxed),
            nth,
            "card memory: a copy of title memory is left in the PC's memory for room (the first {REFUSED_SAID} said, \
             then each that doubles the count)"
        );
    }
}

/// How many of [`refused`]'s lines are said one by one.
const REFUSED_SAID: u64 = 16;

/// Whether the host copies of the title's alias pool share memory as the
/// title's resources share pages (`crate::poolheap`): on a card whose
/// budget is under [`SHARE_UNDER`]. Sharing saves memory and nothing else,
/// so a card with room keeps a host copy of its own for each resource.
/// `LARP_ALIAS_SHARE=1` or `0` says it for the run, whatever the card.
pub(crate) fn share_pool() -> bool {
    static ASKED: std::sync::LazyLock<Option<bool>> =
        std::sync::LazyLock::new(|| match std::env::var("LARP_ALIAS_SHARE").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        });
    // By the first figures there are, and then for the run: the budget
    // moves while the title runs, and a pool laid out is not taken apart.
    static BY_BUDGET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    ASKED.unwrap_or_else(|| match BY_BUDGET.get() {
        Some(&share) => share,
        None => figures().is_some_and(|f| *BY_BUDGET.get_or_init(|| f.budget < SHARE_UNDER)),
    })
}

/// The budget under which the alias pool's host copies share memory
/// ([`share_pool`]): as a Series S, with a host copy each, the layer held
/// 9.4 to 9.7 GB on the card. (The system's budget is under the card's
/// size: a card of 10 GB has about 9.)
const SHARE_UNDER: u64 = 10 << 30;

/// The bytes [`try_place`] allowed since the last look at the system.
static PLACED_SINCE: AtomicU64 = AtomicU64::new(0);

// What was given up and what went past the target, since the last line.
const LOOKS: usize = 0;
const LOOKS_OVER: usize = 1;
/// Kept textures dropped for the target, and their bytes.
pub(crate) const KEPT_DROPPED: usize = 2;
pub(crate) const KEPT_DROPPED_BYTES: usize = 3;
/// Textures placed in a heap made past the target (no room in the heaps
/// there were), and textures larger than a heap, given one of their own.
pub(crate) const PAST_TARGET: usize = 4;
pub(crate) const OWN_HEAP: usize = 5;
/// Streamed textures placed; those of them placed with reduced alignment
/// (4 KiB small placement or D3D12 Tight Alignment), and the bytes that took
/// less than the default alignment would have (`crate::texheap`).
pub(crate) const PLACED: usize = 6;
pub(crate) const PLACED_SMALL: usize = 7;
pub(crate) const PLACED_SMALL_SAVED: usize = 8;
const COUNTS: usize = 9;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// Counts `n` of `what` (one of the constants above).
pub(crate) fn add(what: usize, n: u64) {
    COUNT[what].fetch_add(n, Relaxed);
}

/// The budget's part of the account's line (`crate::hostmem` `line`), with
/// `kept` bytes of kept textures and the account `a`; the counts are since
/// the last call.
pub(crate) fn line(a: &crate::hostmem::Account, kept: u64) -> String {
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].swap(0, Relaxed));
    let mb = |b: u64| b >> 20;
    let Some(f) = figures() else {
        return "; the card's budget: the system reports no figures, so nothing is bounded".to_owned();
    };
    let mut by = [0u64; CLASSES.len()];
    for (pool, bytes) in a.largest(crate::hostmem::Place::Card) {
        by[class(pool) as usize] += bytes;
    }
    // The kept textures are the streamed pool's cache; the heaps' free
    // space is nobody's.
    let kept = kept.min(by[Class::TitleDemand as usize]);
    by[Class::TitleDemand as usize] -= kept;
    by[Class::Cache as usize] += kept + a.free[crate::hostmem::Place::Card as usize];
    let named: u64 = by.iter().sum();
    by[Class::Required as usize] += f.used.saturating_sub(named);
    let classes = CLASSES.iter().map(|&(class, name)| format!("{name} {}", mb(by[class as usize]))).collect::<Vec<_>>().join(", ");
    let heaps = crate::texheap::blocks().map_or(String::new(), |[blocks, pooled, all]| {
        format!(
            "; the streamed textures' heaps: {blocks} of {} MB, {} MB in heaps of one texture",
            mb(crate::texheap::BLOCK),
            mb(all.saturating_sub(pooled))
        )
    });
    format!(
        "; the card's budget: target {} of a budget of {}{}, the use {} it by {}; by class: {classes} (what no pool names \
         is with the required){heaps}; since the last line: {} of {} looks over the target, {} kept textures dropped for \
         it ({} MB), {} textures placed in a heap made past it, {} given a heap of their own; of {} streamed textures \
         placed {} with small/tight alignment, {} MB less than at 64 KiB",
        mb(f.target()),
        mb(f.budget),
        if f.budget < f.system { " (--card-budget)" } else { "" },
        if f.used > f.target() { "over" } else { "under" },
        mb(f.used.abs_diff(f.target())),
        c[LOOKS_OVER],
        c[LOOKS],
        c[KEPT_DROPPED],
        mb(c[KEPT_DROPPED_BYTES]),
        c[PAST_TARGET],
        c[OWN_HEAP],
        c[PLACED],
        c[PLACED_SMALL],
        mb(c[PLACED_SMALL_SAVED]),
    )
}

#[cfg(test)]
mod tests {
    use super::{Figures, place_limit, settled};

    const GB: u64 = 1 << 30;
    const MB: u64 = 1 << 20;

    #[test]
    fn copies_go_up_to_the_target_once_the_world_runs_settled() {
        // The run that dropped to 9-13 fps: 11.8 GB used of a 13.4 GB
        // budget at the title's frame reset (88%).
        let f = Figures { budget: 13_400 * MB, system: 13_400 * MB, used: 11_800 * MB };
        let load = f.budget / 10 * 8;
        // Loading the world: four fifths, whatever the textures.
        assert_eq!(place_limit(&f, false, [0, 0]), load);
        assert_eq!(place_limit(&f, false, [3 * GB, 3 * GB]), load);
        assert!(f.used + 4 * MB > load, "a window was refused there");
        // Settled, the streamed textures' heaps at their most (the free
        // space kept in them does not count): the target.
        assert_eq!(place_limit(&f, true, [3 * GB, 3 * GB]), f.target());
        assert!(f.used + 4 * MB <= f.target(), "the window goes on the card");
        // Settled, heaps given back by a later load: their room is kept.
        assert_eq!(place_limit(&f, true, [3 * GB - 500 * MB, 3 * GB]), f.target() - 500 * MB);
        // Never under four fifths.
        assert_eq!(place_limit(&f, true, [0, 6 * GB]), load);
    }

    #[test]
    fn the_world_runs_settled_with_its_draws_and_little_texture_growth() {
        let budget = 13_400 * MB;
        // Ten seconds at 30 fps, 3,000 draws a frame, textures steady.
        assert!(settled(budget, [1000, 0, 3 * GB], [1300, 900_000, 3 * GB + 100 * MB]));
        // A 3D menu or an intro: draws, but little streamed.
        assert!(!settled(budget, [1000, 0, 200 * MB], [1300, 900_000, 200 * MB]));
        // One heavy frame, then a long wait (a compile).
        assert!(!settled(budget, [1000, 0, 3 * GB], [1001, 5_000, 3 * GB]));
        // Still streaming the world in.
        assert!(!settled(budget, [1000, 0, GB], [1300, 900_000, 3 * GB]));
        // A loading screen or a menu: few draws.
        assert!(!settled(budget, [1000, 0, GB], [1300, 30_000, GB]));
        // No frame in the stretch.
        assert!(!settled(budget, [1000, 0, GB], [1000, 0, GB]));
    }
}

#[cfg(test)]
mod placement_budget_tests {
    use super::*;

    #[test]
    fn only_one_racing_request_can_take_the_last_bytes() {
        let placed = AtomicU64::new(0);
        let barrier = std::sync::Barrier::new(8);
        let winners = std::thread::scope(|s| {
            let workers: Vec<_> = (0..8).map(|_| s.spawn(|| {
                barrier.wait();
                reserve_placement(&placed, 16, 24, 8)
            })).collect();
            workers.into_iter().map(|w| usize::from(w.join().unwrap())).sum::<usize>()
        });
        assert_eq!(winners, 1);
        assert_eq!(placed.load(Relaxed), 8);
        assert!(!reserve_placement(&placed, 25, 24, 0));
        assert!(!reserve_placement(&placed, 0, u64::MAX, u64::MAX));
        assert_eq!(placed.load(Relaxed), 8);
    }

    #[test]
    fn texture_growth_and_pending_copies_share_the_budget() {
        let placed = AtomicU64::new(4);
        let used = current_use(70, 30, Some([35, 18]));
        assert!(!reserve_placement(&placed, used, 80, 2));
        assert!(reserve_placement(&placed, used, 80, 1));
        assert_eq!(current_use(70, 30, Some([20, 10])), 70);
        assert_eq!(current_use(70, 30, None), 70);
        assert_eq!(current_use(u64::MAX, 30, Some([35, 18])), u64::MAX);
    }

    #[test]
    fn release_placement_refunds_uncommitted_bytes_and_saturates_at_zero() {
        let placed = AtomicU64::new(0);
        assert!(reserve_placement(&placed, 16, 24, 8));
        assert!(!reserve_placement(&placed, 16, 24, 1));
        release_placement(&placed, 8);
        assert_eq!(placed.load(Relaxed), 0);
        assert!(reserve_placement(&placed, 16, 24, 8));
        release_placement(&placed, 100);
        assert_eq!(placed.load(Relaxed), 0);
    }

    #[test]
    fn try_place_refusal_does_not_drop_placement_under_look_lock() {
        struct Restore {
            figures: Option<Figures>,
            epoch: u64,
            placed: u64,
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                (l.figures, l.epoch) = (self.figures, self.epoch);
                PLACED_SINCE.store(self.placed, Relaxed);
            }
        }

        // Declared before any `LOOK` guard so panic unwinding always drops in
        // order: `LOOK` guard -> `Placement` -> `Restore` (never locking `LOOK`
        // while `LOOK` is already held).
        let _restore = {
            let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let restore = Restore { figures: l.figures, epoch: l.epoch, placed: PLACED_SINCE.load(Relaxed) };
            l.figures = Some(Figures { budget: 100, system: 100, used: 70 });
            l.epoch = restore.epoch.wrapping_add(1);
            PLACED_SINCE.store(0, Relaxed);
            restore
        };
        let p;
        {
            let l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            // Within 80% budget (70 + 10 <= 80): reserves 10 bytes.
            p = try_place_locked(&l, 10, "a test copy").expect("first placement fits");
            assert_eq!(PLACED_SINCE.load(Relaxed), 10);

            // Over 80% budget (70 + 10 + 5 > 80): must return None without
            // constructing/dropping a `Placement` while `LOOK` is held (which
            // would self-deadlock on `LOOK` and wrongly refund `PLACED_SINCE`).
            assert!(try_place_locked(&l, 5, "a test copy").is_none());
            assert_eq!(PLACED_SINCE.load(Relaxed), 10);
        }

        // Dropping the uncommitted guard outside `LOOK` refunds it.
        drop(p);
        assert_eq!(PLACED_SINCE.load(Relaxed), 0);

        let committed;
        {
            let l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            committed = try_place_locked(&l, 10, "a test copy").expect("placement after refund fits");
        }
        committed.commit();
        assert_eq!(PLACED_SINCE.load(Relaxed), 10);
    }
}
