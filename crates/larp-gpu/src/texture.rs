//! Host copies of the title's textures beside the statements that fill
//! them (`crate::texevents`, `crate::mips`): what the host GPU writes into
//! them by a copy or resolve ([`host_written`]), the copy that brings a
//! view the title placed in another format up to date with the texture the
//! host writes in its memory ([`alias`]), and the detiling the statements
//! use ([`detile_into`]).
//!
//! A texture the title fills gets its bytes only at a statement of the
//! title's or a copy on the card; until the first, its host copy holds
//! zeros. Nothing reads title memory at a use. Diagnostics count a use of
//! such a texture that neither has reached ([`used`]).

use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use crate::host::{FastMap, HostList, host};
use crate::object::This;

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// The buffer a texture the host writes is copied through into the texture
/// of a view the title placed in its memory in another format
/// ([`alias`]): every level of every layer as each of the two formats lays
/// it out for a copy (the same bytes: the texels are as wide), the written
/// texture's layout first.
struct Through {
    buffer: ID3D12Resource,
    parts: Vec<(
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    )>,
}

/// The most levels times layers [`alias`] copies (a cube of nine levels).
const ALIAS_PARTS: u32 = 54;

// SAFETY: a device-local buffer only lists record copies with.
unsafe impl Send for Through {}
// SAFETY: as above.
unsafe impl Sync for Through {}

/// The copy buffers of [`alias`], by the placed view's texture.
static THROUGH: Mutex<Option<FastMap<usize, Arc<Through>>>> = Mutex::new(None);

