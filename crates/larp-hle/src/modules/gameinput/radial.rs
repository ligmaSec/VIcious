//! Title HUD/pause/modal/vehicle-seat state and quick-select wheel cursor.
//!
//! All title heap pointer reads (HUD manager, modal manager, ped/vehicle ECS)
//! execute **exclusively on the title's camera/UI thread** via
//! [`sample_on_title_thread`] and are published as lock-free atomics for the
//! background `gameinput` polling thread. This eliminates cross-thread races
//! against HUD/ECS allocations and teardown.

use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Instant;

use larp_game::hooks::HudWheel;

struct Installed {
    base: usize,
    hud: HudWheel,
}

static INSTALLED: OnceLock<Installed> = OnceLock::new();

/// Coherent atomic bitfield snapshot published by `sample_on_title_thread()`:
/// - bit 0: `radial_active`
/// - bit 1: `menu_or_paused`
/// - bits 2..=3: `VehicleSeat` (`0..=3`)
static STATE_BITS: AtomicU8 = AtomicU8::new(0);
/// Monotonic timestamp (ms since start, +1) of the most recent title-thread sample.
static LAST_SAMPLE_MS: AtomicU64 = AtomicU64::new(0);
/// Samples older than this (e.g. during cutscenes or loading screens when
/// `look_pull` stops running) expire so wheel/vehicle overrides never stick.
const SAMPLE_STALE_MS: u64 = 250;

fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

fn fresh_bits() -> Option<u8> {
    let last = LAST_SAMPLE_MS.load(Ordering::Acquire);
    if last == 0 || now_ms().saturating_sub(last) > SAMPLE_STALE_MS {
        return None;
    }
    Some(STATE_BITS.load(Ordering::Acquire))
}

/// The player's seat in a vehicle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum VehicleSeat {
    #[default]
    None = 0,
    Driver = 1,
    AircraftPilot = 2,
    Passenger = 3,
}

impl VehicleSeat {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Driver,
            2 => Self::AircraftPilot,
            3 => Self::Passenger,
            _ => Self::None,
        }
    }
}

/// Records the title image and HUD/ECS anchors. Call before title code runs.
pub fn install(base: usize, hud: HudWheel) {
    let _ = INSTALLED.set(Installed { base, hud });
}

/// Whether the quick-select wheel was open on a fresh title-thread sample.
pub fn active() -> bool {
    fresh_bits().is_some_and(|b| b & 1 != 0)
}

/// Whether a title frontend, pause, shop, or modal screen is active.
///
/// The static `.data` pause flags are always mapped and read via volatile loads
/// (even while camera updates are stopped); HUD/modal heap walks are sampled on
/// the title thread and combined while fresh.
pub fn menu_or_paused() -> bool {
    if let Some(i) = INSTALLED.get() {
        // SAFETY: `base` is the mapped title image; these are static .data globals.
        let static_paused = unsafe { static_pause_flags(i.base, &i.hud) };
        if static_paused {
            return true;
        }
    }
    fresh_bits().is_some_and(|b| b & 2 != 0)
}

/// The local player's vehicle seat from a fresh title-thread sample.
pub fn vehicle_seat() -> VehicleSeat {
    fresh_bits().map_or(VehicleSeat::None, |b| VehicleSeat::from_u8((b >> 2) & 3))
}

/// Samples HUD quick-select visibility, pause/menu/modal state, and vehicle
/// seat **on the title's own thread**, publishing one coherent atomic snapshot.
///
/// Returns `(radial_active, menu_or_paused)` for immediate use on the title thread.
pub fn sample_on_title_thread() -> (bool, bool) {
    let Some(i) = INSTALLED.get() else {
        return (false, false);
    };
    // SAFETY: called on the title's camera/UI thread where the HUD manager and
    // ECS tables are live; every pointer is checked before dereferencing.
    let (radial, paused, seat) = unsafe { sample_at(i.base, &i.hud) };
    let bits = u8::from(radial) | (u8::from(paused) << 1) | (((seat as u8) & 3) << 2);
    STATE_BITS.store(bits, Ordering::Release);
    LAST_SAMPLE_MS.store(now_ms(), Ordering::Release);
    (radial, paused)
}

fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

fn ptr_ok_aligned8(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 7) == 0
}

fn ptr_ok_u16(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 1) == 0
}

unsafe fn static_pause_flags(base: usize, hud: &HudWheel) -> bool {
    // SAFETY: static .data fields inside the mapped title image; volatile reads
    // prevent torn/hoisted caching across threads. `local_player` is checked
    // only for validity (never dereferenced here) so the landing/main menu is
    // recognized even while `look_pull` is not running.
    unsafe {
        let byte = |off: usize| std::ptr::read_volatile((base + off) as *const u8);
        let extra = std::ptr::read_volatile((base + hud.extra_pause) as *const u32);
        let player = std::ptr::read_volatile((base + hud.local_player) as *const u64);
        byte(hud.ui_frontend_active) != 0
            || byte(hud.user_pause) != 0
            || byte(hud.menu_pause) != 0
            || byte(hud.sys_pause) != 0
            || extra != 0
            || !ptr_ok(player)
    }
}

