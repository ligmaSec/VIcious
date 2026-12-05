//! Native PlayStation 5 (DualSense) controller picture and Scaleform button
//! prompt replacement, configured via `LARP_DUALSENSE_ICONS_PATH` (falling back
//! to `VICTORY_DUALSENSE_ICONS_PATH`).
//!
//! When pointed at a directory containing:
//! - `platform.ttpf`: redirects title opens/queries of `...\data\ttdb\ui\platform.ttpf`
//!   so the Settings controller diagram renders a DualSense instead of an Xbox pad.
//! - `platform_ps5.input_icons.gfx`: replaces the zlib-inflated Scaleform
//!   `platform_xbsx.input_icons` movie in `dstorage` so on-screen prompts show
//!   PlayStation icons.
//!
//! Both files are optional and validated before use; if unset, missing, or
//! invalid, the title keeps its stock Xbox assets.
//!
//! `LARP_DUALSENSE_ICONS` (falling back to `VICTORY_DUALSENSE_ICONS`) decides
//! whether they are used: `1` always, `0` never, and `auto` (the default)
//! only when a DualSense or DualShock 4 is connected the first time the title
//! loads one of these assets. The title loads them once, so a controller
//! plugged in later takes effect at the next start.

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const MAX_MOVIE_BYTES: usize = 512 * 1024;
const XBOX_MOVIE_MARKER: &[u8] = b"platform_xbsx.input_icons";
const TTPF_SUFFIX: &[u8] = br"\data\ttdb\ui\platform.ttpf";

struct Icons {
    ttpf_wide: Option<Vec<u16>>,
    gfx: Option<Vec<u8>>,
}

static ICONS: LazyLock<Icons> = LazyLock::new(load_icons);
static TTPF_LOGGED: AtomicUsize = AtomicUsize::new(0);
static GFX_LOGGED: AtomicUsize = AtomicUsize::new(0);
static TOO_BIG_LOGGED: AtomicBool = AtomicBool::new(false);

fn icons_dir_from_env() -> Option<PathBuf> {
    let raw = std::env::var_os("LARP_DUALSENSE_ICONS_PATH")
        .filter(|v| !v.is_empty())
        .or_else(|| {
            std::env::var_os("VICTORY_DUALSENSE_ICONS_PATH").filter(|v| !v.is_empty())
        })?;
    let trimmed = raw.to_string_lossy();
    let trimmed = trimmed.trim().trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return None;
    }
    Some(PathBuf::from(trimmed))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    On,
    Auto,
}

/// `0` is off, `1` is on, and anything else (including unset) is `auto`.
fn parse_mode(raw: Option<&str>) -> Mode {
    match raw.map(str::trim) {
        Some("0") => Mode::Off,
        Some("1") => Mode::On,
        _ => Mode::Auto,
    }
}

fn mode_from_env() -> Mode {
    let raw = std::env::var("LARP_DUALSENSE_ICONS")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("VICTORY_DUALSENSE_ICONS").ok());
    parse_mode(raw.as_deref())
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn is_xbox_icon_movie(data: &[u8]) -> bool {
    data.len() >= 4
        && data.len() <= MAX_MOVIE_BYTES
        && &data[..4] == b"GFX*"
        && contains_subslice(data, XBOX_MOVIE_MARKER)
}

fn is_platform_ttpf_wide(path: &[u16]) -> bool {
    if path.len() < TTPF_SUFFIX.len() {
        return false;
    }
    let tail = &path[path.len() - TTPF_SUFFIX.len()..];
    tail.iter().zip(TTPF_SUFFIX.iter()).all(|(&ch, &want)| {
        let Ok(mut b) = u8::try_from(ch) else {
            return false;
        };
        if b == b'/' {
            b = b'\\';
        } else {
            b = b.to_ascii_lowercase();
        }
        b == want
    })
}

