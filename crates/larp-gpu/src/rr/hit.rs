//! The reflections' specular hit distance, for Ray Reconstruction's
//! `DLSSD.SpecularHitDistance`.
//!
//! The title's opaque temporal resolve, `CS_TemporalResolve2_Opaque_FrameStatistics`
//! ([`RESOLVE`]), reads the hit distance the spatial filters stored at each
//! reflection texel: `.x` of the RGBA16F texture in its table 1 at dword 16,
//! a signed distance in world units (Rick's capture; the fork's notes in
//! `crates/larp-shader/src/emit/by_hash/code.rs`). The title reuses that
//! memory later in the frame, so it is copied where the resolve is executed
//! ([`captured`]), into a copy of ours.
//!
//! Where a pixel's distance is depends on the reflections' resolution: its
//! texel is `pixel >> shift`, the shift 1 at the ray-tracing tiers below
//! ultra and 0 at ultra ([`super::reflections`]). The texture is copied
//! whole, and the guide pass reads `min(pixel >> shift, texels - 1)`, the
//! texels being those covering the render size at that shift and no more
//! than the copy holds ([`super::convert`]).
//!
//! Which copy a dispatch reads: the one made in the same render frame
//! ([`super::frame`]), of the same depth and motion vectors (the resolve's
//! table 0 at dwords 448 and 528 name the dispatch's textures or the pair
//! its verified G-buffer pass wrote), in the same generation
//! ([`super::generation`]: none from before a reset). Threads record the
//! resolve and the upscaler dispatch in either order, so a dispatch binds
//! one of three:
//! - **made**: the copy was recorded before the dispatch;
//! - **reserved**: it was not yet, but the last frame (or this one) had a
//!   copy of the same depth and motion vectors, so one is expected: the
//!   dispatch takes a copy of ours now, and the resolve, when it is
//!   recorded, copies into that one;
//! - none: no copy is expected, and nothing is bound (Ray Reconstruction is
//!   given no hit distance).
//!
//! Every view the guide pass reads is written when its dispatch is
//! recorded; nothing is written into a heap after that. Whether a copy was
//! written before the guide pass reads it is the card's to say, not the
//! CPU's: each copy is followed, on the resolve's list, by a marker
//! (`WriteBufferImmediate`, after the copy has completed) that writes the
//! copy's ticket and optional encoded reflection sequence into its two
//! words in [`Markers`]. The guide pass reads
//! the copy only where that word holds the ticket its dispatch was given;
//! otherwise (the copy never came, or ran after the dispatch) it takes the
//! last frame's hit distance where it has one. A reservation whose copy
//! never came is counted on the CPU ([`FAILED`]), when its frame is over.
//!
//! A copy is written by the card where its resolve runs and read where its
//! dispatch runs: each is held by both lists ([`crate::host::HostList::hold`]),
//! and by its reservation or the copies made, which last no longer than
//! their frame; a copy is reused only when nothing but the ring holds it,
//! every list that named it having been reset after it ran.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::host::{HostList, transition};

/// Opaque temporal-resolve hit-distance capture contract: descriptor table
/// `(root_slot, dwords)` for the hit distance, depth, and motion-vector SRVs,
/// and whether the hit distance texel includes camera-to-surface linear view
/// depth (`PS_TiledUpscale*` on direct full-res `route_byte == 0` adds view
/// depth before storing `±(ray_hit + view_depth)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResolveSpec {
    pub hit_view: (usize, u64),
    pub depth_view: (usize, u64),
    pub vectors_view: (usize, u64),
    pub includes_view_depth: bool,
}

/// Returns the hit-distance capture contract for an opaque reflection temporal
/// resolve shader (`71883e40620a567a` on `route_byte == 1`; `4031c6c05fa7ec48`
/// and `81c535cf85fd9fd5` on direct full-res `route_byte == 0`).
pub(crate) fn resolve_spec(hash: &str) -> Option<ResolveSpec> {
    match hash {
        "71883e40620a567a" => Some(ResolveSpec {
            hit_view: (1, 16),
            depth_view: (0, 448),
            vectors_view: (0, 528),
            includes_view_depth: false,
        }),
        "4031c6c05fa7ec48" | "81c535cf85fd9fd5" => Some(ResolveSpec {
            hit_view: (1, 40),
            depth_view: (0, 448),
            vectors_view: (0, 528),
            includes_view_depth: true,
        }),
        _ => None,
    }
}

