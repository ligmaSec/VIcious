//! Offline replay using the same host, translator, bindings, replacements and
//! blob keys as a first draw. No live pipeline queue or title data writes.
use super::{blobs, created, make::Pending};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

#[derive(Default)]
struct Batch {
    recipes: Vec<Arc<Pending>>,
    keys: HashSet<String>,
}

impl Batch {
    fn insert(&mut self, p: Arc<Pending>) {
        if self.keys.insert(p.key().to_owned()) {
            self.recipes.push(p);
        }
    }

    fn recorded(&mut self, limit: usize) -> Result<(), String> {
        if self.recipes.len() >= limit || !created::has_recipe_file().map_err(|e| e.to_string())? {
            return Ok(());
        }
        let (list, _, complete) = created::list_checked();
        let data = created::container_bytes();
        let (mut store, intact) = created::ListedShaders::new(&data);
        let (quads, read) = created::quads_checked();
        if !complete || !intact || !read {
            return Err("unreadable or partial local pipeline catalogue, no replay".into());
        }
        // Match the startup queue's target sets. A draw can select a quad
        // mask even if this particular permutation has never faded before.
        let targets: HashSet<_> = list.iter().filter(|r| quads.contains(&r.key()))
            .filter_map(|r| Some(r.graphics()?.target_set())).collect();
        for row in list {
            if self.recipes.len() >= limit {
                break;
            }
            let shaders = row.shaders.iter().map(|(stage, name)| store.resolve(stage, name))
                .collect::<Option<Vec<_>>>().ok_or("missing shader in the local pipeline catalogue")?;
            let state = row.graphics();
            let quad = state.as_ref().is_some_and(|g| targets.contains(&g.target_set()));
            let p = Arc::new(Pending::new(shaders, state));
            self.insert(p.clone());
            if quad && self.recipes.len() < limit {
                self.insert(Arc::new(Pending::quad_of(&p)));
            }
        }
        Ok(())
    }
}

/// Standalone command only. `compute` holds complete native compute containers.
/// Recorded graphics state always comes from this user's gameplay cache.
pub fn warm_pipelines(compute: Vec<Vec<u8>>, jobs: usize, limit: Option<usize>) -> Result<(), String> {
    if !(1..=16).contains(&jobs) || limit == Some(0) {
        return Err("expected 1-16 workers and a positive limit".into());
    }
    if std::env::var_os("LARP_SKIP_PIPELINES").is_some_and(|s| !s.is_empty()) {
        return Err("unset LARP_SKIP_PIPELINES before preparing the full cache".into());
    }
    let limit = limit.unwrap_or(usize::MAX);
    let mut batch = Batch::default();
    for code in compute {
        batch.insert(Arc::new(Pending::new(vec![super::shader("compute", &code)], None)));
        if batch.recipes.len() == limit {
            break;
        }
    }
    let discovered = batch.recipes.len();
    batch.recorded(limit)?;
    let total = batch.recipes.len();
    if total == 0 {
        return Err("no recorded pipelines yet, use warm --from-game to prepare compute shaders".into());
    }
    crate::host::host().ok_or("no D3D12 host available")?;
    println!("Preparing {total} unique pipelines ({discovered} from game files)");
    let queue = Mutex::new(batch.recipes.into_iter());
    let done = AtomicUsize::new(0);
    let stalled = AtomicBool::new(false);
    let refused = AtomicUsize::new(0);
    let result = std::thread::scope(|scope| -> Result<(), String> {
        for i in 0..jobs.min(total) {
            let mut worker = std::thread::Builder::new().name(format!("warm-{i}"));
            if let Some(size) = super::make::worker_stack() {
                worker = worker.stack_size(size);
            }
            worker.spawn_scoped(scope, || {
                loop {
                    let Some(p) = queue.lock().unwrap_or_else(|e| e.into_inner()).next() else { break };
                    if stalled.load(Relaxed) || !blobs::offline_room() {
                        stalled.store(true, Relaxed);
                        break;
                    }
                    if !p.offline() {
                        refused.fetch_add(1, Relaxed);
                    }
                    let n = done.fetch_add(1, Relaxed) + 1;
                    if n % 1000 == 0 {
                        println!("Processed {n} of {total}");
                    }
                }
            }).map_err(|e| e.to_string())?;
        }
        Ok(())
    });
    let flushed = blobs::finish_offline();
    let failed = refused.load(Relaxed);
    let [compiled, loaded, _, _] = super::host_counts();
    println!("Processed {} of {total}, compiled {compiled}, loaded {loaded}, refused {failed}", done.load(Relaxed));
    result?;
    flushed?;
    if stalled.load(Relaxed) {
        return Err("pipeline cache writer stalled".into());
    }
    if failed > 0 {
        return Err(format!("{failed} pipeline recipes were refused"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offline_deduplicates_before_counting_the_limit() {
        let mut batch = Batch::default();
        for _ in 0..2 {
            batch.insert(Arc::new(Pending::new(Vec::new(), None)));
        }
        assert_eq!(batch.recipes.len(), 1);
        assert!(batch.recorded(1).is_ok());
        assert!(warm_pipelines(Vec::new(), 0, None).is_err());
        assert!(warm_pipelines(Vec::new(), 1, Some(0)).is_err());
    }
}
