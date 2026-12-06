//! Opt-in title-queue submission counters; observations, not GPU timings.
use std::{collections::BTreeMap, sync::{Mutex, OnceLock}, time::Duration};
use crate::object::This;
#[derive(Default)]
struct Counts { submits: u64, lists: u64, buffer: u64, bytes: u64, resource: u64, texture: u64 }
#[derive(Default)]
struct State { queues: BTreeMap<(usize, u32), Counts>, internal_lists: u64, internal_copies: u64, internal_bytes: u64 }
static STATE: OnceLock<Mutex<State>> = OnceLock::new();
static ENABLED: OnceLock<bool> = OnceLock::new();
pub(crate) fn enabled() -> bool {
    *ENABLED.get_or_init(|| {
        let on = std::env::var_os("LARP_TRANSFER_STATS").is_some_and(|v| v == "1");
        if on {
            STATE.get_or_init(Default::default);
            if let Err(e) = std::thread::Builder::new().name("transfer-stats".into()).spawn(|| loop {
                std::thread::sleep(Duration::from_secs(10));
                let snapshot = {
                    let mut state = STATE.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
                    std::mem::take(&mut *state)
                };
                let queues = snapshot.queues.iter().map(|((id, kind), c)| format!("{id:#x}/kind{kind}:submit={} lists={} buf={} buf_bytes={} resource={} texture={}", c.submits,c.lists,c.buffer,c.bytes,c.resource,c.texture)).collect::<Vec<_>>().join("; ");
                tracing::info!("transfer stats 10s: title=[{}] internal_copy_lists={} internal_copies={} internal_bytes={} (calls and recorded commands; not GPU completion)", queues, snapshot.internal_lists, snapshot.internal_copies, snapshot.internal_bytes);
            }) { tracing::warn!(error = %e, "transfer stats: reporter thread could not start"); }
        }
        on
    })
}
pub(crate) fn submitted(id: usize, kind: u32, lists: &[This]) {
    if !enabled() { return; }
    let mut counts = [0u64; 4];
    for &list in lists { for (sum, n) in counts.iter_mut().zip(crate::list::transfer_counts(list)) { *sum = sum.saturating_add(n); } }
    let mut state = STATE.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
    let c = state.queues.entry((id, kind)).or_default();
    c.submits += 1; c.lists += lists.len() as u64; c.buffer += counts[0]; c.bytes += counts[1]; c.resource += counts[2]; c.texture += counts[3];
}
pub(crate) fn internal_copy(copies: u64, bytes: u64) {
    if !enabled() { return; }
    let mut state = STATE.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
    state.internal_lists += 1; state.internal_copies += copies; state.internal_bytes += bytes;
}