/// The copies kept at most: frames in flight, each with a copy held by two
/// lists, and a reservation.
pub(crate) const MOST: usize = 8;
/// Our copies rest in the state the guide pass reads them in.
const REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
/// The markers rest as buffers end every submission: common.
const MARKERS_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_COMMON;

/// Since the start: copies made; copies no dispatch took; reservations whose
/// copy never came.
pub(crate) static CAPTURED: AtomicU64 = AtomicU64::new(0);
pub(crate) static UNUSED: AtomicU64 = AtomicU64::new(0);
pub(crate) static FAILED: AtomicU64 = AtomicU64::new(0);
/// Copies made into a reservation (the dispatch recorded first).
pub(crate) static FILLED: AtomicU64 = AtomicU64::new(0);

/// A copy of ours: a texture of the texels copied, and its pair of words in
/// [`Markers`].
pub(crate) struct Slot {
    pub(crate) texture: ID3D12Resource,
    pub(crate) size: [u32; 2],
    pub(crate) index: u32,
}

// SAFETY: a D3D12 resource, free-threaded.
unsafe impl Send for Slot {}
// SAFETY: as above.
unsafe impl Sync for Slot {}

/// Two words per slot. The GPU publishes the ticket and encoded sequence
/// after the copy. Zero initially, which never matches a live ticket.
pub(crate) struct Markers {
    pub(crate) buffer: ID3D12Resource,
    address: u64,
}

// SAFETY: a D3D12 resource, free-threaded.
unsafe impl Send for Markers {}
// SAFETY: as above.
unsafe impl Sync for Markers {}

