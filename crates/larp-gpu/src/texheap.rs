//! Host textures for the textures the title places, cut from heaps that
//! stay.
//!
//! A committed texture is an allocation of the graphics kernel's on
//! Microsoft's runtime, and the title places textures by the thousand a
//! second while it streams: a capture of a drive had 171,774 of them in
//! 150 s at 0.31 ms each on the title's render thread, 72% of the time of
//! its long frames. A texture placed in a heap that
//! is there already asks the kernel for nothing.
//!
//! The heaps and their pieces are D3D12 Memory Allocator's (`d3d12ma/`,
//! built by `build.rs`), behind the functions here: heaps of [`BLOCK`]
//! bytes in two pools of the layer's, by what they may hold
//! (`d3d12ma/shim.cpp` has why the pools are the layer's and their heaps of
//! one size), and a piece taken back when the host destroys the texture
//! placed in it (the piece is the texture's private data).
//!
//! Whether a heap may be made for a texture is the budget's word
//! (`crate::cardmem::may_grow`): while the card's use with one more heap is
//! at or under the target, it may; from there a texture takes free space of
//! the heaps there are, which `crate::mips` holds free by dropping kept
//! textures. A texture that finds no room there has a heap made all the
//! same, counted: it is one the title shows. A texture larger than a heap
//! has a heap of its own, counted.
//!
//! A texture that takes 128 KiB or less at the default 64 KiB is placed
//! on 4 KiB instead (or with D3D12 Tight Alignment where supported) when
//! the host allows it and it takes less: the title streams tens of thousands of
//! textures smaller than 64 KiB, and at the default each takes that. They
//! have heaps of their own, so that their coming and going leaves the
//! larger textures' heaps whole spaces.
//! Counted with the budget's line (`crate::cardmem`).
//!
//! The layer lets a texture go only once the submissions that name
//! it have finished, so a piece is not taken again while the card may use
//! it. A piece holds what the texture before it held: the levels a
//! placement shows are uploaded before they are read
//! (`crate::texevents`).

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::{
    D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT, D3D12_FEATURE, D3D12_RESOURCE_ALLOCATION_INFO, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_FLAGS, D3D12_RESOURCE_STATES,
    D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT, D3D12_TEXTURE_LAYOUT_UNKNOWN, ID3D12Device, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter, IDXGIFactory4};
use windows::core::{HRESULT, Interface};

unsafe extern "C" {
    fn larp_d3d12ma_create(device: *mut c_void, adapter: *mut c_void, block: u64, heaps: *mut *mut c_void) -> HRESULT;
    fn larp_d3d12ma_place(
        heaps: *mut c_void,
        device: *mut c_void,
        desc: *const D3D12_RESOURCE_DESC,
        size: u64,
        alignment: u64,
        target: i32,
        on_small: i32,
        state: i32,
        grow: i32,
        texture: *mut *mut c_void,
        how: *mut u32,
    ) -> HRESULT;
    fn larp_d3d12ma_bytes(heaps: *mut c_void, all: *mut u64, taken: *mut u64);
    fn larp_d3d12ma_blocks(heaps: *mut c_void, count: *mut u64, bytes: *mut u64);
}

/// D3D12 Tight Alignment (`D3D12_FEATURE_D3D12_TIGHT_ALIGNMENT` /
/// `D3D12_RESOURCE_FLAG_USE_TIGHT_ALIGNMENT`, Agility SDK 1.618.1+).
/// Kept on the Rust side where `D3D12_FEATURE` and `D3D12_RESOURCE_FLAGS` are
/// transparent `i32` wrappers, avoiding C++17 unscoped-enum UB on older headers.
const FEATURE_D3D12_TIGHT_ALIGNMENT: D3D12_FEATURE = D3D12_FEATURE(54);
const RESOURCE_FLAG_USE_TIGHT_ALIGNMENT: D3D12_RESOURCE_FLAGS = D3D12_RESOURCE_FLAGS(0x400);

const SMALL_MOST: u64 = 128 << 10;
const SMALL_POOL_MAX_BYTES: u64 = 1 << 20;
const DEFAULT_ALIGN: u64 = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64;
const SMALL_ALIGN: u64 = D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT as u64;