unsafe fn sample_at(base: usize, hud: &HudWheel) -> (bool, bool, VehicleSeat) {
    // SAFETY: title-thread reads of the validated build's globals and HUD/ECS tables.
    unsafe {
        if static_pause_flags(base, hud) {
            return (false, true, VehicleSeat::None);
        }
        let modal = ((base + hud.ui_modal_manager) as *const u64).read_unaligned();
        if ptr_ok(modal) && ((modal + 0x14) as *const u32).read_unaligned() != 0 {
            return (false, true, VehicleSeat::None);
        }
        let player = ((base + hud.local_player) as *const u64).read_unaligned();
        if !ptr_ok(player) {
            return (false, true, VehicleSeat::None);
        }
        let mut radial = false;
        let mgr = ((base + hud.ui_hud_mgr) as *const u64).read_unaligned();
        if ptr_ok_aligned8(mgr) {
            let entries = ((mgr + 0x20) as *const u64).read_unaligned();
            let count = ((mgr + 0x28) as *const u16).read_unaligned() as usize;
            if (1..=4096).contains(&count) && ptr_ok_aligned8(entries) {
                if hud_comp_visible(base, entries, count, hud.pause_menu, hud.std_state_vfn)
                    || hud_comp_visible(base, entries, count, hud.shop_menu, hud.std_state_vfn)
                {
                    return (false, true, VehicleSeat::None);
                }
                radial = hud_comp_visible(base, entries, count, hud.quick_select, hud.std_state_vfn);
            }
        }
        let seat = detect_vehicle_seat(base, hud, player);
        (radial, false, seat)
    }
}

/// One HUD component's visibility from the HUD manager's sorted 16-byte table.
unsafe fn hud_comp_visible(
    base: usize,
    entries: u64,
    count: usize,
    hash: u32,
    std_state_vfn: usize,
) -> bool {
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = entries + (mid * 16) as u64;
        // SAFETY: `mid < count` inside validated `entries` table on the title thread.
        let entry_hash = unsafe { (entry as *const u32).read_unaligned() };
        match entry_hash.cmp(&hash) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                // SAFETY: each pointer is checked before dereferencing.
                unsafe {
                    let comp = ((entry + 8) as *const u64).read_unaligned();
                    if !ptr_ok_aligned8(comp) {
                        return false;
                    }
                    let vtbl = (comp as *const u64).read_unaligned();
                    if !ptr_ok_aligned8(vtbl) {
                        return false;
                    }
                    let vfn = ((vtbl + 0x28) as *const u64).read_unaligned();
                    if vfn != (base + std_state_vfn) as u64 {
                        return false;
                    }
                    let state = ((comp + 0x3a) as *const u8).read();
                    if state != 2 {
                        return false;
                    }
                    let suppress = ((comp + 0x38) as *const u16).read_unaligned();
                    if suppress != 0 {
                        return false;
                    }
                    let vis = ((comp + 0x34) as *const u32).read_unaligned();
                    return (vis & 2) != 0 || (vis & 1) == 0;
                }
            }
        }
    }
    false
}

const ENTITY_TYPE_VEHICLE: u8 = 2;
const ENTITY_TYPE_PED: u8 = 3;
const INVALID_HANDLE_IDX: u32 = 0x0001_FFFF;
const MODEL_TYPE_MASK: u8 = 0x07;
const MODEL_TYPE_VEHICLE: u8 = 5;
const VEH_MODEL_TYPE_OFF: u64 = 0x1DC;
const VEH_TYPE_AIRCRAFT_MASK: u32 = 0x62;
const PED_COMP_VEH_ALT: usize = 0x46;
const PED_COMP_VEHICLE: usize = 0x47;
const PED_IN_VEHICLE_BIT: u32 = 0x20;
const GLOBAL_COMP_REG_STRIDE: usize = 0x238;
const VEH_SEAT_COMP_SLOT_OFF: usize = 0x77;