/// Brings `placed`, the texture of a view the title placed in the memory
/// of `source` in another format (`crate::resource::alias_of`), up to date
/// with what the host wrote to `source`: the texels of every level and
/// layer are copied as they are, through a buffer (the host copies between
/// two formats of one texel width in no other way). Recorded the first time
/// the list reads the view
/// and again whenever the list used `source` in another way since (wrote
/// it).
/// False if the copy cannot be made: the view shows what `placed`'s own
/// host copy holds.
pub(crate) fn alias(list: &HostList, placed: This, source: This) -> bool {
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    let (Some((to_copy, _)), Some((from_copy, _))) = (
        crate::resource::host_side(placed),
        crate::resource::host_side(source),
    ) else {
        return false;
    };
    let (to, from) = (&to_copy.texture, &from_copy.texture);
    let Some(host) = host() else { return false };
    let through = {
        let mut map = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
        let map = map.get_or_insert_with(FastMap::default);
        match map.get(&(placed as usize)) {
            Some(through) => through.clone(),
            None => {
                // SAFETY: live textures.
                let (of_from, of_to) = unsafe { (from.GetDesc(), to.GetDesc()) };
                // Levels times layers (a volume's slices are one part).
                let count = |d: &D3D12_RESOURCE_DESC| {
                    let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                        1
                    } else {
                        u32::from(d.DepthOrArraySize)
                    };
                    u32::from(d.MipLevels) * layers
                };
                let parts = count(&of_from);
                if parts == 0 || parts > ALIAS_PARTS || parts != count(&of_to) {
                    return false;
                }
                let mut rows = [(); 2]
                    .map(|()| vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); parts as usize]);
                let mut bytes = [0u64; 2];
                // SAFETY: plain queries; the out pointers are ours and
                // hold `parts` layouts each.
                unsafe {
                    host.device.GetCopyableFootprints(
                        &of_from,
                        0,
                        parts,
                        0,
                        Some(rows[0].as_mut_ptr()),
                        None,
                        None,
                        Some(&mut bytes[0]),
                    );
                    host.device.GetCopyableFootprints(
                        &of_to,
                        0,
                        parts,
                        0,
                        Some(rows[1].as_mut_ptr()),
                        None,
                        None,
                        Some(&mut bytes[1]),
                    );
                }
                let alike = rows[0].iter().zip(&rows[1]).all(|(a, b)| {
                    let (fa, fb) = (a.Footprint, b.Footprint);
                    a.Offset == b.Offset
                        && (fa.Width, fa.Height, fa.Depth, fa.RowPitch)
                            == (fb.Width, fb.Height, fb.Depth, fb.RowPitch)
                });
                if bytes[0] == 0 || bytes[0] != bytes[1] || !alike {
                    return false;
                }
                let Some(buffer) = host.uav_buffer(crate::hostmem::Pool::Textures, bytes[0]) else {
                    return false;
                };
                crate::host::name(&buffer, || {
                    format!(
                        "alias copy {}x{} f{} to f{}",
                        of_from.Width, of_from.Height, of_from.Format.0, of_to.Format.0
                    )
                });
                tracing::debug!(
                    view = ?placed,
                    texture = ?source,
                    width = of_from.Width,
                    height = of_from.Height,
                    parts,
                    written_as = of_from.Format.0,
                    read_as = of_to.Format.0,
                    "alias copies: a view placed in the memory of a texture the host writes, in another format, is read from that texture by a copy on the host"
                );
                let [of_written, of_read] = rows;
                let through = Arc::new(Through {
                    buffer,
                    parts: of_written.into_iter().zip(of_read).collect(),
                });
                map.insert(placed as usize, through.clone());
                through
            }
        }
    };
    // Copied per subresource at the list's first use of the view and again
    // after any write of the source in the list (tracked per subresource by
    // `Named::write_gen` so an intervening direct shader read cannot mask a
    // prior write or injected clear). Each subresource is validated against
    // `HostList::layout_of_now` (local recorded layout, falling back to the
    // last submitted layout) with `barriers::layout_allows_copy_source`;
    // subresources between split barrier halves or in a non-copy-source layout
    // are skipped without being marked current so they refresh once readable.
    // (Note: as in `HostList::layout_of_now`, transitions recorded only in an
    // earlier unsubmitted list are not visible here and are treated
    // conservatively from the last submitted layout.)
    // Use the exact `HostTexture` copies acquired above for state tracking,
    // list retention, and recording so a concurrent placed-copy eviction
    // cannot split retention from the recorded `CopyTextureRegion`.
    let write_gen = list.texture_write_gen(&from_copy);
    let mut copy_parts: Vec<usize> = Vec::with_capacity(through.parts.len());
    let mut _any_first = false;
    for index in 0..through.parts.len() {
        let Some(first) = list.alias_subresource_stale(placed as usize, &from_copy, index as u32, write_gen) else {
            continue;
        };
        let ready = alias_subresource_ready(list.layout_of_now(&from_copy, index as u32));
        if ready {
            _any_first |= first;
            copy_parts.push(index);
        }
    }
    if copy_parts.is_empty() {
        return true;
    }
    list.mark_alias_subresources_copied(placed as usize, &from_copy, &copy_parts, write_gen);
    list.uses(source, &from_copy, COPY_SOURCE);
    list.uses(placed, &to_copy, COPY_DEST);
    let part = |texture: &ID3D12Resource, index: usize| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index as u32,
        },
    };
    let rows = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(&through.buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, read, written) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    crate::formatviews::add(crate::formatviews::N::Copies, 1);
    #[cfg(feature = "diagnostics")]
    list.note_op(|| format!("alias copy of {source:?} into {placed:?}"));
    // The timing run's slowest programs: what this copy moves.
    #[cfg(feature = "diagnostics")]
    if crate::host::timing_run()
        && let Some(key) = crate::copystat::where_wanted("alias copy")
    {
        let side = |t: &ID3D12Resource| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            format!(
                "{}x{}x{} mips {} f{} {}",
                d.Width,
                d.Height,
                d.DepthOrArraySize,
                d.MipLevels,
                d.Format.0,
                crate::host::heap_kind(t)
            )
        };
        // SAFETY: a live buffer.
        let bytes = unsafe { through.buffer.GetDesc() }.Width;
        crate::copystat::where_note(
            key,
            format!(
                "from {source:?} ({}) through a buffer of {bytes:#x} bytes ({}) into {placed:?} ({}): two texture copies \
                 of {} parts, {}",
                side(from),
                crate::host::heap_kind(&through.buffer),
                side(to),
                copy_parts.len(),
                if _any_first { "the list's first read of the view" } else { "the source was written since the last copy" }
            ),
        );
    }
    // SAFETY: an open list and live resources; the buffer is as big as
    // the footprints and rests in the common state between copies.
    // `to` stays in `LAYOUT_COMMON`, so emit explicit Enhanced Barriers
    // ordering prior shader/copy accesses before writing `to` and making
    // the copy writes visible to subsequent shader/copy reads.
    let [dest_before, dest_after] = crate::barriers::alias_dest_barriers(to.as_raw(), list.is_direct);
    unsafe {
        crate::barriers::resource_barrier_host(list, &[crate::host::transition(&through.buffer, common, written)]);
        for &index in &copy_parts {
            let (of_written, _) = &through.parts[index];
            list.list
                .CopyTextureRegion(&rows(of_written), 0, 0, 0, &part(from, index), None);
        }
        crate::barriers::resource_barrier_host(list, &[crate::host::transition(&through.buffer, written, read)]);
        crate::barriers::record_host(list, &mut [], &[dest_before]);
        for &index in &copy_parts {
            let (_, of_read) = &through.parts[index];
            list.list
                .CopyTextureRegion(&part(to, index), 0, 0, 0, &rows(of_read), None);
        }
        crate::barriers::record_host(list, &mut [], &[dest_after]);
        crate::barriers::resource_barrier_host(list, &[crate::host::transition(&through.buffer, read, common)]);
    }
    list.keep(&through.buffer);
    true
}

