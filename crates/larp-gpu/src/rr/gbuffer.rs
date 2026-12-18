//! The title's G-buffer pass, seen where its targets are set
//! (`crate::draw`): six targets and depth, of the view formats [`PASS`].
//!
//! What is kept of a pass is which textures it drew (their host copies,
//! held), their size and the render frame it was seen in
//! ([`super::frame`]). The guide pass reads the textures where the upscaler
//! dispatch stands: on the card that is after the frame's G-buffer pass,
//! whichever thread recorded which first, so only which textures they are
//! must be right. A dispatch takes the pass seen in its own frame; or, where
//! its frame's pass is not recorded yet, the last frame's, if the same
//! textures were seen two frames running (a G-buffer that changes from
//! frame to frame would then be a frame old: refused).
//!
//! Only a pass that wrote the dispatch's own motion vectors and depth is
//! taken ([`pairs`]): the same textures, or ones the dispatch names placed
//! over them in the title's memory ([`crate::resource::alias_of`]). A pass
//! of the right size that did not (a mirror's, a probe's, another view's)
//! is never taken: its camera may not be the dispatch's, so Super
//! Resolution upscales that frame instead.

use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

use crate::host::HostList;
use crate::resource::HostTexture;

/// The pass's view formats, by target: sRGB RGBA8 albedo, RGBA8 smoothness
/// and normal, RGBA8 specular, RGBA8 cavity, RG16F motion vectors, RGBA8
/// subsurface.
pub(crate) const PASS: [u32; 6] = [29, 28, 28, 28, 34, 28];
const ALBEDO: usize = 0;
const NORMALS: usize = 1;
const SPECULAR: usize = 2;

/// How many passes are kept, each by its size, motion vectors and depth:
/// the main pass, and others of the same formats (a mirror's, a probe's),
/// which no dispatch takes but the one they wrote the vectors and depth of.
const KEPT: usize = 4;
/// The pass's motion vector target, which the upscaler dispatch hands over.
const VECTORS: usize = 4;

/// A target of the pass: the title's texture, its host copy and the format
/// the title viewed it in.
#[derive(Clone)]
struct Target {
    address: usize,
    copy: Arc<HostTexture>,
    view_format: u32,
}

/// The G-buffer pass of one size, as last seen.
#[derive(Clone)]
pub(crate) struct Seen {
    frame: u64,
    generation: u64,
    size: [u32; 2],
    /// Frames running in which the same textures were seen.
    stable: u32,
    /// Its motion vector and depth textures (title addresses).
    vectors: usize,
    depth: usize,
    targets: [Target; 3],
}

static SEEN: Mutex<Vec<Seen>> = Mutex::new(Vec::new());

/// What [`pick`] needs of a pass seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sighting {
    frame: u64,
    generation: u64,
    size: [u32; 2],
    stable: u32,
    /// Its motion vector and depth textures (title addresses, for the log).
    vectors: usize,
    depth: usize,
    /// It wrote the dispatch's motion vectors and depth ([`pairs`]): the
    /// pass the dispatch's frame was drawn by.
    own: bool,
}

/// Whether a pass that wrote the motion vectors `seen_vectors` and the
/// depth `seen_depth` drew the frame of a dispatch of `vectors` and `depth`
/// (title addresses): the same textures, or the dispatch's are placed over
/// them (`vectors_alias`, `depth_alias`: what [`crate::resource::alias_of`]
/// says of the dispatch's, which are alive; the pass's may not be).
fn pairs(
    seen: (usize, usize),
    dispatch: (usize, usize),
    vectors_alias: Option<usize>,
    depth_alias: Option<usize>,
) -> bool {
    let (seen_vectors, seen_depth) = seen;
    let (vectors, depth) = dispatch;
    let one = |seen: usize, named: usize, alias: Option<usize>| seen != 0 && (seen == named || alias == Some(seen));
    one(seen_vectors, vectors, vectors_alias) && one(seen_depth, depth, depth_alias)
}