/// The markers, made once.
pub(crate) fn markers() -> Result<&'static Markers, String> {
    static MADE: OnceLock<Result<Markers, String>> = OnceLock::new();
    MADE.get_or_init(|| {
        let host = crate::host::host().ok_or("no host device")?;
        let bytes = (MOST as u64 * 8).max(256);
        let buffer =
            super::convert::buffer(&host.device, bytes, D3D12_RESOURCE_FLAG_NONE, "the hit distance copies' markers")?;
        // SAFETY: a plain query of a live buffer.
        let address = unsafe { buffer.GetGPUVirtualAddress() };
        Ok(Markers { buffer, address })
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// Tickets: one for each copy expected, never 0.
static TICKETS: AtomicU32 = AtomicU32::new(1);

fn ticket() -> u32 {
    loop {
        let t = TICKETS.fetch_add(1, Relaxed);
        if t != 0 {
            return t;
        }
    }
}

/// What a copy or a dispatch is of: its frame, generation, the depth and
/// motion vectors (title addresses) and the shift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub frame: u64,
    pub generation: u64,
    pub depth: usize,
    pub vectors: usize,
    pub shift: u32,
}

impl Key {
    /// The same frame's: everything equal.
    fn pairs(&self, other: &Key) -> bool {
        self == other
    }

    /// Of the frame before `other`'s or the same, otherwise equal: a copy
    /// `other`'s dispatch may expect.
    fn leads(&self, other: &Key) -> bool {
        Key { frame: other.frame, ..*self } == *other && (self.frame == other.frame || self.frame + 1 == other.frame)
    }
}

/// A copy recorded, not yet taken, or a reservation not yet copied into:
/// its key, its copy (`S`: a [`Slot`] where it runs) and its ticket.
struct Entry<S> {
    key: Key,
    slot: S,
    ticket: u32,
    includes_view_depth: bool,
}

/// The copies made and the reservations, and the last copy's key, size, and
/// view-depth encoding: what a dispatch and a copy find of each other. Of the
/// frame now only: a copy pairs only with its own frame's dispatch.
struct Book<S> {
    made: Vec<Entry<S>>,
    reserved: Vec<Entry<S>>,
    last: Option<(Key, [u32; 2], bool)>,
}

impl<S> Book<S> {
    const fn new() -> Self {
        Book { made: Vec::new(), reserved: Vec::new(), last: None }
    }

    /// Drops what belongs to another frame or generation than `frame` and
    /// `generation`: (copies no dispatch took, reservations whose copy
    /// never came).
    fn expire(&mut self, frame: u64, generation: u64) -> (usize, usize) {
        let now = |e: &Entry<S>| e.key.frame == frame && e.key.generation == generation;
        let (made, reserved) = (self.made.len(), self.reserved.len());
        self.made.retain(now);
        self.reserved.retain(now);
        (made - self.made.len(), reserved - self.reserved.len())
    }

    /// A copy of `key`, `size`, and `includes_view_depth` is recorded: the
    /// reservation it fills, if a dispatch made one with the same encoding,
    /// else `None` (the caller makes it a copy of its own and [`Book::made`] it).
    fn fill(
        &mut self,
        key: &Key,
        size: [u32; 2],
        includes_view_depth: bool,
        size_of: impl Fn(&S) -> [u32; 2],
    ) -> Option<Entry<S>> {
        self.last = Some((*key, size, includes_view_depth));
        let at = self
            .reserved
            .iter()
            .position(|r| r.key.pairs(key) && r.includes_view_depth == includes_view_depth && size_of(&r.slot) == size)?;
        Some(self.reserved.swap_remove(at))
    }

    /// A copy made for no reservation: kept for its frame's dispatch, in
    /// place of an earlier one of the same key (returned: unused).
    fn made(&mut self, entry: Entry<S>) -> Option<Entry<S>> {
        let old = self.made.iter().position(|m| m.key.pairs(&entry.key)).map(|at| self.made.swap_remove(at));
        self.made.push(entry);
        old
    }

    /// The copy a dispatch of `key` takes, if it was made.
    fn take(&mut self, key: &Key) -> Option<Entry<S>> {
        let at = self.made.iter().position(|m| m.key.pairs(key))?;
        Some(self.made.swap_remove(at))
    }

    /// Prefer a recorded copy under the dispatch's own names. The only
    /// alternative is the whole pair verified by `gbuffer::for_dispatch`.
    /// If recording the dispatch first, reserve under the names the last
    /// resolve actually used. Never hedge by reserving both or replacing
    /// a pending dispatch's ticket. Selection and binding share one lock.
    fn dispatch_key(&self, named: Key, [depth, vectors]: [usize; 2]) -> Result<Key, String> {
        let original = Key { depth, vectors, ..named };
        let made = |key| self.made.iter().any(|m| m.key == key);
        if made(named) {
            return Ok(named);
        }
        if original != named && made(original) {
            return Ok(original);
        }
        if self.reserved.iter().any(|r| r.key == named || r.key == original) {
            return Err("a dispatch is already waiting for this hit distance copy".to_owned());
        }
        if self.last.is_some_and(|(last, _, _)| last.leads(&original)) {
            Ok(original)
        } else {
            // `expected` still checks the named pair and explains a mismatch.
            Ok(named)
        }
    }

    /// Whether a dispatch of `key` may expect a copy, of what size and
    /// view-depth encoding: the last copy was of this frame or the last, with
    /// the same depth, motion vectors, shift and generation.
    fn expected(&self, key: &Key) -> Result<([u32; 2], bool), String> {
        match self.last {
            Some((last, size, includes_view_depth)) if last.leads(key) => Ok((size, includes_view_depth)),
            Some((last, _, _)) if last.generation == key.generation && last.frame + 1 >= key.frame => Err(format!(
                "the resolve's depth, motion vectors or shift ({:#x}, {:#x}, {}) are not the dispatch's ({:#x}, \
                 {:#x}, {})",
                last.depth, last.vectors, last.shift, key.depth, key.vectors, key.shift
            )),
            _ => Err("the reflections' resolve did not run in this frame or the last".to_owned()),
        }
    }

    /// A dispatch of `key` waits for its copy in `slot`, with `ticket` (in
    /// place of an earlier reservation of the same key: returned, failed).
    fn reserve(&mut self, entry: Entry<S>) -> Option<Entry<S>> {
        let old = self.reserved.iter().position(|r| r.key.pairs(&entry.key)).map(|at| self.reserved.swap_remove(at));
        self.reserved.push(entry);
        old
    }

    /// Everything dropped ([`forget`]): (copies made, reservations).
    fn clear(&mut self) -> (usize, usize) {
        let counts = (self.made.len(), self.reserved.len());
        self.made.clear();
        self.reserved.clear();
        self.last = None;
        counts
    }
}

struct State {
    /// Our copies, each reused when nothing else holds it.
    ring: Vec<Arc<Slot>>,
    book: Book<Arc<Slot>>,
}

static STATE: Mutex<State> = Mutex::new(State { ring: Vec::new(), book: Book::new() });

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Counts and says what [`Book::expire`] dropped.
fn expired(dropped: (usize, usize)) {
    let (unused, failed) = dropped;
    UNUSED.fetch_add(unused as u64, Relaxed);
    if failed > 0 {
        FAILED.fetch_add(failed as u64, Relaxed);
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Relaxed) < 3 {
            tracing::info!(
                failed = FAILED.load(Relaxed),
                "Ray Reconstruction: a dispatch waited for its frame's hit distance copy, which never came; its guide \
                 pass took the last frame's hit distance (said 3 times at most; counted)"
            );
        }
    }
}