/// A host copy or resolve writes `resource`: its contents are on the host,
/// not in title memory, which stays as it was (a flag on the resource,
/// `crate::resource::host_wrote`).
pub(crate) fn host_written(resource: This) {
    let new = crate::resource::note_host_written(resource);
    // Diagnostics: where its title memory is, for placed views
    // the title reads that memory through ([`placed_in_host_written`]).
    if new && let Some((at, desc)) = crate::resource::texture_memory(resource) {
        // SAFETY: 56 bytes in the description's layout.
        let words = unsafe { std::ptr::from_ref(&desc).cast::<[u32; 14]>().read_unaligned() };
        let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
        if !at.is_null() && bytes > 0 {
            HOST_WRITTEN_AT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(at as u64, (bytes, words[4], words[6], words[7], words[8], resource as usize));
        }
    }
}

/// The title memory of textures the host copied into, by address: bytes
/// and description words 4, 6, 7 and 8 (width, height, layers and levels,
/// format).
static HOST_WRITTEN_AT: Mutex<std::collections::BTreeMap<u64, (u64, u32, u32, u32, u32, usize)>> =
    Mutex::new(std::collections::BTreeMap::new());

/// A texture the title placed at `address` (description words `desc`) was
/// made: says so (the first 200) if it lies in the memory of a texture the host
/// copied into ([`host_written`]). Its own host copy is not where the copy
/// wrote: the copied texels are on the card in the other texture, and only
/// [`alias`] brings them to this view.
pub(crate) fn placed_in_host_written(address: u64, desc: &[u32; 14]) {
    let hit = {
        let map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
        map.range(..=address)
            .next_back()
            .filter(|(at, d)| address < **at + d.0)
            .map(|(at, d)| (*at, *d))
    };
    if let Some((at, (bytes, width, height, layers_levels, format, _))) = hit {
        static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
            tracing::debug!(
                view_address = format_args!("{address:#x}"),
                view_offset = address - at,
                view_width = desc[4],
                view_height = desc[6],
                view_layers_levels = format_args!("{:#x}", desc[7]),
                view_format = desc[8],
                copied_address = format_args!("{at:#x}"),
                copied_bytes = bytes,
                copied_width = width,
                copied_height = height,
                copied_layers_levels = format_args!("{layers_levels:#x}"),
                copied_format = format,
                "placed textures: a view lies in the memory of a texture the host copied into: its own host copy holds none of what the copy wrote (the first 200)"
            );
        }
    }
}