unsafe fn ecs_slot_ptr(
    ent_idx: usize,
    stride: usize,
    map: u64,
    pools: u64,
    comp_id: usize,
) -> Option<u64> {
    if ent_idx == INVALID_HANDLE_IDX as usize
        || !(1..=512).contains(&stride)
        || comp_id >= stride
        || !ptr_ok_u16(map)
        || !ptr_ok(pools)
    {
        return None;
    }
    // SAFETY: validated on the title thread.
    unsafe {
        let slot = (map as *const u16)
            .add(ent_idx * stride + comp_id)
            .read_unaligned();
        if slot == 0xFFFF {
            return None;
        }
        let pool_base = ((pools + (comp_id * 16) as u64) as *const u64).read_unaligned();
        let elem_size = ((pools + (comp_id * 16 + 8) as u64) as *const u64).read_unaligned();
        if !ptr_ok(pool_base) || !(1..=0x4_0000).contains(&elem_size) {
            return None;
        }
        let comp = pool_base.checked_add(u64::from(slot).checked_mul(elem_size)?)?;
        ptr_ok(comp).then_some(comp)
    }
}

unsafe fn ped_ecs_comp(base: usize, hud: &HudWheel, ped_handle: u32, comp_id: usize) -> Option<u64> {
    if (ped_handle & 0x003E_0000) != 0x0006_0000 {
        return None;
    }
    let ent_idx = (ped_handle & INVALID_HANDLE_IDX) as usize;
    // SAFETY: static ECS registry pointers inside the mapped title image.
    unsafe {
        let stride = ((base + hud.ped_component_stride) as *const u32).read_unaligned() as usize;
        let map = ((base + hud.ped_component_map) as *const u64).read_unaligned();
        let pools = ((base + hud.ped_component_pools) as *const u64).read_unaligned();
        ecs_slot_ptr(ent_idx, stride, map, pools, comp_id)
    }
}

unsafe fn ped_from_pool_ref(base: usize, hud: &HudWheel, ped_ref: u32) -> Option<u64> {
    let idx = ped_ref & INVALID_HANDLE_IDX;
    if idx == INVALID_HANDLE_IDX {
        return None;
    }
    // SAFETY: title-thread ped pool lookup with pointer/bounds checks.
    unsafe {
        let mut pool = ((base + hud.ped_pool) as *const u64).read_unaligned();
        if !ptr_ok(pool) {
            pool = ((base + hud.entity_pool_ped) as *const u64).read_unaligned();
        }
        if !ptr_ok(pool) {
            return None;
        }
        let storage = (pool as *const u64).read_unaligned();
        let elem_size = u64::from(((pool + 0x08) as *const u32).read_unaligned());
        let flags_ptr = ((pool + 0x28) as *const u64).read_unaligned();
        let occ_mask = ((pool + 0x30) as *const u32).read_unaligned();
        if !ptr_ok(storage)
            || !ptr_ok(flags_ptr)
            || occ_mask == 0
            || !(1..=0x4_0000).contains(&elem_size)
        {
            return None;
        }
        let flag = ((flags_ptr + u64::from(idx) * 4) as *const u32).read_unaligned();
        if (flag & occ_mask) != occ_mask || (flag & 0x07FE_0000) != (ped_ref & 0xFFFE_0000) {
            return None;
        }
        let ped = storage.checked_add(u64::from(idx).checked_mul(elem_size)?)?;
        (ptr_ok(ped) && ((ped + 0x30) as *const u8).read() == ENTITY_TYPE_PED).then_some(ped)
    }
}