/// Drops the copies made and the reservations ([`super::invalidate`]); the
/// ring's textures stay, for the sizes they are.
pub(crate) fn forget() {
    let (made, reserved) = state().book.clear();
    UNUSED.fetch_add(made as u64, Relaxed);
    FAILED.fetch_add(reserved as u64, Relaxed);
}

/// Drops idle hit-distance copies from the ring when Ray Reconstruction is
/// disabled or switched away from. Any command list already recorded retains
/// its own `Arc<Slot>` clone via `list.hold` until GPU completion.
pub(crate) fn release() {
    let (made, reserved, old) = {
        let mut s = state();
        let (made, reserved) = s.book.clear();
        let old = std::mem::take(&mut s.ring);
        (made, reserved, old)
    };
    UNUSED.fetch_add(made as u64, Relaxed);
    FAILED.fetch_add(reserved as u64, Relaxed);
    drop(old);
}

/// A copy of `size` that nothing but the ring holds, or a new one if the
/// ring has room; the ring's copies of other sizes go once idle.
fn slot(s: &mut State, size: [u32; 2]) -> Result<Arc<Slot>, String> {
    s.ring.retain(|slot| slot.size == size || Arc::strong_count(slot) > 1);
    if let Some(idle) = s.ring.iter().find(|slot| slot.size == size && Arc::strong_count(slot) == 1) {
        return Ok(idle.clone());
    }
    if s.ring.len() >= MOST {
        return Err(format!("all {MOST} hit distance copies are still in use"));
    }
    let index = (0..MOST as u32).find(|i| s.ring.iter().all(|slot| slot.index != *i)).ok_or("no marker word is free")?;
    let host = crate::host::host().ok_or("no host device")?;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size[0]),
        Height: size[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    let texture = super::convert::texture(&host.device, &desc, REST, "a hit distance copy")?;
    let made = Arc::new(Slot { texture, size, index });
    s.ring.push(made.clone());
    Ok(made)
}