/// Of the passes seen, the one a dispatch of `render` in `frame` and
/// `generation`, of motion vectors and depth `dispatch` (for the log),
/// takes: one that wrote the dispatch's motion vectors and depth, of at
/// least the render size, seen in this frame, or in the last one with the
/// same textures two frames running. Prefer the current frame, then the
/// smallest qualifying pass within that frame.
fn pick(seen: &[Sighting], frame: u64, generation: u64, render: [u32; 2], dispatch: (usize, usize)) -> Result<usize, String> {
    let fits = |s: &Sighting| s.size[0] >= render[0] && s.size[1] >= render[1];
    let current = |s: &Sighting| s.generation == generation && (s.frame == frame || s.frame + 1 == frame && s.stable >= 2);
    let best = seen
        .iter()
        .enumerate()
        .filter(|(_, s)| s.own && fits(s) && current(s))
        .min_by_key(|(_, s)| (s.frame != frame, u64::from(s.size[0]) * u64::from(s.size[1])));
    if let Some((at, _)) = best {
        return Ok(at);
    }
    let size = |s: &Sighting| format!("{}x{}", s.size[0], s.size[1]);
    if let Some(s) = seen.iter().find(|s| !s.own && fits(s) && current(s)) {
        return Err(format!(
            "the G-buffer pass of this frame ({}) wrote motion vectors {:#x} and depth {:#x}, not the dispatch's {:#x} \
             and {:#x}: not taken (its camera may be another)",
            size(s),
            s.vectors,
            s.depth,
            dispatch.0,
            dispatch.1
        ));
    }
    Err(match seen.iter().find(|s| s.own && fits(s) && s.generation == generation) {
        Some(s) if s.frame + 1 == frame => {
            "the G-buffer of this frame is not recorded yet, and the last frame's textures are new".to_owned()
        }
        Some(s) => format!("the G-buffer ({}) was last seen {} frames ago", size(s), frame.saturating_sub(s.frame)),
        None if seen.is_empty() => "the G-buffer pass is not seen yet".to_owned(),
        None => format!(
            "no G-buffer seen of the render size {}x{} that wrote the dispatch's motion vectors and depth (seen: {})",
            render[0],
            render[1],
            seen.iter().map(size).collect::<Vec<_>>().join(", ")
        ),
    })
}

/// The frames running a pass's textures have been seen in, after a sighting
/// in frame `now`: `was`, the count at the sighting before it, in frame
/// `last`, of the same textures (`same`) or of others. Only the frame right
/// after the last adds to the run; a sighting after a frame without one
/// starts it again (the pass was not seen in between: nothing says the
/// textures were the same there).
fn stable_after(was: u32, last: u64, now: u64, same: bool) -> u32 {
    if !same {
        1
    } else if last == now {
        was
    } else if last.checked_add(1) == Some(now) {
        was.saturating_add(1)
    } else {
        1
    }
}