/// Whether `LARP_TIGHT_ALIGNMENT` allows probing D3D12 Tight Alignment.
/// Defaults to enabled (`true`); explicit `0`, `off`, `false`, or `no`
/// (case-insensitive, trimmed) disables it.
fn tight_alignment_allowed(value: Option<&str>) -> bool {
    let Some(v) = value else {
        return true;
    };
    let trimmed = v.trim();
    !(trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no"))
}

fn probe_tight_alignment(device: &ID3D12Device, allow_tight: bool) -> bool {
    if !allow_tight {
        return false;
    }
    let mut support_tier: u32 = 0;
    // SAFETY: `D3D12_FEATURE_DATA_TIGHT_ALIGNMENT` is a single `u32` tier field
    // (`SupportTier >= 1` for Tier 1+) queried via `D3D12_FEATURE(54)`.
    let ok = unsafe {
        device.CheckFeatureSupport(
            FEATURE_D3D12_TIGHT_ALIGNMENT,
            (&raw mut support_tier).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    }
    .is_ok();
    ok && support_tier >= 1
}

fn is_target(desc: &D3D12_RESOURCE_DESC) -> bool {
    (desc.Flags.0 & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0 | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0)) != 0
}

fn eligible_4k(desc: &D3D12_RESOURCE_DESC, whole: &D3D12_RESOURCE_ALLOCATION_INFO) -> bool {
    let forbidden = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0
        | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0
        | D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER.0
        | RESOURCE_FLAG_USE_TIGHT_ALIGNMENT.0;
    whole.SizeInBytes <= SMALL_MOST
        && desc.Alignment == 0
        && desc.SampleDesc.Count == 1
        && desc.Layout == D3D12_TEXTURE_LAYOUT_UNKNOWN
        && desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER
        && (desc.Flags.0 & forbidden) == 0
}

fn eligible_tight(desc: &D3D12_RESOURCE_DESC) -> bool {
    let forbidden = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0
        | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0
        | D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER.0
        | RESOURCE_FLAG_USE_TIGHT_ALIGNMENT.0;
    desc.Alignment == 0
        && desc.SampleDesc.Count == 1
        && desc.Layout == D3D12_TEXTURE_LAYOUT_UNKNOWN
        && desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER
        && (desc.Flags.0 & forbidden) == 0
}

/// Evaluates 4 KiB small placement and (when `tight_enabled`) D3D12 Tight
/// Alignment against `whole`, returning the smallest valid candidate that
/// strictly improves on `whole` along with whether it belongs in pool `[2]`.
fn choose_smaller_placement(
    asked: &D3D12_RESOURCE_DESC,
    whole: D3D12_RESOURCE_ALLOCATION_INFO,
    tight_enabled: bool,
    block: u64,
    mut query: impl FnMut(&D3D12_RESOURCE_DESC) -> D3D12_RESOURCE_ALLOCATION_INFO,
) -> Option<(D3D12_RESOURCE_DESC, D3D12_RESOURCE_ALLOCATION_INFO, bool)> {
    let mut best_desc = *asked;
    let mut best_info = whole;
    let mut smaller = false;

    if eligible_4k(asked, &whole) {
        let mut cand = *asked;
        cand.Alignment = SMALL_ALIGN;
        let on = query(&cand);
        if on.SizeInBytes != u64::MAX
            && on.SizeInBytes > 0
            && (on.SizeInBytes % 4) == 0
            && on.Alignment == SMALL_ALIGN
            && on.SizeInBytes < best_info.SizeInBytes
        {
            best_desc = cand;
            best_info = on;
            smaller = true;
        }
    }

    if tight_enabled && eligible_tight(asked) {
        let mut cand = *asked;
        cand.Alignment = 0;
        cand.Flags = D3D12_RESOURCE_FLAGS(asked.Flags.0 | RESOURCE_FLAG_USE_TIGHT_ALIGNMENT.0);
        let tight = query(&cand);
        if tight.SizeInBytes != u64::MAX
            && tight.SizeInBytes > 0
            && tight.SizeInBytes <= block
            && (tight.SizeInBytes % 4) == 0
            && tight.Alignment > 0
            && tight.Alignment.is_power_of_two()
            && tight.Alignment <= DEFAULT_ALIGN
            && tight.SizeInBytes < best_info.SizeInBytes
        {
            best_desc = cand;
            best_info = tight;
            smaller = true;
        }
    }

    if smaller {
        let use_small_pool = best_info.Alignment < DEFAULT_ALIGN && best_info.SizeInBytes <= SMALL_POOL_MAX_BYTES;
        Some((best_desc, best_info, use_small_pool))
    } else {
        None
    }
}

/// The size of a heap of the pools': textures of up to this are cut from
/// such heaps (the allocator's own default size for its heaps).
pub(crate) const BLOCK: u64 = 64 << 20;

/// The allocator and its pools (the shim's `Heaps`), kept for the run.
struct Allocator {
    heaps: *mut c_void,
    tight_alignment: bool,
}
// SAFETY: D3D12 Memory Allocator's allocator is made for use from any
// thread (its own locks).
unsafe impl Send for Allocator {}
// SAFETY: as above.
unsafe impl Sync for Allocator {}

static ALLOCATOR: OnceLock<Option<Allocator>> = OnceLock::new();

fn allocator(host: &crate::host::Host) -> Option<&'static Allocator> {
    ALLOCATOR
        .get_or_init(|| {
            let allow_tight = tight_alignment_allowed(std::env::var("LARP_TIGHT_ALIGNMENT").ok().as_deref());
            let tight_alignment = probe_tight_alignment(&host.device, allow_tight);
            // SAFETY: plain queries and object creation; the allocator
            // holds the device and the adapter it is given.
            let made = unsafe {
                (|| -> windows::core::Result<Allocator> {
                    let adapter: IDXGIAdapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))?
                        .EnumAdapterByLuid(host.device.GetAdapterLuid())?;
                    let mut heaps = std::ptr::null_mut();
                    larp_d3d12ma_create(host.device.as_raw(), adapter.as_raw(), BLOCK, &mut heaps).ok()?;
                    Ok(Allocator { heaps, tight_alignment })
                })()
            };
            match made {
                Ok(allocator) => {
                    tracing::info!(
                        tight_alignment = allocator.tight_alignment,
                        "placed textures: host textures cut from D3D12 Memory Allocator's heaps of {} MB in the \
                         layer's pools, a heap made while the card's budget allows (LARP_TIGHT_ALIGNMENT=0 to disable tight alignment)",
                        BLOCK >> 20
                    );
                    Some(allocator)
                }
                Err(e) => {
                    tracing::error!(error = %e, "placed textures: no allocator for their host textures: none is made");
                    None
                }
            }
        })
        .as_ref()
}