unsafe fn detect_vehicle_seat(base: usize, hud: &HudWheel, player: u64) -> VehicleSeat {
    // SAFETY: title-thread read of local player's ped & vehicle ECS components.
    unsafe {
        if ((player + 0x30) as *const u8).read() != ENTITY_TYPE_PED {
            return VehicleSeat::None;
        }
        let ped_handle = ((player + 0x9C) as *const u32).read_unaligned();
        let mut veh = None;
        if let Some(c) = ped_ecs_comp(base, hud, ped_handle, PED_COMP_VEHICLE) {
            let flags = ((c + 0x10) as *const u32).read_unaligned();
            let v = ((c + 0x898) as *const u64).read_unaligned();
            if flags & PED_IN_VEHICLE_BIT != 0
                && ptr_ok(v)
                && ((v + 0x30) as *const u8).read() == ENTITY_TYPE_VEHICLE
            {
                veh = Some(v);
            }
        }
        if veh.is_none()
            && let Some(c) = ped_ecs_comp(base, hud, ped_handle, PED_COMP_VEH_ALT)
            && ((c + 0xDB2) as *const u8).read() & 1 != 0
        {
            let v = ((c + 0xDA0) as *const u64).read_unaligned();
            if ptr_ok(v) && ((v + 0x30) as *const u8).read() == ENTITY_TYPE_VEHICLE {
                veh = Some(v);
            }
        }
        let Some(veh) = veh else {
            return VehicleSeat::None;
        };
        let handle = ((veh + 0x9C) as *const u32).read_unaligned();
        if (handle & 0x003E_0000) != 0x0004_0000 {
            return VehicleSeat::Passenger;
        }
        let ent_idx = (handle & INVALID_HANDLE_IDX) as usize;
        let type_idx = ((handle >> 17) & 0x1F) as usize;
        let reg = base + hud.component_registry + type_idx * GLOBAL_COMP_REG_STRIDE;
        let stride = ((reg + 0x14) as *const u32).read_unaligned() as usize;
        let comp_slot = *((reg + VEH_SEAT_COMP_SLOT_OFF) as *const u8) as usize;
        if comp_slot == 0xFF {
            return VehicleSeat::Passenger;
        }
        let map = ((reg + 0x20) as *const u64).read_unaligned();
        let pools = ((reg + 0x30) as *const u64).read_unaligned();
        let Some(seat_comp) = ecs_slot_ptr(ent_idx, stride, map, pools, comp_slot) else {
            return VehicleSeat::Passenger;
        };
        let seats = seat_comp + 0x40;
        let driver_seat = *(seats as *const u8) as u64;
        if driver_seat > 0x0F {
            return VehicleSeat::Passenger;
        }
        let ped_ref = ((seats + 0x44 + driver_seat * 4) as *const u32).read_unaligned();
        if ped_from_pool_ref(base, hud, ped_ref) != Some(player) {
            return VehicleSeat::Passenger;
        }
        let model = (((veh & !0x0F) + 0x20) as *const u64).read_unaligned();
        if ptr_ok(model)
            && (((model + 0x99) as *const u8).read() & MODEL_TYPE_MASK) == MODEL_TYPE_VEHICLE
        {
            let kind = ((model + VEH_MODEL_TYPE_OFF) as *const u32).read_unaligned();
            if kind <= 6 && (VEH_TYPE_AIRCRAFT_MASK >> kind) & 1 != 0 {
                return VehicleSeat::AircraftPilot;
            }
        }
        VehicleSeat::Driver
    }
}

#[derive(Default)]
struct Cursor {
    initialized: bool,
    cx: f32,
    cy: f32,
}

static CURSOR: LazyLock<Mutex<Cursor>> = LazyLock::new(|| Mutex::new(Cursor::default()));

const WHEEL_DEADZONE: f32 = 0.28;
const WHEEL_MIN_DEFLECTION: f32 = 0.90;
const DEFAULT_WHEEL_SENS: f32 = 0.008;

static WHEEL_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let value = std::env::var("LARP_WHEEL_SENS")
        .or_else(|_| std::env::var("DARNER_WHEEL_SENS"))
        .ok()
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_WHEEL_SENS)
        .clamp(0.0005, 0.1);
    AtomicU32::new(value.to_bits())
});

pub fn sensitivity() -> f32 {
    f32::from_bits(WHEEL_SENS_BITS.load(Ordering::Relaxed))
}

/// Sets the wheel cursor's mouse sensitivity, from the F10 menu.
pub fn set_sensitivity(value: f32) {
    if value.is_finite() {
        WHEEL_SENS_BITS.store(value.clamp(0.0005, 0.1).to_bits(), Ordering::Relaxed);
    }
}

/// Advances the wheel cursor by this poll's raw mouse counts and returns the
/// right-stick deflection, or zeroes the cursor when the wheel is closed.
pub fn step(active: bool, dx: i32, dy: i32) -> (f32, f32) {
    let mut c = CURSOR.lock().unwrap_or_else(|e| e.into_inner());
    if !active {
        *c = Cursor::default();
        return (0.0, 0.0);
    }
    if !c.initialized {
        c.initialized = true;
        c.cx = 0.0;
        c.cy = 0.0;
        return (0.0, 0.0);
    }
    let sens = sensitivity();
    c.cx += dx as f32 * sens;
    c.cy -= dy as f32 * sens;
    let r = c.cx.hypot(c.cy);
    if r > 1.0 {
        c.cx /= r;
        c.cy /= r;
    }
    let r = c.cx.hypot(c.cy);
    if r < WHEEL_DEADZONE {
        (0.0, 0.0)
    } else {
        let out = r.clamp(WHEEL_MIN_DEFLECTION, 1.0);
        (c.cx / r * out, c.cy / r * out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_is_centred_on_open_then_deadzoned_and_clamped() {
        assert_eq!(step(false, 0, 0), (0.0, 0.0));
        assert_eq!(step(true, 100, 100), (0.0, 0.0), "first poll centres");
        let (x, y) = step(true, 10, 0);
        assert_eq!((x, y), (0.0, 0.0), "inside the dead zone");
        let (x, y) = step(true, 100, 0);
        assert!(x > 0.8 && y == 0.0, "right sector: {x}, {y}");
        let (x, y) = step(true, -1000, 0);
        assert!(x < 0.0 && x >= -1.0 && y == 0.0);
        assert_eq!(step(false, 0, 0), (0.0, 0.0), "closing releases");
    }
}