/// Drops what was seen ([`super::invalidate`]).
pub(crate) fn forget() {
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// The title set six targets and a depth texture (`crate::draw`): each
/// target's address and the format its view names (0: none named), `depth`
/// the depth texture's address (0: none). Kept if they are the G-buffer.
pub(crate) fn bound(views: &[(usize, u32)], depth: usize) {
    if depth == 0 || views.len() != PASS.len() {
        return;
    }
    // The view formats first, which cost nothing to compare.
    if views.iter().zip(PASS).any(|(&(address, format), want)| address == 0 || format != 0 && format != want) {
        return;
    }
    // The pass sets its targets again after each interruption: once a
    // frame is enough.
    let key = views.iter().fold(depth as u64, |key, &(address, format)| key.rotate_left(13) ^ address as u64 ^ u64::from(format) << 56);
    static LAST: Mutex<(u64, u64, u64)> = Mutex::new((u64::MAX, u64::MAX, 0));
    let frame = super::frame();
    let generation = super::generation();
    let now = (frame, generation, key);
    if frame != 0 && *LAST.lock().unwrap_or_else(|e| e.into_inner()) == now {
        return;
    }
    let mut copies: Vec<Arc<HostTexture>> = Vec::with_capacity(PASS.len());
    let mut size: Option<[u32; 2]> = None;
    for (slot, &(address, format)) in views.iter().enumerate() {
        let Some(copy) = crate::resource::host_copy_made(address as crate::object::This) else { return };
        // SAFETY: a plain query of a live texture.
        let desc = unsafe { copy.texture.GetDesc() };
        if desc.Dimension != windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || desc.DepthOrArraySize != 1 || desc.SampleDesc.Count != 1
        {
            return;
        }
        if format == 0 && desc.Format.0 as u32 != PASS[slot] && !super::convert::typeless_of(PASS[slot], desc.Format.0 as u32) {
            return;
        }
        let Ok(width) = u32::try_from(desc.Width) else { return };
        let this = [width, desc.Height];
        if *size.get_or_insert(this) != this {
            return;
        }
        copies.push(copy);
    }
    let Some(size) = size else { return };
    let target = |slot: usize| Target {
        address: views[slot].0,
        copy: copies[slot].clone(),
        view_format: if views[slot].1 != 0 { views[slot].1 } else { PASS[slot] },
    };
    let seen = Seen {
        frame,
        generation,
        size,
        stable: 1,
        vectors: views[VECTORS].0,
        depth,
        targets: [target(ALBEDO), target(NORMALS), target(SPECULAR)],
    };
    let mut all = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    // Do not attribute textures inspected across a reset to a new frame.
    if frame != super::frame() || generation != super::generation() {
        return;
    }
    match all.iter_mut().find(|s| s.size == size && s.vectors == seen.vectors && s.depth == seen.depth) {
        Some(old) => {
            let same = old.generation == seen.generation
                && old.targets.iter().zip(&seen.targets).all(|(a, b)| a.address == b.address && Arc::ptr_eq(&a.copy, &b.copy));
            let stable = stable_after(old.stable, old.frame, seen.frame, same);
            *old = Seen { stable, ..seen };
        }
        None => {
            if all.is_empty() {
                tracing::info!(
                    size = format_args!("{}x{}", size[0], size[1]),
                    "Ray Reconstruction: the title's G-buffer pass found (its guides come from it)"
                );
            }
            if all.len() >= KEPT
                && let Some(oldest) = all.iter().enumerate().min_by_key(|(_, s)| s.frame).map(|(at, _)| at)
            {
                all.swap_remove(oldest);
            }
            all.push(seen);
        }
    }
    // A failed host-copy lookup must leave a later bind free to try again.
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = now;
}

/// The G-buffer a dispatch of `render` in `frame` and `generation`, of
/// motion vectors `vectors` and depth `depth` (title addresses), reads;
/// Err: why none (Super Resolution upscales the frame).
pub(crate) fn for_dispatch(frame: u64, generation: u64, render: [u32; 2], vectors: usize, depth: usize) -> Result<Seen, String> {
    // The dispatch's textures are alive; asked before the lock.
    let alias = |this: usize| crate::resource::alias_of(this as crate::object::This).map(|a| a as usize);
    let (vectors_alias, depth_alias) = (alias(vectors), alias(depth));
    let all = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let sightings: Vec<Sighting> = all
        .iter()
        .map(|s| Sighting {
            frame: s.frame,
            generation: s.generation,
            size: s.size,
            stable: s.stable,
            vectors: s.vectors,
            depth: s.depth,
            own: pairs((s.vectors, s.depth), (vectors, depth), vectors_alias, depth_alias),
        })
        .collect();
    let at = pick(&sightings, frame, generation, render, (vectors, depth))?;
    if all[at].vectors != vectors || all[at].depth != depth {
        static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                "Ray Reconstruction: the dispatch's motion vectors or depth are placed over the G-buffer pass's; \
                 that pass is taken (said once)"
            );
        }
    }
    Ok(all[at].clone())
}

