//! Installs the live Scaleform button prompt hooks (`Extensions::getEdgeAAMode`
//! detour + `URLBuilder::BuildURL` vtable slot replacement).

pub fn install(blake3_hex: &str, base: usize, image_size: usize) {
    let Some(offsets) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.prompt_movies) else {
        tracing::debug!("hook: prompt movies have no entry for this build; using dstorage fallback");
        return;
    };
    // SAFETY: `base` is the mapped and bound title image of `image_size` bytes,
    // verified by its build hash, and no title thread runs yet.
    match unsafe { larp_hle::modules::prompts::install_hooks(base, image_size, &offsets) } {
        Ok(()) => tracing::info!(
            "hook: live dynamic button prompt hooks placed (getEdgeAAMode + URLBuilder)"
        ),
        Err(e) => tracing::warn!(
            "hook: live prompt hooks not placed ({e}); using dstorage fallback"
        ),
    }
}
