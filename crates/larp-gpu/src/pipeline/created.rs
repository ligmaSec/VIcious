//! Every pipeline the title creates, kept on disk as the title described
//! it with the containers of its shaders, so that the next start can make
//! the host pipeline of each before the title creates it (`make::listed`).
//!
//! The title creates its whole set while it loads, the same in every run:
//! some 60,000 in its first seconds, before its menu (54,474 vertex and
//! pixel pipelines, its 2,682 compute, 2,829 with a mesh stage), and some
//! 23,500 after the start is pressed, about 23 s before its world's first
//! frame (21,984 of them with a mesh stage: the world's materials); tens
//! more in minutes of play. It never says which of
//! them a place in the world draws with: its own are precompiled, so it
//! creates every permutation and binds what it needs. Compiled anew the
//! second batch takes minutes (3.5 of them on 32 threads) and
//! the title gives it 23 seconds; with this list they are compiled while
//! the menu shows.
//!
//! A record is one creation: its shaders by stage and container hash, then
//! the subobjects of its stream that the graphics state reads
//! (`GraphicsState::read`), as the title passed them, with an input
//! layout's elements and names written out in place of its pointers. A
//! record replayed goes through the same reading as the title's call, so
//! the list outlives a change to how those subobjects are read, and a
//! change to the translator. A subobject type the reading newly takes is
//! not in the records written before: the runs after such a change list
//! those creations again, and the files are then to be deleted for a run
//! to write anew.
//!
//! Four files beside the pipelines' blobs. [`FILE`]: [`TAG`], then each record
//! behind its length. [`SHADERS_FILE`]: the containers the records name.
//! [`QUADS_FILE`]: the keys of the pipelines a draw asked a quad mask
//! variant of, which the title says only at the draw ([`note_quad`]).
//! [`DRAWN_FILE`]: the keys of the graphics pipelines a draw asked for
//! ([`note_drawn`], `LARP_KEEP_DRAWN`). A
//! run appends what the files lack; creations are told apart by the key a
//! title pipeline has across runs (`make::key_of`: the title's bytes can
//! differ in their padding). The creating thread only puts its record
//! aside ([`note`]); the files are read and written by whoever saves
//! ([`save`]: the blobs' writer, and the end). A run's first save reads the files whole
//! and works out every record's key, on the saving thread. A file's
//! reading ends at the first record that does not read (one a kill cut
//! short), and the next append writes over it.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::PCSTR;

use super::Shader;
use super::host::GraphicsState;

const FILE: &str = "created-pipelines.bin";
const TAG: &[u8; 8] = b"VICPSOS1";
/// The containers of the listed creations' shaders, each behind its length.
const SHADERS_FILE: &str = "created-shaders.bin";
const SHADERS_TAG: &[u8; 8] = b"VICPSHD1";
/// The keys of the pipelines a draw asked a quad mask variant of, a line each.
const QUADS_FILE: &str = "quad-pipelines.txt";
/// Written once a run reaches the world (`make::wait_until_all_made`) so
/// `cache_gc` knows `created-pipelines.bin` includes the second batch too.
const WORLD_REACHED_FILE: &str = "created-world-reached.txt";
/// The keys of the graphics pipelines a draw asked for, a line each
/// ([`note_drawn`]): the next start keeps them once made (`make::drawn_before`).
/// A line is the key and the session it was last drawn in (`<key> <session>`);
/// a line with the key alone counts as this session ([`drawn_list`]).
const DRAWN_FILE: &str = "drawn-pipelines.txt";
/// The most entries the drawn list keeps, the most recently drawn first: each
/// kept pipeline holds its driver code in memory for the run (some 150 to 200
/// KB of the host's and 70 KB of the card's each, measured on an RX 7800 XT
/// for larp-amd).
const DRAWN_CAP: usize = 6000;
/// Sessions an entry of the drawn list stays without being drawn again.
const DRAWN_AGE: u32 = 10;

/// The stages a record names, by their number in it.
const STAGES: [&str; 8] = ["vertex", "pixel", "domain", "hull", "geometry", "compute", "amplification", "mesh"];

/// The input layout's subobject type: the one whose data is pointers.
const INPUT_LAYOUT: u32 = 12;

/// One creation, taken down while the title's description is read.
pub(crate) struct Record {
    /// Per shader: its stage's number, then its container hash.
    shaders: Vec<u8>,
    count: u8,
    /// The subobjects of a stream, each as its type, its length and its
    /// data; `None` for a description that is no stream.
    state: Option<Vec<u8>>,
}

impl Record {
    pub(crate) fn new(stream: bool) -> Record {
        Record { shaders: Vec::new(), count: 0, state: stream.then(Vec::new) }
    }

    pub(crate) fn shader(&mut self, s: &Shader) {
        let (Some(stage), Ok(hash)) = (STAGES.iter().position(|&n| n == s.stage), u64::from_str_radix(&s.hash, 16))
        else {
            return;
        };
        self.shaders.push(stage as u8);
        self.shaders.extend_from_slice(&hash.to_le_bytes());
        self.count += 1;
    }