/// A target's host texture and the format to read it in.
pub(crate) type Readable<'a> = (&'a ID3D12Resource, DXGI_FORMAT);

/// Validated G-buffer targets plus any enhanced-barrier transitions needed to
/// bracket the guide conversion pass on title-owned textures.
pub(crate) struct Prepared<'a> {
    pub albedo: Readable<'a>,
    pub normals: Readable<'a>,
    pub specular: Readable<'a>,
    pub to_srv: Vec<crate::barriers::Texture>,
    pub restore: Vec<crate::barriers::Texture>,
    pub needs_sync: bool,
}

/// None rejects the guide. Some(None) needs no layout transition.
fn guide_transition(recorded: Option<Option<u32>>) -> Option<Option<u32>> {
    match recorded {
        None => Some(None),
        Some(None) => None, // Local split-BEGIN without END.
        Some(Some(layout)) if crate::barriers::holds(layout, crate::barriers::ACCESS_SHADER_RESOURCE) => Some(None),
        Some(Some(layout)) if crate::barriers::guide_can_transition(layout) => Some(Some(layout)),
        Some(Some(_)) => None, // UNDEFINED, unrecognized, or incompatible with a direct list.
    }
}

impl Seen {
    /// Identity before any dispatch-side placement aliases.
    pub(super) fn identity(&self) -> [usize; 2] {
        [self.depth, self.vectors]
    }

    /// Albedo, normals and specular, as the guide pass reads them: each
    /// still the title's texture it was (else Err), layout-validated for SRV
    /// sampling (with transition/restore barriers when a title-owned target is
    /// locally in a non-SRV layout), and named on `list` as read by a shader
    /// outside the pixel stage.
    pub(crate) fn readable<'a>(&'a self, list: &HostList) -> Result<Prepared<'a>, String> {
        const NON_PIXEL_SHADER_RESOURCE: u32 = 0x40;
        let names = ["albedo", "normals", "specular"];
        let mut formats = Vec::with_capacity(3);
        let mut seen_keys = Vec::with_capacity(3);
        let mut to_srv = Vec::new();
        let mut restore = Vec::new();
        let mut needs_sync = false;

        for (target, name) in self.targets.iter().zip(names) {
            match crate::resource::host_copy_alive(target.address) {
                Some(copy) if Arc::ptr_eq(&copy, &target.copy) => {}
                _ => return Err(format!("the G-buffer's {name} texture was released or replaced")),
            }
            let format = super::convert::read_format(&target.copy.texture, target.view_format)
                .map_err(|why| format!("the G-buffer's {name}: {why}"))?;
            if target.copy.rest().is_none() {
                match guide_transition(list.recorded_layout(&target.copy, 0)) {
                    None => {
                        return Err(format!(
                            "the G-buffer's {name} texture is in an unsupported or pending split-barrier layout"
                        ));
                    }
                    Some(Some(layout)) => {
                        let key = Arc::as_ptr(&target.copy) as usize;
                        if !seen_keys.contains(&key) {
                            seen_keys.push(key);
                            let [enter, leave] = crate::barriers::around(
                                &target.copy.texture,
                                [0; 6],
                                layout,
                                crate::barriers::ACCESS_SHADER_RESOURCE,
                            );
                            to_srv.push(enter);
                            restore.push(leave);
                        }
                    }
                    Some(None) => {
                        needs_sync = true;
                    }
                }
            }
            formats.push(format);
        }

        for target in &self.targets {
            list.uses(target.address as crate::object::This, &target.copy, NON_PIXEL_SHADER_RESOURCE);
        }
        Ok(Prepared {
            albedo: (&self.targets[0].copy.texture, formats[0]),
            normals: (&self.targets[1].copy.texture, formats[1]),
            specular: (&self.targets[2].copy.texture, formats[2]),
            to_srv,
            restore,
            needs_sync,
        })
    }

    /// Keeps the textures alive until `list` has run.
    pub(crate) fn hold(&self, list: &HostList) {
        let copies: Vec<Arc<HostTexture>> = self.targets.iter().map(|t| t.copy.clone()).collect();
        list.hold(Box::new(copies));
    }
}