/// The resolve was executed on `list` (`crate::draw`), its hit distance
/// texture `hit`, depth `depth` and motion vectors `vectors` (title
/// addresses): the texture is copied whole, into the copy a dispatch of
/// this frame reserved or into one of the ring's, and the copy's ticket is
/// written into its marker once the copy has completed. Whole, so that
/// nothing is assumed of where in it the traced texels lie: the guide pass
/// reads the texel `pixel >> shift`, within the render size's texels and
/// the copy's size ([`super::convert`]), at either allocation (the texture
/// of the screen's size with the half-resolution reflections in its
/// top-left quarter, as Frontier reads it, or one of their own size).
pub(crate) fn captured(
    list: &HostList,
    hit: usize,
    depth: usize,
    vectors: usize,
    includes_view_depth: bool,
) {
    if super::mode() != super::Mode::On {
        return;
    }
    let frame = super::frame();
    let generation = super::generation();
    if frame == 0 || hit == 0 || depth == 0 || vectors == 0 {
        return;
    }
    let _zone = larp_tracy::zone!("ray reconstruction: copy the hit distance");
    let shift = match super::reflections() {
        Ok((_, shift)) => shift,
        Err(why) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::info!("Ray Reconstruction: the hit distance is not copied: {why} (said once)");
            }
            return;
        }
    };
    let sequence = super::sequence(shift);
    let markers = match markers() {
        Ok(markers) => markers,
        Err(why) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!("Ray Reconstruction: the hit distance is not copied: {why} (said once)");
            }
            return;
        }
    };
    let this = hit as crate::object::This;
    let Some(texture) = crate::resource::host_resource(this) else { return };
    // SAFETY: a plain query of a live texture.
    let desc = unsafe { texture.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || desc.Format != DXGI_FORMAT_R16G16B16A16_FLOAT
        || desc.DepthOrArraySize != 1
        || desc.SampleDesc.Count != 1
    {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                format = desc.Format.0,
                dimension = desc.Dimension.0,
                "Ray Reconstruction: the resolve's hit distance view is not the RGBA16F texture expected; not copied \
                 (said once)"
            );
        }
        return;
    }
    let Ok(width) = u32::try_from(desc.Width) else { return };
    let size = [width, desc.Height];
    let key = Key { frame, generation, depth, vectors, shift };
    let (slot, ticket, reserved, new_shift) = {
        let mut s = state();
        if frame != super::frame() || generation != super::generation() {
            return;
        }
        expired(s.book.expire(key.frame, key.generation));
        let new_shift = s.book.last.is_none_or(|(last, _, prev_vd)| {
            last.shift != shift || last.generation != key.generation || prev_vd != includes_view_depth
        });
        match s.book.fill(&key, size, includes_view_depth, |slot| slot.size) {
            Some(reservation) => (reservation.slot, reservation.ticket, true, new_shift),
            None => match slot(&mut s, size) {
                Ok(slot) => {
                    let ticket = ticket();
                    if s.book.made(Entry { key, slot: slot.clone(), ticket, includes_view_depth }).is_some() {
                        UNUSED.fetch_add(1, Relaxed);
                    }
                    (slot, ticket, false, new_shift)
                }
                Err(why) => {
                    drop(s);
                    static SAID: AtomicU64 = AtomicU64::new(0);
                    if SAID.fetch_add(1, Relaxed) < 3 {
                        tracing::warn!(
                            "Ray Reconstruction: the hit distance is not copied this frame: {why} (said 3 times at most)"
                        );
                    }
                    return;
                }
            },
        }
    };
    const COPY_SOURCE: u32 = 0x800;
    crate::list::uses(list, this, COPY_SOURCE);
    // Publish the capture's sequence alongside its full 32-bit ticket.
    // The dispatch may have been recorded first. Never rewrite its heap.
    let address = markers.address + 8 * u64::from(slot.index);
    let words = [
        D3D12_WRITEBUFFERIMMEDIATE_PARAMETER { Dest: address, Value: ticket },
        D3D12_WRITEBUFFERIMMEDIATE_PARAMETER { Dest: address + 4, Value: sequence },
    ];
    let modes = [D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT; 2];
    // SAFETY: an open host list; the title's texture in the layout its
    // resolve reads it in, which a copy may read too (`crate::barriers`:
    // a shader-read layout has COPY_SOURCE access); our copy, at rest in
    // REST in every list, moved to COPY_DEST and back here; the markers,
    // common at every list's start and end, moved to COPY_DEST for their
    // word (written once every command before it has completed: the copy).
    // All live through the list's run: the slot is held below, the markers
    // for the run, the title's texture by the list's use of it. The
    // locations borrow without a reference (`transmute_copy` into the
    // `ManuallyDrop`).
    unsafe {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&slot.texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let source_at = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        list.list.ResourceBarrier(&[
            transition(&slot.texture, REST, D3D12_RESOURCE_STATE_COPY_DEST),
            transition(&markers.buffer, MARKERS_REST, D3D12_RESOURCE_STATE_COPY_DEST),
        ]);
        list.list.CopyTextureRegion(&to, 0, 0, 0, &source_at, None);
        list.list.ResourceBarrier(&[transition(&slot.texture, D3D12_RESOURCE_STATE_COPY_DEST, REST)]);
        list.list7.WriteBufferImmediate(2, words.as_ptr(), Some(modes.as_ptr()));
        list.list.ResourceBarrier(&[transition(&markers.buffer, D3D12_RESOURCE_STATE_COPY_DEST, MARKERS_REST)]);
    }
    list.hold(Box::new(slot));
    let count = CAPTURED.fetch_add(1, Relaxed) + 1;
    if reserved {
        FILLED.fetch_add(1, Relaxed);
    }
    if new_shift {
        tracing::info!(
            hit_texture = format_args!("{}x{}", size[0], size[1]),
            shift,
            includes_view_depth,
            generation = key.generation,
            count,
            "Ray Reconstruction: the reflections' hit distance copied at their resolve"
        );
    }
}

/// The copy a dispatch's guide pass reads, and the ticket its marker holds
/// once the copy is written: held by the dispatch's list.
pub(crate) struct Bound {
    pub(crate) slot: Arc<Slot>,
    pub(crate) ticket: u32,
    pub(crate) includes_view_depth: bool,
}