    /// Takes down a subobject the graphics state read.
    ///
    /// # Safety
    /// `at` points at a whole subobject of type `kind`, `size` bytes long.
    pub(crate) unsafe fn subobject(&mut self, kind: u32, at: *const u8, size: usize) {
        let Some(state) = &mut self.state else { return };
        let mut data = Vec::new();
        if kind == INPUT_LAYOUT {
            // SAFETY: an input layout's description lies at +8; its
            // elements and their names are the title's, alive for the call.
            unsafe {
                let layout = at.add(8).cast::<D3D12_INPUT_LAYOUT_DESC>().read_unaligned();
                if layout.pInputElementDescs.is_null() {
                    return;
                }
                let elements = std::slice::from_raw_parts(layout.pInputElementDescs, layout.NumElements as usize);
                data.extend_from_slice(&layout.NumElements.to_le_bytes());
                for e in elements {
                    let name = CStr::from_ptr(e.SemanticName.0.cast()).to_bytes();
                    data.extend_from_slice(&(name.len() as u32).to_le_bytes());
                    data.extend_from_slice(name);
                    for field in [
                        e.SemanticIndex,
                        e.Format.0 as u32,
                        e.InputSlot,
                        e.AlignedByteOffset,
                        e.InputSlotClass.0 as u32,
                        e.InstanceDataStepRate,
                    ] {
                        data.extend_from_slice(&field.to_le_bytes());
                    }
                }
            }
        } else {
            // SAFETY: the caller's subobject; its data begins at +4.
            data.extend_from_slice(unsafe { std::slice::from_raw_parts(at.add(4), size.saturating_sub(4)) });
        }
        state.extend_from_slice(&kind.to_le_bytes());
        state.extend_from_slice(&(data.len() as u32).to_le_bytes());
        state.extend_from_slice(&data);
    }

    fn body(&self) -> Vec<u8> {
        let mut body = vec![self.count];
        body.extend_from_slice(&self.shaders);
        body.push(u8::from(self.state.is_some()));
        body.extend_from_slice(self.state.as_deref().unwrap_or_default());
        body
    }
}

/// This run's creations: their keys and their shaders' hashes, and what
/// of them is not looked up in the files yet (records by key, containers
/// by hash); and the pipelines a draw asked a quad mask variant of.
#[derive(Default)]
struct Noted {
    keys: HashSet<String>,
    fresh: Vec<(String, Vec<u8>)>,
    shaders: HashSet<String>,
    fresh_shaders: Vec<(String, Vec<u8>)>,
    quads: HashSet<String>,
    fresh_quads: Vec<String>,
    drawn: HashSet<String>,
    fresh_drawn: Vec<String>,
}

static NOTED: Mutex<Option<Noted>> = Mutex::new(None);

/// The title created the pipeline with `key`, described by `record`, of
/// `shaders`: put aside for the next save, with the containers of its
/// shaders, if this run has not seen the key. Nothing is kept without a
/// cache folder.
pub(crate) fn note(key: &str, record: &Record, shaders: &[Arc<Shader>]) {
    if super::blobs::dir().is_none() {
        return;
    }
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Noted::default);
    if noted.keys.insert(key.to_owned()) {
        noted.fresh.push((key.to_owned(), record.body()));
        for s in shaders {
            if noted.shaders.insert(s.hash.clone()) {
                noted.fresh_shaders.push((s.hash.clone(), s.container.clone()));
            }
        }
    }
}

/// A draw asked for the quad mask variant of the pipeline with `key`.
pub(crate) fn note_quad(key: &str) {
    if super::blobs::dir().is_none() {
        return;
    }
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Noted::default);
    if noted.quads.insert(key.to_owned()) {
        noted.fresh_quads.push(key.to_owned());
    }
}

/// A draw asked for the graphics pipeline with `key` (its first ask in
/// this run, `make::ready`).
pub(crate) fn note_drawn(key: &str) {
    if super::blobs::dir().is_none() {
        return;
    }
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Noted::default);
    if noted.drawn.insert(key.to_owned()) {
        noted.fresh_drawn.push(key.to_owned());
    }
}

/// Whether anything waits for a save.
pub(crate) fn waiting() -> bool {
    NOTED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|n| {
        !n.fresh.is_empty() || !n.fresh_shaders.is_empty() || !n.fresh_quads.is_empty() || !n.fresh_drawn.is_empty()
    })
}

/// The files as the saves of this run know them: the keys of the list's
/// records, the hashes of the stored containers, each file's length up to
/// its last whole record, and the pipelines with a quad mask variant.
struct Disk {
    // Keep ownership as long as we cache append offsets. Another process
    // must re-read both files after acquiring the lock for the first time.
    _writer: std::fs::File,
    keys: HashSet<String>,
    whole: u64,
    shaders: HashSet<String>,
    shaders_whole: u64,
    quads: HashSet<String>,
    // A previous writer may have appended after our startup prewarm read.
    drawn: (Vec<(String, u32)>, u32),
    /// The drawn list was written anew this run. Later saves append.
    drawn_rewritten: bool,
}