/// A host texture of `desc` (the host's layout) in `state`, placed in a
/// piece of a heap of the allocator's (module comment: whether one may be
/// made for it). `None`, said once, if the allocator or the host refuses
/// it.
#[track_caller]
pub(crate) fn texture(
    host: &crate::host::Host,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    let allocator = allocator(host)?;
    // SAFETY: `desc` is a whole description the caller holds.
    let asked = unsafe { *desc };
    let target = is_target(&asked);
    // SAFETY: plain device query for a single resource description.
    let whole = unsafe { host.device.GetResourceAllocationInfo(0, &[asked]) };
    let mut texture = std::ptr::null_mut();
    let (mut bytes, mut how, mut saved) = (0u64, 0u32, 0u64);
    let grow = crate::cardmem::may_grow(BLOCK);
    let made = if whole.SizeInBytes == u64::MAX {
        windows::Win32::Foundation::E_INVALIDARG
    } else {
        let mut placed = None;
        if let Some((cand, info, use_small_pool)) =
            choose_smaller_placement(&asked, whole, allocator.tight_alignment, BLOCK, |c| {
                // SAFETY: plain device query for a single candidate description.
                unsafe { host.device.GetResourceAllocationInfo(0, &[*c]) }
            })
        {
            bytes = info.SizeInBytes;
            // SAFETY: the allocator and device are live; `cand` is valid for
            // the call; out pointers are ours.
            let hr = unsafe {
                larp_d3d12ma_place(
                    allocator.heaps,
                    host.device.as_raw(),
                    &cand,
                    info.SizeInBytes,
                    info.Alignment,
                    target.into(),
                    use_small_pool.into(),
                    state.0,
                    grow.into(),
                    &mut texture,
                    &mut how,
                )
            };
            if hr.is_ok() && !texture.is_null() {
                how += 4;
                saved = whole.SizeInBytes - info.SizeInBytes;
                placed = Some(hr);
            }
        }
        if let Some(hr) = placed {
            hr
        } else {
            bytes = whole.SizeInBytes;
            // SAFETY: fallback to the original description and `whole` allocation info.
            unsafe {
                larp_d3d12ma_place(
                    allocator.heaps,
                    host.device.as_raw(),
                    &asked,
                    whole.SizeInBytes,
                    whole.Alignment,
                    target.into(),
                    0,
                    state.0,
                    grow.into(),
                    &mut texture,
                    &mut how,
                )
            }
        }
    };
    if made.is_err() || texture.is_null() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::error!(
                error = %windows::core::Error::from(made),
                bytes,
                "placed textures: a host texture could not be placed in a heap: none is made (said once)"
            );
        });
        return None;
    }
    match how & 3 {
        1 => crate::cardmem::add(crate::cardmem::PAST_TARGET, 1),
        2 => crate::cardmem::add(crate::cardmem::OWN_HEAP, 1),
        _ => {}
    }
    crate::cardmem::add(crate::cardmem::PLACED, 1);
    if how & 4 != 0 {
        crate::cardmem::add(crate::cardmem::PLACED_SMALL, 1);
        crate::cardmem::add(crate::cardmem::PLACED_SMALL_SAVED, saved);
    }
    crate::made::at("texture placed in a heap", bytes);
    // SAFETY: a reference the call gave us.
    Some(unsafe { ID3D12Resource::from_raw(texture) })
}

