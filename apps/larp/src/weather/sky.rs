//! Optional A/B for the two seasonal rain entries that share the
//! scattered-clouds sky. Leave the precipitation path entirely alone.

use super::{At, Catalog, Snapshot, get, in_table, snapshot, trial_clock, weather_tables_ready};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, VirtualQuery};

static CHECKED: AtomicUsize = AtomicUsize::new(0);

pub(super) fn reset() {
    CHECKED.store(0, Ordering::Relaxed);
}

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_WEATHER_RAIN_SKY").as_deref() == Ok("1"))
}

fn mapped(start: usize, len: usize, write: bool) -> bool {
    if start == 0 || !start.is_multiple_of(8) {
        return false;
    }
    let mut m = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: query only, with a full-size output structure.
    let bytes = unsafe { VirtualQuery(start as *const _, &mut m, size_of_val(&m)) };
    bytes == size_of_val(&m)
        && m.State == MEM_COMMIT
        && (m.Protect == PAGE_READWRITE || (!write && m.Protect == PAGE_READONLY))
        && start.checked_add(len).is_some_and(|end| end <= (m.BaseAddress as usize).saturating_add(m.RegionSize))
}

pub(super) fn inactive(s: &Snapshot) -> bool {
    s.free_roam() && !matches!(s.prev, 60 | 61) && !matches!(s.next, 60 | 61)
}

/// # Safety
/// The title owns the tables throughout the update. Validate dimensions,
/// mapping, both names, the dry alias and both replacements before writing.
unsafe fn change(c: Catalog) -> Option<bool> {
    if (c.type_count, c.sky_count, c.info_count) != (168, 25, 26)
        || (c.type_len, c.sky_len, c.info_len) != (168, 25, 26)
        || !mapped(c.types, 168 * 0x38, true)
        || !mapped(c.skies, 25 * 0x170, false)
        || !mapped(c.infos, 26 * 0x28, false)
    {
        return None;
    }
    let entry = |n: usize| c.types + n * 0x38;
    let key = |addr| unsafe { get::<u32>(addr) };
    let ptr = |addr| unsafe { get::<usize>(addr) };
    let forecast = |i| {
        let p = ptr(entry(i) + 0x30);
        in_table(p, c.infos, 26, 0x28).then(|| key(p))
    };
    let sky = |i| {
        let p = ptr(entry(i) + 0x28);
        in_table(p, c.skies, 25, 0x170).then_some(p)
    };
    let dry = sky(59)?;
    if key(entry(59)) != 0x84af_b8dc || forecast(59)? != 0x7e85_4040 || key(dry) != 0x6c98_f28e {
        return None;
    }
    let mut replacements = [0; 2];
    let mut changed = false;
    for (i, id, base, name) in [(60, 0x42e1_b4e4, 7, 0x995c_7f44), (61, 0x29fe_df36, 12, 0xe726_79d5)] {
        let src = sky(base)?;
        let old = sky(i)?;
        if key(entry(i)) != id || forecast(i)? != name || key(entry(base)) != name
            || ptr(entry(base) + 0x30) != 0 || key(src) != name || (old != dry && old != src)
        {
            return None;
        }
        changed |= old != src;
        replacements[i - 60] = src;
    }
    if changed {
        for (i, src) in replacements.into_iter().enumerate() {
            // SAFETY: aligned, writable, inactive entries in the checked table.
            unsafe { AtomicUsize::from_ptr((entry(i + 60) + 0x28) as *mut usize) }.store(src, Ordering::Release);
        }
    }
    Some(changed)
}

/// # Safety
/// Only on the update thread with the exact title image loaded.
pub(super) unsafe fn step(t: &At) {
    let addr = t.g(t.w.globals.catalog);
    let types = unsafe { get::<Catalog>(addr).types };
    if types == 0 || CHECKED.load(Ordering::Relaxed) == types {
        return;
    }
    if !trial_clock(&unsafe { get(t.g(t.w.globals.clock)) }) || !unsafe { weather_tables_ready(t) } {
        return;
    }
    unsafe { t.lock_mutex() };
    let c = unsafe { get::<Catalog>(addr) };
    let result = if c.types == types && inactive(&unsafe { snapshot(t) }) {
        let result = unsafe { change(c) };
        CHECKED.store(types, Ordering::Relaxed);
        Some(result)
    } else {
        None
    };
    unsafe { t.unlock_mutex() };
    match result {
        Some(Some(changed)) => tracing::info!(changed, "weather: sky trial #60 Drizzle 995c7f44, #61 Shower e72679d5, precipitation unchanged"),
        Some(None) => tracing::warn!("weather: sky trial skipped, catalog did not match or was not writable"),
        None => {
            static NOTE: std::sync::Once = std::sync::Once::new();
            NOTE.call_once(|| tracing::info!("weather: sky trial pending until free roam with both rain types inactive"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_two_verified_sky_pointers_change() {
        let mut types = vec![[0usize; 7]; 168];
        let mut skies = vec![[0usize; 46]; 25];
        let mut infos = vec![[0usize; 5]; 26];
        let mut c = Catalog {
            type_count: 168, sky_count: 25, info_count: 26, type_len: 168, sky_len: 25, info_len: 26,
            types: types.as_mut_ptr() as usize, skies: skies.as_mut_ptr() as usize, infos: infos.as_mut_ptr() as usize,
            ..Catalog::default()
        };
        for (i, (id, name)) in [(0x84af_b8dc, 0x7e85_4040), (0x42e1_b4e4, 0x995c_7f44), (0x29fe_df36, 0xe726_79d5)].into_iter().enumerate() {
            types[59 + i][0] = id;
            types[59 + i][5] = c.skies;
            types[59 + i][6] = c.infos + i * 0x28;
            infos[i][0] = name;
            skies[i][0] = name;
        }
        skies[0][0] = 0x6c98_f28e;
        for (i, base) in [(1, 7), (2, 12)] {
            types[base][0] = skies[i][0];
            types[base][5] = c.skies + i * 0x170;
        }
        let mut expected = types.clone();
        c.sky_len -= 1;
        assert_eq!(unsafe { change(c) }, None);
        c.sky_len += 1;
        types[61][6] += 1;
        assert_eq!(unsafe { change(c) }, None);
        types[61][6] -= 1;
        skies[2][0] ^= 1;
        assert_eq!(unsafe { change(c) }, None);
        skies[2][0] ^= 1;
        assert_eq!(types, expected);
        expected[60][5] = types[7][5];
        expected[61][5] = types[12][5];
        assert_eq!(unsafe { change(c) }, Some(true));
        assert_eq!(types, expected);
        assert_eq!(unsafe { change(c) }, Some(false));
    }
}