#[cfg(test)]
mod tests {
    use super::{Sighting, guide_transition, pairs, pick, stable_after};

    #[test]
    fn guide_inherits_srv_unless_a_local_barrier_covers_it() {
        use crate::barriers::LAYOUT_UNDEFINED;
        let read = crate::barriers::state_layout(0x40);
        let target = crate::barriers::state_layout(0x4);
        assert_eq!(guide_transition(None), Some(None));
        assert_eq!(guide_transition(Some(None)), None);
        assert_eq!(guide_transition(Some(Some(read))), Some(None));
        assert_eq!(guide_transition(Some(Some(target))), Some(Some(target)));
        assert_eq!(guide_transition(Some(Some(LAYOUT_UNDEFINED))), None);
        assert_eq!(guide_transition(Some(Some(0xdead))), None);
    }

    const DISPATCH: (usize, usize) = (0x40, 0x80);

    /// A pass that wrote the dispatch's motion vectors and depth.
    fn at(frame: u64, size: [u32; 2], stable: u32) -> Sighting {
        Sighting { frame, generation: 7, size, stable, vectors: DISPATCH.0, depth: DISPATCH.1, own: true }
    }

    /// One that did not (another view's).
    fn other(frame: u64, size: [u32; 2], stable: u32) -> Sighting {
        Sighting { vectors: 0x41, depth: 0x81, own: false, ..at(frame, size, stable) }
    }

    #[test]
    fn a_dispatch_takes_its_own_frames_pass_of_its_size() {
        let seen = [at(10, [1024, 1024], 5), at(10, [2640, 1104], 1)];
        assert_eq!(pick(&seen, 10, 7, [2640, 1104], DISPATCH), Ok(1));
        // Of two that fit, the closer size.
        let seen = [at(10, [3440, 1440], 5), at(10, [2640, 1104], 5)];
        assert_eq!(pick(&seen, 10, 7, [2640, 1104], DISPATCH), Ok(1));
    }

    #[test]
    fn a_pass_that_did_not_write_the_dispatchs_vectors_and_depth_is_never_taken() {
        // Not even of the exact size, alone or beside a larger own pass.
        let why = pick(&[other(10, [2640, 1104], 5)], 10, 7, [2640, 1104], DISPATCH).unwrap_err();
        assert!(why.contains("not the dispatch's 0x40 and 0x80"), "{why}");
        assert_eq!(pick(&[other(10, [2640, 1104], 5), at(10, [3440, 1440], 1)], 10, 7, [2640, 1104], DISPATCH), Ok(1));
        // An own pass that does not fit or is not current is not taken
        // either; the other one is still not.
        let small = at(10, [1320, 552], 5);
        assert!(pick(&[small, other(10, [2640, 1104], 1)], 10, 7, [2640, 1104], DISPATCH).is_err());
        let stale = at(9, [2640, 1104], 1);
        assert!(pick(&[stale, other(10, [3440, 1440], 1)], 10, 7, [2640, 1104], DISPATCH).is_err());
    }