/// The bytes of the heaps on the card and, of them, those in pieces taken
/// (the allocator's own counts); `None` before the first texture. A piece
/// given back is free space of its heap, for the next texture: the heap
/// itself goes back to the system only when it is empty, so letting
/// textures go lowers the second figure and, as a rule, not the card's
/// memory in use.
pub(crate) fn bytes() -> Option<[u64; 2]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut heaps, mut taken) = (0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe { larp_d3d12ma_bytes(allocator.heaps, &mut heaps, &mut taken) };
    Some([heaps, taken])
}

/// The pools' heaps, their count and bytes, and the bytes of all the
/// allocator's heaps (the rest are heaps of one texture); `None` before
/// the first texture. A pass over the heaps: for a line, not a frame.
pub(crate) fn blocks() -> Option<[u64; 3]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut count, mut pooled, mut all, mut taken) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe {
        larp_d3d12ma_blocks(allocator.heaps, &mut count, &mut pooled);
        larp_d3d12ma_bytes(allocator.heaps, &mut all, &mut taken);
    }
    Some([count, pooled, all])
}

#[cfg(test)]
mod tight_alignment_tests {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

    use super::{
        BLOCK, DEFAULT_ALIGN, RESOURCE_FLAG_USE_TIGHT_ALIGNMENT, SMALL_ALIGN, choose_smaller_placement,
        tight_alignment_allowed,
    };

