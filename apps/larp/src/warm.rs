//! Prepare the gameplay caches without mapping the title or opening a window.
use anyhow::{Context, Result, ensure};
use larp_shader::{Container, FourCC, HwStage, native_programs};
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::path::PathBuf;

fn settings_file(cfg: &larp_core::Config) -> Option<PathBuf> {
    if let Some(game) = &cfg.game_dir {
        let manifest = std::fs::read_to_string(game.join("MicrosoftGame.config")).unwrap_or_default();
        let id = larp_hle::runtime::Title::from_manifest(&manifest).id;
        return Some(cfg.data_dir.join(format!("{id:08X}/settings.ini")));
    }

    // Recorded recipes can be replayed without the game folder. Only infer
    // a title when there is exactly one settings file under a title ID.
    let mut files = std::fs::read_dir(&cfg.data_dir).ok()?.filter_map(|entry| {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let id = name.to_str()?;
        if id.len() != 8 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let path = entry.path().join("settings.ini");
        path.is_file().then_some(path)
    });
    let first = files.next()?;
    if files.next().is_some() {
        eprintln!("warm: multiple titles, using shader defaults. Set LARP_GAME_DIR to select a title.");
        return None;
    }
    Some(first)
}

fn compute(bytes: &[u8]) -> Option<&[u8]> {
    let c = Container::parse(bytes).ok()?;
    let part = c.part(FourCC::DXIL)?;
    // The title can strip LLVM bitcode. Require both the program kind and
    // the actual native stage, including for embedded raw containers.
    if part.data.get(2..4)? != 5u16.to_le_bytes() {
        return None;
    }
    let programs = native_programs(part.data).ok()?;
    (programs.len() == 1 && programs[0].stage == HwStage::Cs && !larp_shader::spill::is_spilled(&programs[0])).then(|| &bytes[..c.size])
}

pub fn run(from_game: bool, jobs: NonZeroUsize, limit: Option<NonZeroUsize>) -> Result<()> {
    use larp_hle::modules::d3d12x;
    ensure!(jobs.get() <= 16, "use at most 16 jobs");
    let cfg = larp_core::Config::load()?;
    if let Some(path) = settings_file(&cfg) {
        larp_hle::settings::warm_shader_settings(&path);
    }
    let mut seeds = Vec::new();
    if from_game {
        let game = cfg.game_dir.as_ref().context("set LARP_GAME_DIR to the local game folder")?;
        let mut seen = HashSet::new();
        'files: for file in ["shaders.rpf", "game_scarlett_master.exe"] {
            let path = game.join(file);
            if !path.try_exists()? {
                continue;
            }
            ensure!(path.metadata()?.len() <= crate::shader::MAX_FILE, "{} exceeds scan limit", path.display());
            let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            for source in crate::shader::sources(&bytes) {
                let Some(data) = source.bytes() else { continue };
                let Some(code) = compute(&data) else { continue };
                if seen.insert(blake3::hash(code)) {
                    seeds.push(code.to_vec());
                    if limit.is_some_and(|n| seeds.len() == n.get()) {
                        break 'files;
                    }
                }
            }
        }
        ensure!(!seeds.is_empty(), "no supported compute containers found in {}", game.display());
    }
    d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?, cfg.cache_subdir("pipelines")?, crate::stamp::SHORT);
    d3d12x::shader_replace::open().map_err(anyhow::Error::msg)?;
    d3d12x::warm_pipelines(seeds, jobs.get(), limit.map(NonZeroUsize::get)).map_err(anyhow::Error::msg)
}

#[test]
fn rejects_empty_or_incomplete_compute_input() {
    assert!(compute(&[]).is_none());
    assert!(compute(b"DXBC").is_none());
    assert!(compute(&[0; 128]).is_none());
}