fn read_bounded_gfx(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    if let Ok(meta) = file.metadata()
        && (meta.len() < 4 || meta.len() > MAX_MOVIE_BYTES as u64)
    {
        return Ok(None);
    }
    let mut buf = Vec::new();
    file.take(MAX_MOVIE_BYTES as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > MAX_MOVIE_BYTES || !is_xbox_icon_movie(&buf) {
        return Ok(None);
    }
    Ok(Some(buf))
}

fn encode_windows_path(path: &Path) -> Vec<u16> {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut wide: Vec<u16> = abs
        .as_os_str()
        .encode_wide()
        .map(|c| if c == u16::from(b'/') { u16::from(b'\\') } else { c })
        .collect();
    const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    if wide.len() >= 248 && !wide.starts_with(&VERBATIM) {
        let mut prefixed = Vec::with_capacity(wide.len() + 4);
        prefixed.extend_from_slice(&VERBATIM);
        prefixed.extend_from_slice(&wide);
        wide = prefixed;
    }
    wide.push(0);
    wide
}

fn load_icons_from_dir(dir: &Path) -> Icons {
    let gfx_path = dir.join("platform_ps5.input_icons.gfx");
    let gfx = match read_bounded_gfx(&gfx_path) {
        Ok(Some(bytes)) => Some(bytes),
        Ok(None) => {
            tracing::warn!(
                path = %gfx_path.display(),
                "ps5 icons: invalid converted GFX movie; keeping Xbox icons"
            );
            None
        }
        Err(e) => {
            tracing::warn!(
                path = %gfx_path.display(),
                %e,
                "ps5 icons: missing platform_ps5.input_icons.gfx; keeping Xbox icons"
            );
            None
        }
    };

    let ttpf_path = dir.join("platform.ttpf");
    let ttpf_wide = ttpf_path.is_file().then(|| encode_windows_path(&ttpf_path));

    if gfx.is_some() || ttpf_wide.is_some() {
        tracing::info!(
            dir = %dir.display(),
            gfx_bytes = gfx.as_ref().map_or(0, Vec::len),
            platform_ttpf = ttpf_wide.is_some(),
            "ps5 icons: active"
        );
    }

    Icons { ttpf_wide, gfx }
}

fn load_icons() -> Icons {
    let stock = Icons {
        ttpf_wide: None,
        gfx: None,
    };
    let Some(dir) = icons_dir_from_env() else {
        return stock;
    };
    match mode_from_env() {
        Mode::On => load_icons_from_dir(&dir),
        Mode::Off => {
            tracing::info!("ps5 icons: off (LARP_DUALSENSE_ICONS=0); keeping Xbox icons");
            stock
        }
        Mode::Auto => match larp_loader::sony_pad::connected_kind() {
            Some(kind) => {
                tracing::info!(kind = kind.name(), "ps5 icons: Sony controller connected");
                load_icons_from_dir(&dir)
            }
            None => {
                tracing::info!(
                    "ps5 icons: no DualSense or DualShock 4 connected; keeping Xbox icons \
                     (LARP_DUALSENSE_ICONS=1 forces PlayStation icons)"
                );
                stock
            }
        },
    }
}

/// If `path` targets `\data\ttdb\ui\platform.ttpf` and a PS5 override exists,
/// returns the NUL-terminated host wide path to open instead.
pub(crate) fn ttpf_override(path: &[u16]) -> Option<Vec<u16>> {
    if !is_platform_ttpf_wide(path) {
        return None;
    }
    let wide = ICONS.ttpf_wide.as_ref()?;
    if TTPF_LOGGED.fetch_add(1, Ordering::Relaxed) < 4 {
        tracing::info!("ps5 icons: redirected platform.ttpf to DualSense controller picture");
    }
    Some(wide.clone())
}

/// Inspects a freshly zlib-inflated `dstorage` buffer; if it is the Xbox
/// Scaleform input-icon movie and a converted PS5 movie is loaded, replaces
/// `out` in place (zero-filling any trailing slack) and returns `out.len()`.
pub(crate) fn maybe_replace_gfx(out: &mut [u8], written: usize) -> usize {
    let check_len = written.min(out.len());
    if !is_xbox_icon_movie(&out[..check_len]) {
        return written;
    }
    let Some(gfx) = ICONS.gfx.as_deref() else {
        return written;
    };
    replace_gfx_slice(out, written, gfx)
}

fn replace_gfx_slice(out: &mut [u8], written: usize, gfx: &[u8]) -> usize {
    if out.len() < gfx.len() {
        if !TOO_BIG_LOGGED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                gfx_bytes = gfx.len(),
                slot_bytes = out.len(),
                "ps5 icons: converted GFX larger than destination slot; keeping Xbox icons"
            );
        }
        return written;
    }
    out[..gfx.len()].copy_from_slice(gfx);
    if out.len() > gfx.len() {
        out[gfx.len()..].fill(0);
    }
    if GFX_LOGGED.fetch_add(1, Ordering::Relaxed) < 4 {
        tracing::info!(
            gfx_bytes = gfx.len(),
            slot_bytes = out.len(),
            "ps5 icons: replaced platform_xbsx.input_icons"
        );
    }
    out.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_u16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn matches_platform_ttpf_case_and_slash_insensitive() {
        assert!(is_platform_ttpf_wide(&to_u16(
            r"G:\data\ttdb\ui\platform.ttpf"
        )));
        assert!(is_platform_ttpf_wide(&to_u16(
            r"G:/DATA/TTDB/UI/Platform.TTPF"
        )));
        assert!(is_platform_ttpf_wide(&to_u16(
            r"\\?\G:\data\ttdb\ui\platform.ttpf"
        )));
        assert!(!is_platform_ttpf_wide(&to_u16(
            r"G:\data\ttdb\ui\other.ttpf"
        )));
        assert!(!is_platform_ttpf_wide(&to_u16("platform.ttpf")));
    }

    #[test]
    fn mode_defaults_to_auto() {
        assert_eq!(parse_mode(None), Mode::Auto);
        assert_eq!(parse_mode(Some("")), Mode::Auto);
        assert_eq!(parse_mode(Some("auto")), Mode::Auto);
        assert_eq!(parse_mode(Some(" 1 ")), Mode::On);
        assert_eq!(parse_mode(Some("0")), Mode::Off);
    }

    #[test]
    fn identifies_xbox_icon_movie() {
        let mut good = b"GFX*\x00\x00".to_vec();
        good.extend_from_slice(b"platform_xbsx.input_icons");
        assert!(is_xbox_icon_movie(&good));

        let mut wrong_magic = b"CFX*\x00\x00".to_vec();
        wrong_magic.extend_from_slice(b"platform_xbsx.input_icons");
        assert!(!is_xbox_icon_movie(&wrong_magic));

        assert!(!is_xbox_icon_movie(b"GFX*something_else"));
    }

    #[test]
    fn replaces_and_zero_pads_when_fits() {
        let mut slot = vec![0xAA; 40];
        let mut gfx = b"GFX*".to_vec();
        gfx.extend_from_slice(b"platform_xbsx.input_icons");
        let n = replace_gfx_slice(&mut slot, 32, &gfx);
        assert_eq!(n, 40);
        assert_eq!(&slot[..gfx.len()], gfx.as_slice());
        assert!(slot[gfx.len()..].iter().all(|&b| b == 0));
    }

    #[test]
    fn preserves_original_when_too_large() {
        let mut slot = vec![0x55; 16];
        let gfx = vec![0x11; 32];
        let n = replace_gfx_slice(&mut slot, 16, &gfx);
        assert_eq!(n, 16);
        assert!(slot.iter().all(|&b| b == 0x55));
    }
}