static DISK: Mutex<Option<Disk>> = Mutex::new(None);

#[allow(clippy::incompatible_msrv)] // As in cache_gc, the repo pins Rust 1.98.1.
fn writer(dir: &Path) -> std::io::Result<std::fs::File> {
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("created.lock"))?;
    lock.try_lock()?;
    Ok(lock)
}

// Only a genuinely absent file starts at offset zero. A transient read
// error must never cause the next append to truncate a valid cache.
fn existing(path: &Path) -> std::io::Result<Vec<u8>> {
    match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        other => other,
    }
}

fn open_disk(dir: &Path) -> std::io::Result<Disk> {
    let writer = writer(dir)?;
    let (records, whole) = parse(&existing(&dir.join(FILE))?);
    let (stored, shaders_whole) = parse_shaders(&existing(&dir.join(SHADERS_FILE))?);
    Ok(Disk {
        _writer: writer,
        keys: records.iter().map(Listed::key).collect(),
        whole,
        shaders: stored.into_keys().collect(),
        shaders_whole,
        quads: quads_checked_at(dir).0,
        drawn: drawn_list(&String::from_utf8_lossy(&existing(&dir.join(DRAWN_FILE))?), DRAWN_CAP, DRAWN_AGE),
        drawn_rewritten: false,
    })
}

/// Writes `bodies`, each behind its length, at `whole` of the file at
/// `path` (behind `tag` in a new file); the file's length then.
fn append(path: &Path, whole: u64, tag: &[u8; 8], bodies: &[(String, Vec<u8>)]) -> std::io::Result<u64> {
    let mut out = Vec::new();
    if whole == 0 {
        out.extend_from_slice(tag);
    }
    for (_, body) in bodies {
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
    }
    let mut file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    file.set_len(whole)?;
    file.seek(SeekFrom::End(0))?;
    file.write_all(&out)?;
    file.sync_data()?;
    Ok(whole + out.len() as u64)
}

/// Appends what was put aside and the files lack: the containers first,
/// so that the list names no shader the store has not. How many creations
/// it wrote and how many the list holds then; `None` with no cache folder
/// or nothing put aside. What a failed write leaves unwritten is put aside
/// again.
pub(crate) fn save() -> Option<std::io::Result<(usize, usize)>> {
    let dir = super::blobs::dir()?;
    // Held over the writes: one save at a time.
    let mut disk = DISK.lock().unwrap_or_else(|e| e.into_inner());
    if disk.is_none() {
        if !waiting() {
            return None;
        }
        // Acquire before draining NOTED. On contention the pending records
        // stay queued and can be saved on a later sweep.
        match open_disk(dir) {
            Ok(opened) => *disk = Some(opened),
            Err(e) => return Some(Err(e)),
        }
    }
    let disk = disk.as_mut()?;
    let (fresh, fresh_shaders, fresh_quads, fresh_drawn) = {
        let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        let noted = noted.as_mut()?;
        (
            std::mem::take(&mut noted.fresh),
            std::mem::take(&mut noted.fresh_shaders),
            std::mem::take(&mut noted.fresh_quads),
            std::mem::take(&mut noted.fresh_drawn),
        )
    };
    if fresh.is_empty() && fresh_shaders.is_empty() && fresh_quads.is_empty() && fresh_drawn.is_empty() {
        return None;
    }
    let new_shaders: Vec<_> = fresh_shaders.into_iter().filter(|(hash, _)| !disk.shaders.contains(hash)).collect();
    let new: Vec<_> = fresh.into_iter().filter(|(key, _)| !disk.keys.contains(key)).collect();
    let new_quads: Vec<_> = fresh_quads.into_iter().filter(|key| !disk.quads.contains(key)).collect();
    // Each pipeline once a run (`note_drawn`), listed already or not: its
    // line with this session's number keeps it from ageing.
    let new_drawn = fresh_drawn;
    let put_back = |new_shaders, new, new_quads: Vec<String>, new_drawn: Vec<String>| {
        if let Some(noted) = NOTED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            noted.fresh_shaders.extend::<Vec<_>>(new_shaders);
            noted.fresh.extend::<Vec<_>>(new);
            noted.fresh_quads.extend(new_quads);
            noted.fresh_drawn.extend(new_drawn);
        }
    };
    if !new_shaders.is_empty() {
        match append(&dir.join(SHADERS_FILE), disk.shaders_whole, SHADERS_TAG, &new_shaders) {
            Ok(whole) => {
                disk.shaders_whole = whole;
                disk.shaders.extend(new_shaders.into_iter().map(|(hash, _)| hash));
            }
            Err(e) => {
                put_back(new_shaders, new, new_quads, new_drawn);
                return Some(Err(e));
            }
        }
    }
    if !new.is_empty() {
        if disk.whole == 0 {
            // A fresh creation list starts without the world's second batch:
            // drop any marker left from an older list that was removed.
            let _ = std::fs::remove_file(dir.join(WORLD_REACHED_FILE));
        }
        match append(&dir.join(FILE), disk.whole, TAG, &new) {
            Ok(whole) => disk.whole = whole,
            Err(e) => {
                put_back(Vec::new(), new, new_quads, new_drawn);
                return Some(Err(e));
            }
        }
    }
    let count = new.len();
    disk.keys.extend(new.into_iter().map(|(key, _)| key));
    if !new_quads.is_empty() {
        let written = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(QUADS_FILE)).and_then(|mut file| {
            file.write_all(new_quads.iter().map(|key| format!("{key}\n")).collect::<String>().as_bytes())
        });
        match written {
            Ok(()) => disk.quads.extend(new_quads),
            Err(e) => {
                put_back(Vec::new(), Vec::new(), new_quads, new_drawn);
                return Some(Err(e));
            }
        }
    }
    if !new_drawn.is_empty() {
        let (kept, session) = &disk.drawn;
        let lines = |entries: &mut dyn Iterator<Item = (&str, u32)>| {
            entries.map(|(key, session)| format!("{key} {session}\n")).collect::<String>()
        };
        let fresh_lines = lines(&mut new_drawn.iter().map(|key| (key.as_str(), *session)));
        // The run's first write puts the aged and capped list in place of
        // the file (whole, then renamed over it), and this session's lines
        // behind it; later writes append. A line a kill cut short is a key
        // no pipeline has, read and ignored.
        let written = if disk.drawn_rewritten {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(DRAWN_FILE))
                .and_then(|mut f| f.write_all(fresh_lines.as_bytes()))
        } else {
            let mut text = lines(&mut kept.iter().map(|(key, session)| (key.as_str(), *session)));
            text.push_str(&fresh_lines);
            super::cache_gc::write_atomic(&dir.join(DRAWN_FILE), text.as_bytes())
        };
        match written {
            Ok(()) => {
                tracing::info!(
                    new = new_drawn.len(),
                    kept_from_earlier_sessions = kept.len(),
                    session,
                    rewritten = !disk.drawn_rewritten,
                    "pipelines: the ones draws asked for are listed for the next start (LARP_KEEP_DRAWN)"
                );
                disk.drawn_rewritten = true;
            }
            Err(e) => {
                put_back(Vec::new(), Vec::new(), Vec::new(), new_drawn);
                return Some(Err(e));
            }
        }
    }
    Some(Ok((count, disk.keys.len())))
}