    #[test]
    fn a_pass_pairs_by_its_textures_or_the_dispatchs_placed_over_them() {
        assert!(pairs((0x40, 0x80), (0x40, 0x80), None, None));
        assert!(!pairs((0x40, 0x81), (0x40, 0x80), None, None), "another depth");
        assert!(!pairs((0x41, 0x80), (0x40, 0x80), None, None), "other vectors");
        // The dispatch's vectors are a texture placed over the pass's.
        assert!(pairs((0x41, 0x80), (0x40, 0x80), Some(0x41), None));
        assert!(pairs((0x41, 0x81), (0x40, 0x80), Some(0x41), Some(0x81)));
        assert!(!pairs((0x41, 0x81), (0x40, 0x80), Some(0x42), Some(0x81)), "placed over a third");
        // Nothing pairs with a pass that named no texture.
        assert!(!pairs((0, 0x80), (0, 0x80), None, None));
    }

    #[test]
    fn a_current_matching_pass_beats_a_smaller_previous_pass() {
        let render = [2640, 1104];
        let older = at(9, render, 3);
        let now = at(10, [3440, 1440], 1);
        assert_eq!(pick(&[older, now], 10, 7, render, DISPATCH), Ok(1));
        assert_eq!(pick(&[now, older], 10, 7, render, DISPATCH), Ok(0));
        let wrong_camera = other(10, render, 4);
        assert_eq!(pick(&[older, wrong_camera], 10, 7, render, DISPATCH), Ok(0));
    }

    #[test]
    fn the_last_frames_pass_only_if_its_textures_are_stable() {
        assert_eq!(pick(&[at(9, [2640, 1104], 2)], 10, 7, [2640, 1104], DISPATCH), Ok(0));
        assert!(pick(&[at(9, [2640, 1104], 1)], 10, 7, [2640, 1104], DISPATCH).is_err());
        assert!(pick(&[at(8, [2640, 1104], 9)], 10, 7, [2640, 1104], DISPATCH).is_err());
    }

    #[test]
    fn textures_are_stable_only_over_frames_that_follow_one_another() {
        // Seen again in the same frame: the run stands. In the next: one
        // more.
        assert_eq!(stable_after(1, 9, 9, true), 1);
        assert_eq!(stable_after(1, 9, 10, true), 2);
        assert_eq!(stable_after(5, 9, 10, true), 6);
        // After a frame without a sighting the run starts again, however
        // long it was: frames 5 and 9 are not two frames running.
        assert_eq!(stable_after(1, 5, 9, true), 1);
        assert_eq!(stable_after(7, 8, 10, true), 1);
        // Other textures, whenever: a new run.
        assert_eq!(stable_after(7, 9, 10, false), 1);
        assert_eq!(stable_after(7, 9, 9, false), 1);
        // The ends of the counters.
        assert_eq!(stable_after(u32::MAX, 9, 10, true), u32::MAX);
        assert_eq!(stable_after(3, u64::MAX, 0, true), 1);
        // What it guards: a pass seen in frames 5 and 9 is not taken by
        // frame 10's dispatch as the last frame's stable one; seen in 8
        // and 9, it is.
        let seen_5_then_9 = stable_after(1, 5, 9, true);
        assert!(pick(&[at(9, [2640, 1104], seen_5_then_9)], 10, 7, [2640, 1104], DISPATCH).is_err());
        let seen_8_then_9 = stable_after(1, 8, 9, true);
        assert_eq!(pick(&[at(9, [2640, 1104], seen_8_then_9)], 10, 7, [2640, 1104], DISPATCH), Ok(0));
    }

    #[test]
    fn an_older_generation_or_a_smaller_pass_is_never_taken() {
        let mut old = at(10, [2640, 1104], 9);
        old.generation = 6;
        assert!(pick(&[old], 10, 7, [2640, 1104], DISPATCH).is_err());
        let why = pick(&[at(10, [1320, 552], 9)], 10, 7, [2640, 1104], DISPATCH).unwrap_err();
        assert!(why.contains("1320x552"), "{why}");
        assert!(pick(&[], 10, 7, [2640, 1104], DISPATCH).unwrap_err().contains("not seen yet"));
    }
}