/// Whether the host GPU wrote `resource` by a copy or resolve
/// ([`host_written`]): its host copy cannot be made again from title
/// memory. `resource` is a live resource.
pub(crate) fn host_wrote(resource: usize) -> bool {
    crate::resource::host_wrote(resource as This)
}

/// The title released a resource.
pub(crate) fn forget(resource: usize) {
    // Its memory may be given to other textures now (one run: most of the
    // lines of `placed_in_host_written` were views in memory a released
    // texture had held).
    HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, d| d.5 != resource);
    let old = {
        let mut through = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
        through.as_mut().and_then(|through| through.remove(&resource))
    };
    if let Some(old) = old {
        crate::host::retire(old);
    }
}

/// Diagnostics, since the last line and since the start: uses of a texture
/// the title fills whose host copy no statement fed and no list wrote
/// ([`used`]).
#[cfg(feature = "diagnostics")]
static UNFED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Diagnostics: a use of title texture `resource`, one the title fills
/// ([`title_written`]): a table's read, a copy's source, the upscaler's
/// input (not the making of a slot). A host copy the title's events feed is
/// counted by them (`crate::texevents::serves`, with its check); one no
/// statement fed and no list wrote holds zeros, and is counted here and
/// named once per description (the first 64): what it is, how it came to
/// be and whether the title's events reach it
/// (`crate::resource::describe_at`). A kind named here in the world is a
/// kind of texture with no statement.
#[cfg(feature = "diagnostics")]
pub(crate) fn used(resource: This) {
    if crate::texevents::serves(resource) || crate::resource::host_wrote(resource) {
        return;
    }
    for n in &UNFED {
        n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let Some((memory, desc)) = crate::resource::texture_memory(resource) else { return };
    let (width, height, slices, levels, format) = desc.brief();
    let shape = format!("{width}x{height}x{slices}, {levels} levels, format {format}");
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= 64 || seen.contains(&shape) {
            return;
        }
        seen.push(shape.clone());
    }
    tracing::debug!(
        frame = crate::frame::current(),
        address = format_args!("{:#x}", memory as usize),
        texture = %crate::resource::describe_at(memory as u64, Some(resource)),
        "a texture used before any statement of the title's or copy on the card reached it, of a description not \
         named yet: {shape}"
    );
}

/// Diagnostics: the line of [`used`], per frame since the last.
#[cfg(feature = "diagnostics")]
pub(crate) fn unfed_line(frames: f64) {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "  textures used before any statement of the title's or copy on the card reached them (a table's read, a \
         copy's source, the upscaler's input; their host copies hold zeros) per frame: {:.2}, since the start {}",
        UNFED[0].swap(0, Relaxed) as f64 / frames,
        UNFED[1].load(Relaxed),
    );
}

/// Whether a host texture's contents are the title's to state (it fills
/// them itself): a texture the host GPU does not render to or write.
#[cfg(feature = "diagnostics")]
pub(crate) fn title_written(texture: &ID3D12Resource) -> bool {
    const TARGET_DEPTH_UNORDERED: i32 = 0x7;
    // SAFETY: a live resource.
    unsafe { texture.GetDesc() }.Flags.0 & TARGET_DEPTH_UNORDERED == 0
}

/// One subresource to detile into upload memory: the title's level and
/// array slice, and where its rows go (the footprint's offset is from
/// `data`) with their count and unpadded row size (`GetCopyableFootprints`).
pub(crate) struct Part {
    pub(crate) mip: u32,
    pub(crate) slice: u32,
    pub(crate) footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    pub(crate) rows: u32,
    pub(crate) row_bytes: u64,
}

/// Exact byte span of a D3D12 copyable subresource footprint:
/// `(rows * depth - 1) * pitch + row_bytes` (matching `GetCopyableFootprints`,
/// which omits pitch padding after the final row). Returns `None` on overflow
/// or invalid zero/oversized dimensions.
pub(crate) fn part_bytes(pitch: usize, rows: usize, depth: usize, row_bytes: usize) -> Option<usize> {
    let total_rows = rows.checked_mul(depth)?;
    if total_rows == 0 || row_bytes == 0 || row_bytes > pitch {
        return None;
    }
    (total_rows - 1).checked_mul(pitch)?.checked_add(row_bytes)
}