/// The keys of the graphics pipelines draws of earlier runs asked for
/// ([`DRAWN_FILE`], aged and capped) and this session's number.
pub(crate) fn drawn() -> (HashSet<String>, u32) {
    let (kept, session) = drawn_kept();
    (kept.iter().map(|(key, _)| key.clone()).collect(), *session)
}

/// The drawn list as this run read it once ([`drawn_list`]): what it
/// keeps, and this session's number.
fn drawn_kept() -> &'static (Vec<(String, u32)>, u32) {
    static KEPT: OnceLock<(Vec<(String, u32)>, u32)> = OnceLock::new();
    KEPT.get_or_init(|| {
        let text = super::blobs::dir()
            .and_then(|dir| std::fs::read_to_string(dir.join(DRAWN_FILE)).ok())
            .unwrap_or_default();
        drawn_list(&text, DRAWN_CAP, DRAWN_AGE)
    })
}

/// The entries of a drawn list's `text` to keep, each key with the last
/// session it was drawn in, the most recently drawn first: those drawn in
/// the last `age` sessions, at most `cap`. This session is one past the
/// highest number in the text; a line with no number counts as this
/// session.
fn drawn_list(text: &str, cap: usize, age: u32) -> (Vec<(String, u32)>, u32) {
    let lines: Vec<(&str, Option<u32>)> = text
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let key = parts.next()?;
            Some((key, parts.next().and_then(|n| n.parse::<u32>().ok())))
        })
        .collect();
    let session = lines.iter().filter_map(|&(_, n)| n).max().unwrap_or(0).saturating_add(1);
    // Each key's last session and its last line.
    let mut last: HashMap<&str, (u32, usize)> = HashMap::new();
    for (at, &(key, n)) in lines.iter().enumerate() {
        let n = n.unwrap_or(session);
        let entry = last.entry(key).or_insert((n, at));
        *entry = (entry.0.max(n), at);
    }
    let mut kept: Vec<(&str, u32, usize)> = last
        .into_iter()
        .filter(|&(_, (n, _))| session - n.min(session) <= age)
        .map(|(key, (n, at))| (key, n, at))
        .collect();
    kept.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));
    kept.truncate(cap);
    (kept.into_iter().map(|(key, n, _)| (key.to_owned(), n)).collect(), session)
}

/// Walks the whole stored shader containers in `bytes`, yielding each
/// container's full blake3 hash and borrowed bytes, and returns the byte
/// length up to the end of the last whole record (0 if the header is missing).
fn visit_shaders<'a>(bytes: &'a [u8], mut f: impl FnMut(blake3::Hash, &'a [u8])) -> u64 {
    if !bytes.starts_with(SHADERS_TAG) {
        return 0;
    }
    let mut at = Reader(&bytes[SHADERS_TAG.len()..]);
    let mut whole = SHADERS_TAG.len();
    while let Some(container) = at.u32().and_then(|len| at.bytes(len as usize)) {
        whole += 4 + container.len();
        f(blake3::hash(container), container);
    }
    whole as u64
}