    fn tex_desc(flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_BC7_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: flags,
        }
    }

    #[test]
    fn tight_alignment_env_defaults_on_and_honors_disable_tokens() {
        assert!(tight_alignment_allowed(None));
        assert!(tight_alignment_allowed(Some("")));
        assert!(tight_alignment_allowed(Some("1")));
        assert!(tight_alignment_allowed(Some("true")));
        assert!(tight_alignment_allowed(Some("yes")));
        assert!(!tight_alignment_allowed(Some("0")));
        assert!(!tight_alignment_allowed(Some(" 0 \t")));
        assert!(!tight_alignment_allowed(Some("off")));
        assert!(!tight_alignment_allowed(Some("OFF")));
        assert!(!tight_alignment_allowed(Some("false")));
        assert!(!tight_alignment_allowed(Some("FaLsE")));
        assert!(!tight_alignment_allowed(Some("no")));
        assert!(!tight_alignment_allowed(Some("  NO  ")));
    }

    #[test]
    fn tight_alignment_beats_4k_and_routes_small_vs_large_pools() {
        let asked = tex_desc(D3D12_RESOURCE_FLAG_NONE);
        let whole = D3D12_RESOURCE_ALLOCATION_INFO { SizeInBytes: 65536, Alignment: DEFAULT_ALIGN };
        let (cand, info, small_pool) = choose_smaller_placement(&asked, whole, true, BLOCK, |d| {
            if (d.Flags.0 & RESOURCE_FLAG_USE_TIGHT_ALIGNMENT.0) != 0 {
                D3D12_RESOURCE_ALLOCATION_INFO { SizeInBytes: 1024, Alignment: 256 }
            } else {
                D3D12_RESOURCE_ALLOCATION_INFO { SizeInBytes: 4096, Alignment: SMALL_ALIGN }
            }
        })
        .expect("tight should beat 4k");
        assert_eq!(cand.Flags.0 & RESOURCE_FLAG_USE_TIGHT_ALIGNMENT.0, RESOURCE_FLAG_USE_TIGHT_ALIGNMENT.0);
        assert_eq!(cand.Alignment, 0);
        assert_eq!(info.SizeInBytes, 1024);
        assert_eq!(info.Alignment, 256);
        assert!(small_pool);

        // Large texture (> 1 MiB) using tight alignment stays out of small pool [2].
        let large_whole = D3D12_RESOURCE_ALLOCATION_INFO { SizeInBytes: 2 << 20, Alignment: DEFAULT_ALIGN };
        let (_, large_info, large_small_pool) = choose_smaller_placement(&asked, large_whole, true, BLOCK, |_| {
            D3D12_RESOURCE_ALLOCATION_INFO { SizeInBytes: (2 << 20) - 32768, Alignment: 4096 }
        })
        .expect("large tight should be selected");
        assert_eq!(large_info.SizeInBytes, (2 << 20) - 32768);
        assert!(!large_small_pool);
    }

    #[test]
    fn tight_alignment_excludes_targets_cross_adapter_msaa_and_swizzle_layouts() {
        let whole = D3D12_RESOURCE_ALLOCATION_INFO { SizeInBytes: 65536, Alignment: DEFAULT_ALIGN };
        for flags in [
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
            RESOURCE_FLAG_USE_TIGHT_ALIGNMENT,
        ] {
            let asked = tex_desc(flags);
            let res = choose_smaller_placement(&asked, whole, true, BLOCK, |_| {
                panic!("ineligible texture must not query tight/4k")
            });
            assert!(res.is_none());
        }

        let mut swizzle = tex_desc(D3D12_RESOURCE_FLAG_NONE);
        swizzle.Layout = D3D12_TEXTURE_LAYOUT_64KB_STANDARD_SWIZZLE;
        assert!(
            choose_smaller_placement(&swizzle, whole, true, BLOCK, |_| panic!("swizzle ineligible")).is_none()
        );

        let mut msaa = tex_desc(D3D12_RESOURCE_FLAG_NONE);
        msaa.SampleDesc.Count = 4;
        assert!(choose_smaller_placement(&msaa, whole, true, BLOCK, |_| panic!("msaa ineligible")).is_none());
    }
}

#[cfg(test)]
mod search_tests {
    //! The allocator's search of one heap (`BlockMetadata_TLSF::
    //! CreateAllocationRequest`), on virtual blocks: no device.
    use std::ffi::c_void;
    use std::time::{Duration, Instant};

    unsafe extern "C" {
        fn larp_d3d12ma_test_heap(pieces: u32, piece: u64) -> *mut c_void;
        fn larp_d3d12ma_test_ask(heap: *mut c_void, bytes: u64, align: u64, rounds: u32) -> u32;
        fn larp_d3d12ma_test_heap_of(sizes: *const u64, count: u32, holes: u32) -> *mut c_void;
        fn larp_d3d12ma_test_place(heap: *mut c_void, bytes: u64, align: u64, flags: u32) -> u64;
        fn larp_d3d12ma_test_heap_free(heap: *mut c_void);
    }

    /// `ALLOCATION_FLAG_STRATEGY_MIN_MEMORY` and `_MIN_TIME`.
    const MIN_MEMORY: u32 = 0x0001_0000;
    const MIN_TIME: u32 = 0x0002_0000;