/// Detiles the subresources `parts` of a texture laid out as `layout` from
/// `tiled` (its memory from the start, at least as far as the levels named
/// reach) into upload memory at `data`. False if one could not be detiled
/// (said once).
pub(crate) fn detile_into(layout: &larp_formats::texture::Layout, tiled: &[u8], data: *mut u8, parts: &[Part]) -> bool {
    let _zone = larp_tracy::zone!("texture: detile");
    for p in parts {
        let f = p.footprint.Footprint;
        let pitch = f.RowPitch as usize;
        let Some(row_bytes) = usize::try_from(p.row_bytes).ok() else {
            once!(mip = p.mip, slice = p.slice, row_bytes = p.row_bytes, "texture of a title event had invalid row size");
            return false;
        };
        let Some(len) = part_bytes(pitch, p.rows as usize, f.Depth as usize, row_bytes) else {
            once!(
                mip = p.mip,
                slice = p.slice,
                pitch,
                rows = p.rows,
                depth = f.Depth,
                row_bytes,
                "texture of a title event had invalid footprint"
            );
            return false;
        };
        let Some(depth_pitch) = pitch.checked_mul(p.rows as usize) else {
            once!(mip = p.mip, slice = p.slice, pitch, rows = p.rows, "texture of a title event had overflowing depth pitch");
            return false;
        };
        // SAFETY: the caller's upload memory holds every part's `GetCopyableFootprints`
        // span (`(rows * depth - 1) * pitch + row_bytes`), without trailing padding past
        // the final row.
        let linear = unsafe { std::slice::from_raw_parts_mut(data.add(p.footprint.Offset as usize), len) };
        if let Err(e) = layout.detile(tiled, p.mip, p.slice, linear, pitch, depth_pitch) {
            once!(?e, mip = p.mip, slice = p.slice, desc = ?layout.desc, "texture of a title event not detiled");
            return false;
        }
    }
    true
}

/// Whether `[at, at + len)` is committed memory (streamed textures may be
/// unmapped until their pages arrive).
pub(crate) fn committed(at: *const u8, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let (there, of) = readable(at as usize, len, true);
    there == of
}

// The two questions above and below are not put to `VirtualQuery`, which
// answers with the length of the run of pages in the same state, found by
// walking the page tables to the run's end: 8.8 ms for one question in the
// title's 1.1 GB block (round 6). Asked three or more times for each of
// 3,000 textures a frame, the walks took 208-264 ms a frame, and
// the submitting thread's write-watch askings waited behind them (one run:
// 8-22 askings a frame of 6-21 ms each, 46-172 ms).