/// The stored containers of a file's bytes by their hash as logged, and
/// the length up to the last whole one.
fn parse_shaders(bytes: &[u8]) -> (HashMap<String, Vec<u8>>, u64) {
    let mut stored = HashMap::new();
    let whole = visit_shaders(bytes, |full, container| {
        stored.insert(full.to_hex()[..16].to_owned(), container.to_vec());
    });
    (stored, whole)
}

/// Raw bytes of `SHADERS_FILE` from the blob directory (empty if missing).
pub(crate) fn container_bytes() -> Vec<u8> {
    let Some(dir) = super::blobs::dir() else {
        return Vec::new();
    };
    std::fs::read(dir.join(SHADERS_FILE)).unwrap_or_default()
}

/// The listed thread owns this index. Many recipes name the same shader: a
/// repeat should neither hash its bytes again nor contend with live creations.
pub(crate) struct ListedShaders<'a>(HashMap<String, (blake3::Hash, &'a [u8], Option<Arc<super::Shader>>)>);

impl<'a> ListedShaders<'a> {
    /// Indexes whole shader records in `bytes`, returning the index and whether
    /// `bytes` was non-empty and parsed cleanly to EOF (required by `cache_gc`).
    pub(crate) fn new(bytes: &'a [u8]) -> (Self, bool) {
        let mut entries = HashMap::new();
        let whole = visit_shaders(bytes, |full, container| {
            entries.insert(full.to_hex()[..16].to_owned(), (full, container, None));
        });
        let complete = !entries.is_empty() && whole == bytes.len() as u64;
        (Self(entries), complete)
    }

    pub(crate) fn resolve(&mut self, stage: &'static str, short: &str) -> Option<Arc<super::Shader>> {
        let (full, bytes, held) = self.0.get_mut(short)?;
        Some(held.get_or_insert_with(|| super::shader_hashed(stage, bytes, *full)).clone())
    }
}

#[cfg(test)]
fn containers_checked_at(dir: &Path) -> (HashMap<String, Vec<u8>>, u64, bool) {
    let Ok(bytes) = std::fs::read(dir.join(SHADERS_FILE)) else {
        return (HashMap::new(), 0, false);
    };
    let len = bytes.len() as u64;
    let (stored, whole) = parse_shaders(&bytes);
    let complete = !stored.is_empty() && whole == len;
    (stored, len, complete)
}

/// The keys of the pipelines a draw of some run asked a quad mask variant of.
pub(crate) fn quads() -> HashSet<String> {
    let Some(dir) = super::blobs::dir() else { return HashSet::new() };
    quads_checked_at(dir).0
}

/// The quad-mask keys and whether `quad-pipelines.txt` was either absent or
/// read cleanly as UTF-8 without I/O errors.
pub(crate) fn quads_checked() -> (HashSet<String>, bool) {
    let Some(dir) = super::blobs::dir() else {
        return (HashSet::new(), false);
    };
    quads_checked_at(dir)
}