/// Match the title's allocation and the guide shader, including a partial
/// last row or column. reflection_shift accepts only 0 and 1.
fn extent(render: [u32; 2], shift: u32) -> [u32; 2] {
    render.map(|s| s.div_ceil(1_u32 << shift))
}

fn holds(size: [u32; 2], render: [u32; 2], shift: u32) -> bool {
    let needed = extent(render, shift);
    size[0] >= needed[0] && size[1] >= needed[1]
}

fn too_small(size: [u32; 2], render: [u32; 2], shift: u32) -> String {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        let [width, height] = extent(render, shift);
        tracing::warn!(
            copied = format_args!("{}x{}", size[0], size[1]),
            needed = format_args!("{width}x{height}"),
            shift,
            "Ray Reconstruction: the reflections' hit distance texture holds fewer texels than the render size needs \
             at this shift; not used (said once)"
        );
    }
    "the hit distance copy holds fewer texels than the render size needs".to_owned()
}

/// The dispatch of `render` keyed by depth and motion vectors in `frame` and
/// `generation` binds its hit distance at `shift`: the copy if it is made,
/// else a reservation if one is expected ([`Book::expected`]). Err: why no
/// hit distance is bound.
pub(super) fn bind(
    frame: u64,
    generation: u64,
    [depth, vectors]: [usize; 2],
    seen: &super::gbuffer::Seen,
    render: [u32; 2],
    shift: u32,
) -> Result<(Bound, String), String> {
    markers()?;
    let named = Key { frame, generation, depth, vectors, shift };
    let mut s = state();
    if frame != super::frame() || generation != super::generation() {
        return Err("frame changed before hit binding".to_owned());
    }
    expired(s.book.expire(frame, generation));
    let key = s.book.dispatch_key(named, seen.identity())?;
    let via = if key == named { "" } else { ", verified G-buffer aliases" };
    if let Some(made) = s.book.take(&key) {
        drop(s);
        if !holds(made.slot.size, render, shift) {
            UNUSED.fetch_add(1, Relaxed);
            return Err(too_small(made.slot.size, render, shift));
        }
        super::HIT_NOW.fetch_add(1, Relaxed);
        let vd = if made.includes_view_depth { ", view-depth adjusted" } else { "" };
        return Ok((
            Bound { slot: made.slot, ticket: made.ticket, includes_view_depth: made.includes_view_depth },
            format!("bound (shift {shift}, copied before the dispatch{vd}{via})"),
        ));
    }
    let (size, includes_view_depth) = s.book.expected(&key)?;
    if !holds(size, render, shift) {
        return Err(too_small(size, render, shift));
    }
    let slot = slot(&mut s, size)?;
    let ticket = ticket();
    if s.book.reserve(Entry { key, slot: slot.clone(), ticket, includes_view_depth }).is_some() {
        FAILED.fetch_add(1, Relaxed);
    }
    super::HIT_RESERVED.fetch_add(1, Relaxed);
    let vd = if includes_view_depth { ", view-depth adjusted" } else { "" };
    Ok((
        Bound { slot, ticket, includes_view_depth },
        format!("bound (shift {shift}, reserved: copied after the dispatch is recorded{vd}{via})"),
    ))
}

#[cfg(test)]
mod tests {
    use super::{Book, Entry, Key};

    fn key(frame: u64) -> Key {
        Key { frame, generation: 3, depth: 0x10, vectors: 0x20, shift: 1 }
    }

    fn entry(frame: u64, slot: u32) -> Entry<u32> {
        Entry { key: key(frame), slot, ticket: slot + 100, includes_view_depth: false }
    }

    const SIZE: [u32; 2] = [1720, 720];

    const ORIGINAL: [usize; 2] = [0x10, 0x20];

    fn named(frame: u64) -> Key {
        Key { depth: 0x11, vectors: 0x21, ..key(frame) }
    }