/// Of the kernel's pages that hold `[at, at + len)` (`len > 0`): how many
/// can be read, and how many there are; with `all`, it stops at the first
/// that cannot. One question to the kernel for up to 256 pages at once
/// (`QueryWorkingSetEx`: the state of each page asked about, no walk); a
/// page not in the working set may still be there (never touched, or
/// trimmed), and a one-byte read through the kernel says.
/// A page that is committed and may not be read counts as not there, which
/// is what the callers ask for: they read or write the memory next.
fn readable(at: usize, len: usize, all: bool) -> (usize, usize) {
    use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    const KERNEL_PAGE: usize = 4096;
    let (first, last) = (at / KERNEL_PAGE, at.saturating_add(len - 1) / KERNEL_PAGE);
    let of = last - first + 1;
    let mut there = 0;
    // SAFETY: plain data.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; 256] = unsafe { std::mem::zeroed() };
    let mut page = first;
    while page <= last {
        let n = (last - page + 1).min(info.len());
        for (i, entry) in info[..n].iter_mut().enumerate() {
            entry.VirtualAddress = ((page + i) * KERNEL_PAGE) as *mut _;
        }
        // SAFETY: `n` entries of the size given; our own process.
        let asked = unsafe {
            K32QueryWorkingSetEx(
                GetCurrentProcess(),
                info.as_mut_ptr().cast(),
                (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
            )
        } != 0;
        for (i, entry) in info[..n].iter().enumerate() {
            // Bit 0 of the answer: the page is in the working set.
            // SAFETY: plain data the query filled in.
            let valid = asked && unsafe { entry.VirtualAttributes.Flags } & 1 != 0;
            let mut byte = [0u8];
            if valid || crate::host::read_into(((page + i) * KERNEL_PAGE) as *const u8, &mut byte) {
                there += 1;
            } else if all {
                return (there, of);
            }
        }
        page += n;
    }
    (there, of)
}

/// How many bytes of `[at, at + len)` are committed memory: all of a
/// texture that is there, some of one streaming in (its smaller mips lie
/// at the start of its memory, and their pages are mapped first), none of
/// one not there. With neither the first nor the last page committed the
/// answer is none without a look at the pages between (two queries).
#[cfg(feature = "diagnostics")]
pub(crate) fn mapped_bytes(at: *const u8, len: usize) -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if len == 0 {
        return 0;
    }
    let start = at as usize;
    let end = start.saturating_add(len);
    if !committed(at, 1) && !committed((end - 1) as *const u8, 1) {
        return 0;
    }
    // By 64 KiB block, one page asked of each: the title's memory is
    // mapped in blocks of that size (the console's page), and the
    // answer is a measure of how much of a texture has arrived, not a
    // promise that every byte can be read. By page, a texture half there
    // cost a failed kernel read for each of its missing pages at each
    // asking: 1,663 textures "uploaded in part", asked every frame, took
    // 90-160 ms a frame.
    const BLOCK: usize = 64 << 10;
    const KERNEL_PAGE: usize = 4096;
    let last_byte = start.saturating_add(len - 1);
    let (first, last) = (start / BLOCK, last_byte / BLOCK);
    // SAFETY: plain data.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; 256] = unsafe { std::mem::zeroed() };
    let mut there = 0u64;
    let mut block = first;
    while block <= last {
        let n = (last - block + 1).min(info.len());
        for (i, entry) in info[..n].iter_mut().enumerate() {
            let lo = ((block + i) * BLOCK).max(start);
            entry.VirtualAddress = (lo & !(KERNEL_PAGE - 1)) as *mut _;
        }
        // SAFETY: `n` entries of the size given; our own process.
        let asked = unsafe {
            K32QueryWorkingSetEx(
                GetCurrentProcess(),
                info.as_mut_ptr().cast(),
                (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
            )
        } != 0;
        for (i, entry) in info[..n].iter().enumerate() {
            let base = (block + i) * BLOCK;
            let lo = base.max(start);
            let hi = base.saturating_add(BLOCK).min(end);
            let probe = (lo & !(KERNEL_PAGE - 1)) as *const u8;
            // SAFETY: plain data the query filled in.
            let valid = asked && unsafe { entry.VirtualAttributes.Flags } & 1 != 0;
            let mut byte = [0u8];
            if valid || crate::host::read_into(probe, &mut byte) {
                there += (hi - lo) as u64;
            }
        }
        block += n;
    }
    there
}

fn alias_subresource_ready(layout_now: Option<u32>) -> bool {
    layout_now.is_some_and(crate::barriers::layout_allows_copy_source)
}

#[cfg(test)]
mod alias_readiness_tests {
    use super::alias_subresource_ready;
    use crate::barriers::{LAYOUT_COMMON, LAYOUT_UNDEFINED, state_layout};

    #[test]
    fn alias_subresource_ready_checks_both_local_and_submitted_layouts() {
        let copy_source = state_layout(0x800); // LAYOUT_COPY_SOURCE (7)
        let render_target = state_layout(0x4); // LAYOUT_RENDER_TARGET (2)
        let uav = state_layout(0x8); // LAYOUT_UNORDERED_ACCESS (3)
        let copy_dest = state_layout(0x400); // LAYOUT_COPY_DEST (8)

        // Mixed submitted layouts without local entries (`recorded_layout == None`):
        // mip 0 in RENDER_TARGET must be rejected while mip 1 in COMMON/GENERIC_READ/COPY_SOURCE is accepted.
        assert!(!alias_subresource_ready(Some(render_target)));
        assert!(!alias_subresource_ready(Some(uav)));
        assert!(!alias_subresource_ready(Some(copy_dest)));
        assert!(!alias_subresource_ready(Some(LAYOUT_UNDEFINED)));
        assert!(alias_subresource_ready(Some(LAYOUT_COMMON)));
        assert!(alias_subresource_ready(Some(1))); // LAYOUT_GENERIC_READ
        assert!(alias_subresource_ready(Some(19))); // LAYOUT_DIRECT_GENERIC_READ
        assert!(alias_subresource_ready(Some(copy_source)));
        // Pending split-BEGIN (`None`) must be rejected.
        assert!(!alias_subresource_ready(None));
    }
}

#[cfg(test)]
mod tests {
    use super::{Part, detile_into, part_bytes};
    use larp_formats::texture::{Desc, Dimension, Layout, Swizzle};
    use windows::Win32::Graphics::Direct3D12::D3D12_PLACED_SUBRESOURCE_FOOTPRINT;

    #[test]
    fn part_bytes_omits_final_row_pitch_padding() {
        // 4x4 BC7: 16 B row in a 256 B RowPitch, 1 row, depth 1 -> 16 B (not 256 B).
        assert_eq!(part_bytes(256, 1, 1, 16), Some(16));
        // 4092x4096 BC7: 1023 blocks/row (16,368 B) in 16,384 B RowPitch, 1024 rows -> 16,777,200 B.
        assert_eq!(part_bytes(16_384, 1024, 1, 16_368), Some(16_777_200));
        // 3D texture: 4 rows/slice, depth 3, 512 B pitch, 320 B row -> 11*512 + 320 = 5,952 B.
        assert_eq!(part_bytes(512, 4, 3, 320), Some(5_952));
        // Invalid zero/oversized/overflowing dimensions fail cleanly.
        assert_eq!(part_bytes(256, 0, 1, 16), None);
        assert_eq!(part_bytes(256, 1, 0, 16), None);
        assert_eq!(part_bytes(256, 1, 1, 0), None);
        assert_eq!(part_bytes(256, 1, 1, 257), None);
        assert_eq!(part_bytes(usize::MAX, 2, 1, 16), None);
    }

    #[test]
    fn detile_into_succeeds_with_exact_unpadded_final_row_buffer() {
        let desc = Desc {
            dimension: Dimension::Tex2d,
            width: 12,
            height: 8,
            depth: 1,
            mips: 1,
            element_bytes: 16,
            block: 4,
            samples: 1,
            swizzle: Swizzle::LINEAR,
        };
        let layout = Layout::new(&desc).expect("linear BC7 layout");
        let pitch = 256u32;
        let rows = 2u32; // 8 / 4
        let row_bytes = 48u64; // 3 blocks * 16 B
        let exact = part_bytes(pitch as usize, rows as usize, 1, row_bytes as usize).unwrap();
        assert_eq!(exact, 256 + 48);

        // Source tiled data (linear layout rows) and exact-sized destination buffer
        // with NO trailing pitch padding past the final row.
        let tiled: Vec<u8> = (0..layout.size as usize).map(|i| (i as u8).wrapping_mul(7)).collect();
        let mut upload = vec![0u8; exact];
        let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        footprint.Offset = 0;
        footprint.Footprint.RowPitch = pitch;
        footprint.Footprint.Depth = 1;
        let part = Part { mip: 0, slice: 0, footprint, rows, row_bytes };
        assert!(detile_into(&layout, &tiled, upload.as_mut_ptr(), &[part]));
        let src_row_pitch = layout.mips[0].pitch as usize * desc.element_bytes as usize;
        assert_eq!(&upload[0..48], &tiled[0..48]);
        assert_eq!(&upload[256..256 + 48], &tiled[src_row_pitch..src_row_pitch + 48]);
    }
}