fn quads_checked_at(dir: &Path) -> (HashSet<String>, bool) {
    match std::fs::read_to_string(dir.join(QUADS_FILE)) {
        Ok(listed) => (
            listed.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect(),
            true,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (HashSet::new(), true),
        Err(_) => (HashSet::new(), false),
    }
}

/// One creation read back from the file.
pub(crate) struct Listed {
    /// Stage and container hash, as `Shader` has them.
    pub(crate) shaders: Vec<(&'static str, String)>,
    /// A stream's subobjects, type and data; `None` if it was no stream.
    state: Option<Vec<(u32, Vec<u8>)>>,
}

impl Listed {
    /// The graphics state the title's call made of these subobjects.
    pub(crate) fn graphics(&self) -> Option<Box<GraphicsState>> {
        let mut graphics = Box::new(GraphicsState::default());
        for (kind, data) in self.state.as_ref()? {
            if *kind == INPUT_LAYOUT {
                let Some((names, elements)) = input_layout(data) else { continue };
                let layout =
                    D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: elements.as_ptr(), NumElements: elements.len() as u32 };
                let mut subobject = [0u64; 3];
                subobject[0] = u64::from(*kind);
                // SAFETY: the layout fits at +8 of the 24 bytes; the state
                // copies the elements and their names (`names` and
                // `elements` live until after the call).
                unsafe {
                    subobject.as_mut_ptr().cast::<u8>().add(8).cast::<D3D12_INPUT_LAYOUT_DESC>().write_unaligned(layout);
                    graphics.read(*kind, subobject.as_ptr().cast());
                }
                drop(names);
            } else {
                // The type, then the data as the title had it at +4; the
                // room of the largest subobject, so a short record reads
                // zeros.
                let mut subobject = [0u8; 4 + 336];
                subobject[..4].copy_from_slice(&kind.to_le_bytes());
                let len = data.len().min(336);
                subobject[4..4 + len].copy_from_slice(&data[..len]);
                // SAFETY: a whole subobject of any type the state reads.
                unsafe { graphics.read(*kind, subobject.as_ptr()) };
            }
        }
        Some(graphics)
    }

    /// The key the title pipeline has across runs (`make::key_of`).
    pub(crate) fn key(&self) -> String {
        super::make::key_of(self.shaders.iter().map(|(stage, hash)| (*stage, hash.as_str())), self.graphics().as_deref())
    }
}

/// An input layout's names and elements from a record's data.
fn input_layout(data: &[u8]) -> Option<(Vec<CString>, Vec<D3D12_INPUT_ELEMENT_DESC>)> {
    let mut at = Reader(data);
    let count = at.u32()?;
    let mut names = Vec::new();
    let mut fields = Vec::new();
    for _ in 0..count {
        let len = at.u32()? as usize;
        names.push(CString::new(at.bytes(len)?).ok()?);
        fields.push([at.u32()?, at.u32()?, at.u32()?, at.u32()?, at.u32()?, at.u32()?]);
    }
    let elements = names
        .iter()
        .zip(fields)
        .map(|(name, f)| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(name.as_ptr().cast()),
            SemanticIndex: f[0],
            Format: DXGI_FORMAT(f[1] as i32),
            InputSlot: f[2],
            AlignedByteOffset: f[3],
            InputSlotClass: D3D12_INPUT_CLASSIFICATION(f[4] as i32),
            InstanceDataStepRate: f[5],
        })
        .collect();
    Some((names, elements))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(taken)
    }

    fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }

    fn u32(&mut self) -> Option<u32> {
        self.bytes(4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.bytes(8).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes)
    }
}

/// One record's body.
fn listed(body: &[u8]) -> Option<Listed> {
    let mut at = Reader(body);
    let mut shaders = Vec::new();
    for _ in 0..at.u8()? {
        let stage = *STAGES.get(usize::from(at.u8()?))?;
        shaders.push((stage, format!("{:016x}", at.u64()?)));
    }
    let state = match at.u8()? {
        0 => None,
        _ => {
            let mut state = Vec::new();
            while !at.0.is_empty() {
                let kind = at.u32()?;
                let len = at.u32()? as usize;
                state.push((kind, at.bytes(len)?.to_vec()));
            }
            Some(state)
        }
    };
    Some(Listed { shaders, state })
}

/// The records of a file's bytes, and the length up to the last whole one
/// (0 for a file of another tag, or none).
fn parse(bytes: &[u8]) -> (Vec<Listed>, u64) {
    let mut records = Vec::new();
    if !bytes.starts_with(TAG) {
        return (records, 0);
    }
    let mut at = Reader(&bytes[TAG.len()..]);
    let mut whole = TAG.len();
    while let Some(record) = at.u32().and_then(|len| Some((len, at.bytes(len as usize)?))).and_then(|(len, body)| {
        listed(body).map(|l| (len, l))
    }) {
        whole += 4 + record.0 as usize;
        records.push(record.1);
    }
    (records, whole as u64)
}

/// Every creation the file holds, its byte length, and whether the file
/// existed, was non-empty and parsed whole to EOF.
pub(crate) fn list_checked() -> (Vec<Listed>, u64, bool) {
    let Some(dir) = super::blobs::dir() else {
        return (Vec::new(), 0, false);
    };
    list_checked_at(dir)
}

fn list_checked_at(dir: &Path) -> (Vec<Listed>, u64, bool) {
    let Ok(bytes) = std::fs::read(dir.join(FILE)) else {
        return (Vec::new(), 0, false);
    };
    let len = bytes.len() as u64;
    let (records, whole) = parse(&bytes);
    let complete = !records.is_empty() && whole == len;
    (records, len, complete)
}

/// Records that the title finished building its world render phases
/// (`make::wait_until_all_made`) after a successful save, binding the marker
/// to the creation list, shader store, and quad-variant list sizes.
pub(crate) fn mark_world_reached() {
    let Some(dir) = super::blobs::dir() else { return };
    mark_world_reached_at(dir);
}

fn mark_world_reached_at(dir: &Path) {
    let Ok(list_meta) = std::fs::metadata(dir.join(FILE)) else { return };
    let Ok(shaders_meta) = std::fs::metadata(dir.join(SHADERS_FILE)) else { return };
    if list_meta.len() <= TAG.len() as u64 || shaders_meta.len() <= SHADERS_TAG.len() as u64 {
        return;
    }
    let has_quads = std::fs::metadata(dir.join(QUADS_FILE)).is_ok_and(|m| m.len() > 0);
    let text = format!(
        "bytes={}\nshaders_bytes={}\nhas_quads={}\n",
        list_meta.len(),
        shaders_meta.len(),
        u8::from(has_quads)
    );
    let _ = super::cache_gc::write_atomic(&dir.join(WORLD_REACHED_FILE), text.as_bytes());
}