    #[test]
    fn recorded_hits_prefer_exact_names_then_the_verified_pair() {
        let mut book = Book::<u32>::new();
        assert!(book.made(entry(5, 1)).is_none());
        assert!(book.made(Entry { key: named(5), ..entry(5, 2) }).is_none());
        let exact = book.dispatch_key(named(5), ORIGINAL).unwrap();
        assert_eq!(exact, named(5));
        assert_eq!(book.take(&exact).unwrap().ticket, 102);
        for placed in [Key { depth: 0x11, ..key(5) }, Key { vectors: 0x21, ..key(5) }] {
            assert_eq!(book.dispatch_key(placed, ORIGINAL), Ok(key(5)));
        }
        let placed = book.dispatch_key(named(5), ORIGINAL).unwrap();
        assert_eq!(placed, key(5));
        assert_eq!(book.take(&placed).unwrap().ticket, 101);
        assert!(book.made.is_empty());
    }

    #[test]
    fn neither_half_a_pair_nor_another_view_or_generation_can_supply_a_hit() {
        for other in [
            Key { depth: named(5).depth, ..key(5) },
            Key { vectors: named(5).vectors, ..key(5) },
            Key { vectors: 0x44, ..key(5) },
            Key { generation: 2, ..key(5) },
            Key { shift: 0, ..key(5) },
            key(3),
        ] {
            let mut book = Book::<u32>::new();
            book.last = Some((other, SIZE, false));
            assert!(book.made(Entry { key: other, ..entry(5, 1) }).is_none());
            let selected = book.dispatch_key(named(5), ORIGINAL).unwrap();
            assert!(book.take(&selected).is_none());
            assert!(book.expected(&selected).is_err());
            assert_eq!(book.made.len(), 1);
        }
    }

    #[test]
    fn an_early_dispatch_reserves_once_under_the_last_resolves_pair() {
        for (last, wanted, wrong) in [(key(4), key(5), named(5)), (named(4), named(5), key(5))] {
            let mut book = Book::<u32>::new();
            book.last = Some((last, SIZE, false));
            let selected = book.dispatch_key(named(5), ORIGINAL).unwrap();
            assert_eq!(selected, wanted);
            assert_eq!(book.expected(&selected), Ok((SIZE, false)));
            assert!(book.reserve(Entry { key: selected, ..entry(5, 2) }).is_none());
            assert!(book.dispatch_key(named(5), ORIGINAL).is_err(), "a retry would replace its ticket");
            assert!(book.dispatch_key(wanted, ORIGINAL).is_err());
            assert!(book.fill(&wrong, SIZE, false, |_| SIZE).is_none());
            assert!(book.fill(&wanted, [860, 360], false, |_| SIZE).is_none());
            assert!(book.fill(&wanted, SIZE, true, |_| SIZE).is_none(), "encoding mismatch");
            let filled = book.fill(&wanted, SIZE, false, |_| SIZE).unwrap();
            assert_eq!((filled.slot, filled.ticket), (2, 102));
            assert!(book.reserved.is_empty());
        }
    }

    #[test]
    fn a_copy_pairs_only_with_its_own_frames_dispatch() {
        assert!(key(5).pairs(&key(5)));
        assert!(!key(4).pairs(&key(5)));
        assert!(!Key { shift: 0, ..key(5) }.pairs(&key(5)), "a copy at another shift");
        assert!(!Key { generation: 2, ..key(5) }.pairs(&key(5)), "a copy from before a reset");
        assert!(!Key { depth: 0x11, ..key(5) }.pairs(&key(5)), "another viewport's resolve");
    }

    #[test]
    fn a_dispatch_waits_only_where_the_last_frame_or_its_own_had_a_copy() {
        assert!(key(4).leads(&key(5)));
        assert!(key(5).leads(&key(5)));
        assert!(!key(3).leads(&key(5)), "two frames without a resolve");
        assert!(!Key { generation: 2, ..key(4) }.leads(&key(5)));
        assert!(!Key { vectors: 0x21, ..key(4) }.leads(&key(5)));
    }

    #[test]
    fn a_copy_made_before_its_dispatch_is_taken_by_it_and_by_nothing_later() {
        let mut book = Book::<u32>::new();
        assert!(book.fill(&key(5), SIZE, false, |_| SIZE).is_none(), "no reservation");
        assert!(book.made(entry(5, 1)).is_none());
        assert!(book.take(&key(6)).is_none(), "the next frame's dispatch");
        let taken = book.take(&key(5)).expect("its own frame's");
        assert_eq!((taken.slot, taken.ticket), (1, 101));
        assert!(book.take(&key(5)).is_none(), "taken once");
    }