    const PIECE: u64 = 64 << 10;

    /// A heap of `pieces` 64 KiB pieces with every other one free.
    struct Fragmented(*mut c_void);

    impl Fragmented {
        fn new(pieces: u32) -> Self {
            // SAFETY: a plain function of the shim's; no device is used.
            let heap = unsafe { larp_d3d12ma_test_heap(pieces, PIECE) };
            assert!(!heap.is_null());
            Self(heap)
        }

        /// How many of `rounds` requests for `bytes` the heap refuses.
        fn refused(&self, bytes: u64, rounds: u32) -> u32 {
            // SAFETY: the heap is live until drop.
            unsafe { larp_d3d12ma_test_ask(self.0, bytes, PIECE, rounds) }
        }

        /// What one refusal of two pieces' bytes takes: the least of
        /// several timed runs.
        fn refusal(&self, rounds: u32) -> Duration {
            let run = || {
                let from = Instant::now();
                assert_eq!(self.refused(2 * PIECE, rounds), rounds);
                from.elapsed() / rounds
            };
            (0..7).map(|_| run()).min().unwrap()
        }
    }

    impl Drop for Fragmented {
        fn drop(&mut self) {
            // SAFETY: made by `new`, freed once.
            unsafe { larp_d3d12ma_test_heap_free(self.0) }
        }
    }

    #[test]
    fn a_fragmented_heap_places_what_fits_and_refuses_what_does_not() {
        let heap = Fragmented::new(1024);
        assert_eq!(heap.refused(PIECE / 4, 64), 0);
        assert_eq!(heap.refused(PIECE, 64), 0);
        assert_eq!(heap.refused(PIECE + 1, 64), 64);
        assert_eq!(heap.refused(2 * PIECE, 64), 64);
        assert_eq!(heap.refused(PIECE, 64), 0, "a refusal leaves the heap as it was");
    }

    /// The search still goes on to the lists of larger pieces when the
    /// first one it finds does not fit: a 96 KiB hole at 64 KiB cannot
    /// hold 64 KiB on 256 KiB, the 128 KiB hole at 256 KiB can, and it is
    /// in a later list.
    #[test]
    fn a_piece_in_a_later_list_is_found_when_the_first_fails_alignment() {
        const K: u64 = 1 << 10;
        let sizes = [64 * K, 96 * K, 96 * K, 128 * K, 128 * K];
        // SAFETY: plain functions of the shim's; no device is used.
        let heap = Fragmented(unsafe { larp_d3d12ma_test_heap_of(sizes.as_ptr(), 5, 0b01010) });
        assert!(!heap.0.is_null());
        // SAFETY: the heap is live until drop.
        let place = |bytes, align, flags| unsafe { larp_d3d12ma_test_place(heap.0, bytes, align, flags) };
        assert_eq!(place(96 * K, 1, MIN_MEMORY), 64 * K, "the first hole is where the test means it to be");
        assert_eq!(place(128 * K, 1, MIN_MEMORY), 256 * K, "and the second");
        for (flags, name) in [(0, "default"), (MIN_TIME, "MIN_TIME"), (MIN_MEMORY, "MIN_MEMORY")] {
            assert_eq!(place(64 * K, 256 * K, flags), 256 * K, "{name}");
        }
        assert_eq!(place(64 * K, 512 * K, 0), u64::MAX, "no hole starts on 512 KiB");
    }

    /// The search gives the same answers as the released file's, so
    /// only its cost can be told apart: it must not walk every free
    /// piece of a heap to refuse. The assertion is on the ratio of two
    /// times measured here, each the least of seven runs: about 1 now,
    /// about 300 with the released file (113 us against 0.36 us).
    #[test]
    fn a_refusal_does_not_walk_the_free_pieces() {
        let (few, many) = (Fragmented::new(16), Fragmented::new(64 << 10));
        let (few, many) = (few.refusal(20_000), many.refusal(200));
        println!("a refusal by a heap of 8 free pieces {few:?}, of 32,768 free pieces {many:?}");
        assert!(many < few * 32, "8 free pieces {few:?}, 32,768 free pieces {many:?}");
    }
}