/// Whether a previous run reached the world and the exact snapshot replayed
/// here (`list_bytes`, `shaders_bytes`, `has_quads`) meets or exceeds it.
pub(crate) fn world_reached_for_snapshot(list_bytes: u64, shaders_bytes: u64, has_quads: bool) -> bool {
    let Some(dir) = super::blobs::dir() else { return false };
    world_reached_at(dir, list_bytes, shaders_bytes, has_quads)
}

fn world_reached_at(dir: &Path, list_bytes: u64, shaders_bytes: u64, has_quads: bool) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join(WORLD_REACHED_FILE)) else {
        return false;
    };
    let mut min_bytes = None;
    let mut min_shaders_bytes = None;
    let mut expects_quads = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("bytes=") {
            min_bytes = v.parse::<u64>().ok();
        } else if let Some(v) = line.strip_prefix("shaders_bytes=") {
            min_shaders_bytes = v.parse::<u64>().ok();
        } else if let Some(v) = line.strip_prefix("has_quads=") {
            expects_quads = v == "1";
        }
    }
    let (Some(min_bytes), Some(min_shaders_bytes)) = (min_bytes, min_shaders_bytes) else {
        return false;
    };
    if min_bytes <= TAG.len() as u64 || min_shaders_bytes <= SHADERS_TAG.len() as u64 {
        return false;
    }
    if expects_quads && !has_quads {
        return false;
    }
    list_bytes >= min_bytes && shaders_bytes >= min_shaders_bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn keys(list: &[(String, u32)]) -> Vec<&str> {
        list.iter().map(|(key, _)| key.as_str()).collect()
    }

    #[test]
    fn drawn_list_reads_lines_of_the_first_builds_as_this_session() {
        // The first builds wrote the key alone; blank lines and a line a
        // kill cut short (a key without its number) read as keys.
        let (kept, session) = drawn_list("aaa\n\nbbb\nccc\n", DRAWN_CAP, DRAWN_AGE);
        assert_eq!(session, 1);
        assert_eq!(kept.len(), 3);
        assert!(kept.iter().all(|&(_, n)| n == 1));
        // Mixed: unnumbered lines count as the session after the highest.
        let (kept, session) = drawn_list("aaa 3\nbbb\nccc 2 \n  ddd   1\neee x\n", DRAWN_CAP, DRAWN_AGE);
        assert_eq!(session, 4);
        let get = |k: &str| kept.iter().find(|(key, _)| key == k).map(|&(_, n)| n);
        assert_eq!(get("aaa"), Some(3));
        assert_eq!(get("bbb"), Some(4));
        assert_eq!(get("ccc"), Some(2));
        assert_eq!(get("ddd"), Some(1));
        assert_eq!(get("eee"), Some(4));
        assert_eq!(drawn_list("", DRAWN_CAP, DRAWN_AGE), (Vec::new(), 1));
    }

    #[test]
    fn drawn_list_keeps_a_key_by_its_last_session() {
        let (kept, session) = drawn_list("aaa 1\nbbb 2\naaa 5\nbbb 1\n", DRAWN_CAP, DRAWN_AGE);
        assert_eq!(session, 6);
        assert_eq!(kept, vec![("aaa".to_owned(), 5), ("bbb".to_owned(), 2)]);
    }

    #[test]
    fn drawn_list_drops_entries_not_drawn_for_more_than_its_age() {
        // Session 13: drawn in 3 (10 sessions ago) stays, in 2 (11 ago) goes.
        let text = "old 2\nedge 3\nnew 12\n";
        let (kept, session) = drawn_list(text, DRAWN_CAP, 10);
        assert_eq!(session, 13);
        assert_eq!(keys(&kept), ["new", "edge"]);
        // Drawn again since: its later line keeps it.
        let (kept, _) = drawn_list("old 2\nnew 12\nold 11\n", DRAWN_CAP, 10);
        assert_eq!(keys(&kept), ["new", "old"]);
    }

    #[test]
    fn drawn_list_caps_at_the_most_recently_drawn() {
        let mut text = String::new();
        for i in 0..10 {
            text.push_str(&format!("s1-{i} 1\n"));
        }
        for i in 0..10 {
            text.push_str(&format!("s2-{i} 2\n"));
        }
        let (kept, session) = drawn_list(&text, 15, DRAWN_AGE);
        assert_eq!(session, 3);
        assert_eq!(kept.len(), 15);
        // All of session 2, then session 1's later lines.
        assert!(kept[..10].iter().all(|(key, n)| key.starts_with("s2-") && *n == 2));
        assert_eq!(keys(&kept[10..]), ["s1-9", "s1-8", "s1-7", "s1-6", "s1-5"]);
        // The real cap, and a list written back reads the same.
        let mut many = String::new();
        for i in 0..(DRAWN_CAP + 500) {
            many.push_str(&format!("k{i} {}\n", 1 + i / 1000));
        }
        let (kept, session) = drawn_list(&many, DRAWN_CAP, DRAWN_AGE);
        assert_eq!(kept.len(), DRAWN_CAP);
        assert_eq!(session, 8);
        let written: String = kept.iter().map(|(key, n)| format!("{key} {n}\n")).collect();
        let (again, session_again) = drawn_list(&written, DRAWN_CAP, DRAWN_AGE);
        assert_eq!(session_again, session);
        let mut a = kept.clone();
        let mut b = again;
        a.sort();
        b.sort();
        assert_eq!(a, b);
    }

    fn temp(what: &str) -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "larp-created-{}-{}-{what}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_one_writer_can_cache_offsets_and_the_next_opens_the_latest_file() {
        let dir = temp("writers");
        let first = open_disk(&dir).unwrap();
        assert_eq!(first.whole, 0);
        assert!(matches!(open_disk(&dir), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
        let path = dir.join(FILE);
        assert!(existing(&path).unwrap().is_empty());
        std::fs::write(&path, TAG).unwrap();
        std::fs::write(dir.join(DRAWN_FILE), b"recent 3\n").unwrap();
        drop(first);
        let next = open_disk(&dir).unwrap();
        assert_eq!(next.whole, TAG.len() as u64);
        assert_eq!(next.drawn, (vec![("recent".to_string(), 3)], 4));
        assert_eq!(existing(&path).unwrap(), TAG);
        assert!(existing(&dir).is_err());
        drop(next);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn checked_parsers_reject_missing_empty_and_truncated_files() {
        let dir = temp("checked");
        assert!(!list_checked_at(&dir).2);
        assert!(!containers_checked_at(&dir).2);
        assert!(quads_checked_at(&dir).1, "absent quad file is valid before first quad draw");

        // Corrupt (non-UTF-8) quad-pipelines.txt must fail completeness.
        std::fs::write(dir.join(QUADS_FILE), [0xff, 0xfe, b'\n']).unwrap();
        assert!(!quads_checked_at(&dir).1);
        std::fs::write(dir.join(QUADS_FILE), "0123456789abcdef0123456789abcdef\n").unwrap();
        let (quads, quads_ok) = quads_checked_at(&dir);
        assert!(quads_ok);
        assert_eq!(quads.len(), 1);

        // One valid record: 1 compute shader, no stream state.
        let mut body = vec![1u8, 5u8];
        body.extend_from_slice(&0x0123_4567_89ab_cdef_u64.to_le_bytes());
        body.push(0);
        let mut bytes = TAG.to_vec();
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&body);
        std::fs::write(dir.join(FILE), &bytes).unwrap();
        let (records, len, ok) = list_checked_at(&dir);
        assert!(ok);
        assert_eq!(len, bytes.len() as u64);
        assert_eq!(records.len(), 1);

        // Trailing truncated bytes must fail completeness.
        let mut truncated = bytes.clone();
        truncated.extend_from_slice(&[10, 0, 0, 0, 1, 2]);
        std::fs::write(dir.join(FILE), &truncated).unwrap();
        assert!(!list_checked_at(&dir).2);

        // Valid shader store vs truncated shader store.
        let mut sbytes = SHADERS_TAG.to_vec();
        let blob = b"shader-container";
        sbytes.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        sbytes.extend_from_slice(blob);
        std::fs::write(dir.join(SHADERS_FILE), &sbytes).unwrap();
        assert!(containers_checked_at(&dir).2);

        sbytes.extend_from_slice(&[99, 0, 0, 0, 1]);
        std::fs::write(dir.join(SHADERS_FILE), &sbytes).unwrap();
        assert!(!containers_checked_at(&dir).2);
        let (mut torn_idx, torn_ok) = ListedShaders::new(&sbytes);
        assert!(!torn_ok, "torn shader store must remain untrusted for cache GC");
        let live = super::super::shader("pixel", blob);
        assert!(torn_idx.resolve("pixel", "not-present").is_none());
        for _ in 0..2 {
            assert!(Arc::ptr_eq(&live, &torn_idx.resolve("pixel", &live.hash).unwrap()));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn world_reached_marker_checks_list_shaders_and_quads_snapshot() {
        let dir = temp("world");
        assert!(!world_reached_at(&dir, 100, 100, true));

        let mut list = TAG.to_vec();
        list.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let mut shaders = SHADERS_TAG.to_vec();
        shaders.extend_from_slice(&[9, 10, 11, 12]);
        std::fs::write(dir.join(FILE), &list).unwrap();
        std::fs::write(dir.join(SHADERS_FILE), &shaders).unwrap();
        std::fs::write(dir.join(QUADS_FILE), "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n").unwrap();
        mark_world_reached_at(&dir);

        let ll = list.len() as u64;
        let sl = shaders.len() as u64;
        assert!(world_reached_at(&dir, ll, sl, true));
        assert!(!world_reached_at(&dir, ll - 1, sl, true), "smaller list rejected");
        assert!(!world_reached_at(&dir, ll, sl - 1, true), "smaller shader store rejected");
        assert!(!world_reached_at(&dir, ll, sl, false), "missing quads rejected when expected");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
