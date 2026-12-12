//! The title's GPU culling chain never runs without its pipelines
//! (`LARP_CULL_FIRST`, on by default; `0`/`off`/`false`/`no` disables it).
//! Adapted from `skuza-oss/vodka` (GPL-3.0-or-later, originally ported from
//! DILIH's `DILIH_CULL_FIRST` / `cullwatch`).
//!
//! Each frame the title builds a depth pyramid (`CS_InitDepthPyramid3x3`,
//! `CS_DepthPyramid2`/`4`, `PS_DownsampleMinDepth`), resets its indirect
//! counts (`CS_InitBatchCullDispatchArgs`, `CS_BatchCullInitArgs`,
//! `CS_InitTotalCulledMeshlets`, `CS_ClearCulledMeshletOffsets`,
//! `CS_AllocBatchCSCullOutput`), and culls (`CS_BatchCullMeshlets` and its
//! variants, `CS_Prop_`/`Tree_`/`Grass_`/`Slod_`/`Simple_BatchCull`,
//! `CS_Visibility`, `CS_CullMaskPass`) into the buffers its indirect mesh
//! dispatches read. Dropping any one of those passes leaves subsequent draws
//! reading another frame's counts, causing foliage and world objects to
//! flicker in and out. Pipelines containing one of these programs therefore
//! wait in full to finish compiling even when `waits_for_all()` is off, and
//! `LARP_SKIP_PIPELINES` never skips them.

use std::sync::OnceLock;

/// The program name carried in a shader container (`group:Name_hash`, followed
/// by `_Wrapped`), scanning past any shorter false `_Wrapped` sequence.
pub(crate) fn program_name(container: &[u8]) -> Option<&str> {
    const END: &[u8] = b"_Wrapped";
    let mut offset = 0;
    while let Some(rel) = container[offset..].windows(END.len()).position(|w| w == END) {
        let at = offset + rel;
        let start = container[..at]
            .iter()
            .rposition(|&b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b':'))
            .map_or(0, |i| i + 1);
        if at - start >= 4 {
            return std::str::from_utf8(&container[start..at]).ok();
        }
        offset = at + END.len();
    }
    None
}

/// A program name stripped of its `group:` prefix and 8-hex-digit `_hash` suffix.
fn bare(name: &str) -> &str {
    let name = name.rsplit(':').next().unwrap_or(name);
    match name.rsplit_once('_') {
        Some((head, tail)) if tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_hexdigit()) => head,
        _ => name,
    }
}

/// Whether the program named `name` builds the depth pyramid, resets culling
/// counts, or performs culling.
pub(crate) fn in_chain(name: &str) -> bool {
    let n = bare(name);
    let has = |s: &str| n.contains(s);
    has("DepthPyramid")
        || has("DownsampleMinDepth")
        || has("HiZ")
        || has("Hiz")
        || has("BatchCull")
        || has("CullMeshlets")
        || has("CulledMeshlet")
        || has("BatchCSCull")
        || has("BatchNoCull")
        || has("CullMaskPass")
        || n == "CS_Visibility"
}

/// Whether a `stage` shader container belongs to the culling chain (compute
/// and pixel stages only).
pub(crate) fn of_container(stage: &str, container: &[u8]) -> bool {
    matches!(stage, "compute" | "pixel") && program_name(container).is_some_and(in_chain)
}

fn parse_enabled(value: Option<&str>) -> bool {
    value.map_or(true, |v| {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

/// `LARP_CULL_FIRST` (on by default; `0`/`off`/`false`/`no` disables).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_enabled(std::env::var("LARP_CULL_FIRST").ok().as_deref());
        tracing::info!(
            on,
            "culling: culling-chain pipelines wait to finish and are never skipped (LARP_CULL_FIRST)"
        );
        on
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_read_from_the_container() {
        assert_eq!(
            program_name(b"\0\x01billboard_nobump:CS_RaytracingResolve_a56bfb9c_Wrapped\0"),
            Some("billboard_nobump:CS_RaytracingResolve_a56bfb9c")
        );
        assert_eq!(
            program_name(b"\0ab_Wrapped\0grp:CS_Tree_BatchCull_0123abcd_Wrapped\0"),
            Some("grp:CS_Tree_BatchCull_0123abcd")
        );
        assert_eq!(program_name(b"nothing here"), None);
        assert_eq!(program_name(b"\0abc_Wrapped"), None);
    }

    #[test]
    fn the_chain_is_known_by_name() {
        for n in [
            "g:CS_InitDepthPyramid3x3_0123abcd",
            "CS_DepthPyramid4",
            "PS_DownsampleMinDepth",
            "CS_InitBatchCullDispatchArgs",
            "CS_BatchCullInitArgs",
            "CS_InitTotalCulledMeshlets",
            "CS_ClearCulledMeshletOffsets",
            "CS_AllocBatchCSCullOutput",
            "x:CS_BatchCullMeshlets_Prev_deadbeef",
            "CS_Tree_BatchCull",
            "CS_Visibility",
            "CS_Visibility_1234abcd",
            "CS_CullMaskPass",
        ] {
            assert!(in_chain(n), "{n}");
        }
        for n in [
            "CS_LodBlend",
            "CS_RaytracingResolve",
            "PS_Visibility2",
            "CS_Tonemap_0123abcd",
        ] {
            assert!(!in_chain(n), "{n}");
        }
        assert!(of_container("compute", b"a:CS_Tree_BatchCull_0123abcd_Wrapped"));
        assert!(of_container("pixel", b"a:PS_DownsampleMinDepth_0123abcd_Wrapped"));
        assert!(!of_container("vertex", b"a:CS_Tree_BatchCull_0123abcd_Wrapped"));
        assert!(!of_container("mesh", b"a:CS_Tree_BatchCull_0123abcd_Wrapped"));
    }

    #[test]
    fn env_parsing_defaults_on_and_honors_disable_values() {
        assert!(parse_enabled(None));
        assert!(parse_enabled(Some("")));
        assert!(parse_enabled(Some("1")));
        assert!(parse_enabled(Some("on")));
        for off in ["0", "off", "OFF", " false ", "No"] {
            assert!(!parse_enabled(Some(off)), "{off}");
        }
    }
}