    #[test]
    fn a_reservation_is_filled_by_its_frames_copy_of_its_size_only() {
        let mut book = Book::<u32>::new();
        book.last = Some((key(4), SIZE, true));
        assert_eq!(book.expected(&key(5)), Ok((SIZE, true)), "the last frame had a copy");
        assert!(book.reserve(Entry { includes_view_depth: true, ..entry(5, 2) }).is_none());
        assert!(book.fill(&key(5), [860, 360], true, |_| SIZE).is_none(), "a copy of another size");
        assert!(book.fill(&key(5), SIZE, false, |_| SIZE).is_none(), "a copy with another view-depth encoding");
        let filled = book.fill(&key(5), SIZE, true, |_| SIZE).expect("its copy");
        assert_eq!((filled.slot, filled.ticket, filled.includes_view_depth), (2, 102, true));
        assert!(book.reserved.is_empty());
    }

    #[test]
    fn what_a_frame_left_unpaired_expires_with_it_and_is_counted() {
        let mut book = Book::<u32>::new();
        assert!(book.made(entry(5, 1)).is_none());
        assert!(book.reserve(entry(5, 2)).is_none());
        assert_eq!(book.expire(5, 3), (0, 0), "still frame 5");
        assert_eq!(book.expire(6, 3), (1, 1), "a copy no dispatch took, a reservation no copy filled");
        assert!(book.made.is_empty() && book.reserved.is_empty());
        // A reset drops them too, whatever the frame.
        assert!(book.made(entry(6, 3)).is_none());
        assert_eq!(book.expire(6, 4), (1, 0));
    }

    #[test]
    fn a_second_copy_or_reservation_of_one_key_replaces_the_first() {
        let mut book = Book::<u32>::new();
        assert!(book.made(entry(5, 1)).is_none());
        assert_eq!(book.made(entry(5, 2)).map(|e| e.slot), Some(1));
        assert!(book.reserve(entry(5, 3)).is_none());
        assert_eq!(book.reserve(entry(5, 4)).map(|e| e.slot), Some(3));
        assert_eq!((book.made.len(), book.reserved.len()), (1, 1));
    }

    #[test]
    fn no_copy_is_expected_after_a_frame_without_one_or_from_another_resolve() {
        let mut book = Book::<u32>::new();
        assert!(book.expected(&key(5)).is_err(), "none yet");
        book.last = Some((key(3), SIZE, false));
        assert!(book.expected(&key(5)).unwrap_err().contains("did not run"));
        book.last = Some((Key { depth: 0x11, ..key(4) }, SIZE, false));
        assert!(book.expected(&key(5)).unwrap_err().contains("are not the dispatch's"));
        book.last = Some((key(5), SIZE, true));
        assert_eq!(book.expected(&key(5)), Ok((SIZE, true)));
    }

    #[test]
    fn resolve_spec_covers_both_upscaled_and_direct_opaque_resolves() {
        let upscaled = super::resolve_spec("71883e40620a567a").unwrap();
        assert_eq!(upscaled.hit_view, (1, 16));
        assert_eq!(upscaled.depth_view, (0, 448));
        assert_eq!(upscaled.vectors_view, (0, 528));
        assert!(!upscaled.includes_view_depth);

        for direct_hash in ["4031c6c05fa7ec48", "81c535cf85fd9fd5"] {
            let direct = super::resolve_spec(direct_hash).unwrap();
            assert_eq!(direct.hit_view, (1, 40), "{direct_hash}");
            assert_eq!(direct.depth_view, (0, 448), "{direct_hash}");
            assert_eq!(direct.vectors_view, (0, 528), "{direct_hash}");
            assert!(direct.includes_view_depth, "{direct_hash}");
        }
        assert!(super::resolve_spec("34992f2b65a789a5").is_none());
    }

    #[test]
    fn a_copy_holds_the_render_sizes_texels_at_its_shift() {
        assert!(super::holds([1720, 720], [3440, 1440], 1));
        assert!(super::holds([3440, 1440], [3440, 1440], 1), "a screen-size texture at half resolution");
        assert!(!super::holds([1720, 720], [3440, 1440], 0), "half the texels at full resolution");
        assert!(super::holds([1721, 721], [3441, 1441], 1));
        assert!(!super::holds([1720, 721], [3441, 1441], 1), "missing last column");
        assert!(!super::holds([1721, 720], [3441, 1441], 1), "missing last row");
        assert_eq!(super::extent([3441, 1441], 0), [3441, 1441]);
        assert_eq!(super::extent([1, 1], 1), [1, 1]);
    }
}
