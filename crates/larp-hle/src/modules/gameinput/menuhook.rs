//! Title menu hover-to-select (`fwui`) and map cursor/pan/zoom hooks for retail
//! Series 1.0.2.1 (`b99f876b`), ported from Darner / parent `larp`.

use std::cell::RefCell;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use larp_game::settings::{DEFAULT_MAP_UNZOOM, effective_min_zoom};
use larp_loader::callhook::{self, Regs};

use super::menumouse::{self as mm, UiMode};

/// Retail Series 1.0.2.1 image hash these RVAs target.
const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

const MAP_MGR: usize = 0x074f_c260;
const MAP_INPUT_HANDLER_VTABLE: usize = 0x061b_ae50;
const MAP_UPDATE_ENTRY: usize = 0x0232_2ea0;
const MAP_UPDATE_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
const MAP_BIND_INPUT: usize = 0x0232_3df0;
const MAP_BIND_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x40];
const MAP_UNBIND_INPUT: usize = 0x0232_2a20;
const MAP_UNBIND_PROLOGUE: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x20];
const MAP_UNBIND_CHECK: [u8; 10] = [0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x83, 0x79, 0x48, 0x00];
const MAP_DTOR_ENTRY: usize = 0x0232_2dc0;
const MAP_DTOR_PROLOGUE: [u8; 6] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28];
const MAP_GET_CAM_SITE: usize = 0x0232_2ec3;
const MAP_GET_CAM_TARGET: usize = 0x0232_4020;
const MAP_CENTER_CURSOR_SITE: usize = 0x0232_3392;
const MAP_ADD_TARGET_DELTA: usize = 0x022d_aac0;
const MAP_ADD_TARGET_DELTA_PROLOGUE: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x60];
const MAP_ZOOM_STEP_PIVOT: usize = 0x022d_af20;
const MAP_ZOOM_STEP_PIVOT_PROLOGUE: [u8; 12] = [
    0x48, 0x83, 0xec, 0x28, 0x48, 0x83, 0xb9, 0xc0, 0x01, 0x00, 0x00, 0x00,
];
const MAP_SCREEN_NORM_TO_WORLD: usize = 0x022d_a8c0;
const MAP_SCREEN_NORM_TO_WORLD_PROLOGUE: [u8; 8] = [0x56, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0xce];
const MAP_SET_INTERIOR_MODE: usize = 0x022d_a980;
const MAP_SET_INTERIOR_MODE_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x48];
const MAP_ON_DRAG_POST: usize = 0x022c_9be0;
const MAP_ON_DRAG_POST_PROLOGUE: [u8; 8] = [0x56, 0x48, 0x83, 0xec, 0x40, 0xc4, 0xe2, 0x79];
const MAP_SET_CURSOR_NORM: usize = 0x0232_46d0;
const MAP_SET_CURSOR_NORM_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x50, 0xc5];
const MAP_INIT_CURSOR: usize = 0x0232_4060;
const MAP_INIT_CURSOR_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x48, 0x48, 0x89];
const MAP_SET_CURSOR_ACTIVE: usize = 0x0232_40c0;
const MAP_SET_CURSOR_ACTIVE_PROLOGUE: [u8; 8] = [0x48, 0x81, 0xc1, 0x59, 0x01, 0x00, 0x00, 0x45];
const MAP_MARK_PANNED: usize = 0x0232_4120;
const MAP_MARK_PANNED_PROLOGUE: [u8; 8] = [0x38, 0x91, 0x5b, 0x01, 0x00, 0x00, 0x75, 0x01];
const MAP_MGR_RESET_IDLE: usize = 0x022d_dfc0;
const MAP_MGR_RESET_IDLE_PROLOGUE: [u8; 8] = [0xc7, 0x81, 0xb8, 0x04, 0x00, 0x00, 0x00, 0x00];
const MAP_NORM_TO_VP_SITE: usize = 0x0232_46fc;
const MAP_NORM_TO_VP_BYTES: [u8; 5] = [0xe8, 0x6f, 0x00, 0x00, 0x00];
const MAP_NORM_TO_VP_TARGET: usize = 0x0232_4770;
const MAP_CAM_CURSOR_SITE: usize = 0x0232_4757;
const MAP_CAM_CURSOR_BYTES: [u8; 5] = [0xe8, 0x84, 0xa4, 0x75, 0x00];
const MAP_CAM_CURSOR_TARGET: usize = 0x02a7_ebe0;
const MAP_BLIP_HOVER_SITE: usize = 0x0232_3009;
const MAP_BLIP_HOVER_BYTES: [u8; 5] = [0xe8, 0x42, 0x1d, 0x00, 0x00];
const MAP_BLIP_HOVER_TARGET: usize = 0x0232_4d50;
const MAP_WAYPOINT_SITE: usize = 0x0232_4f38;
const MAP_WAYPOINT_BYTES: [u8; 5] = [0xe8, 0x23, 0x9c, 0x75, 0x00];
const MAP_WAYPOINT_TARGET: usize = 0x02a7_eb60;
const MAP_HIT_INDEX_SITE: usize = 0x0232_4198;
const MAP_HIT_INDEX_BYTES: [u8; 5] = [0xe8, 0xf3, 0x66, 0xfb, 0xff];
const MAP_HIT_INDEX_TARGET: usize = 0x022d_a890;
const MAP_GET_PX_SITE_A: usize = 0x0232_37d2;
const MAP_GET_PX_BYTES_A: [u8; 5] = [0xe8, 0xf9, 0x08, 0x00, 0x00];
const MAP_GET_PX_SITE_B: usize = 0x0232_39fa;
const MAP_GET_PX_BYTES_B: [u8; 5] = [0xe8, 0xd1, 0x06, 0x00, 0x00];
const MAP_GET_PX_TARGET: usize = 0x0232_40d0;
const MAP_GET_NORM_SITE: usize = 0x0232_3bc6;
const MAP_GET_NORM_BYTES: [u8; 5] = [0xe8, 0x65, 0x07, 0x00, 0x00];
const MAP_GET_NORM_TARGET: usize = 0x0232_4330;
const MAP_UPDATE_STALE_US: u64 = 250_000;
const MAP_DRAG_SENS: f32 = 2.5;

const UI_SCREENS_LOOP: usize = 0x022b_f310;
const UI_SCREENS_LOOP_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20];
const UI_THREAD_UPDATE: usize = 0x0129_0700;
const UI_THREAD_UPDATE_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
const FOCUS_MGR_VTABLE: usize = 0x0619_e180;
const FOCUS_CTRL_VTABLE: usize = 0x061b_9f10;
const FOCUS_MGR_COMP_VTABLE: usize = 0x0631_4eb0;
const FOCUS_MGR_ON_EVENT: usize = 0x0583_f9b0;
const FOCUS_MGR_ON_EVENT_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53];
const FOCUS_MGR_ON_ACTIVATE: usize = 0x0583_f320;
const FOCUS_MGR_ON_ACTIVATE_PROLOGUE: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x20];
const FOCUS_MGR_ON_RESUME: usize = 0x022b_d7d0;
const FOCUS_MGR_ON_RESUME_PROLOGUE: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x20];
const FOCUS_MGR_ON_INPUT: usize = 0x022b_eda0;
const FOCUS_MGR_ON_INPUT_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20];
// Complete-object destructor (`~fwuiFocusStackManager`), called by both the
// deleting destructor (`0x22bd6c0`) and direct teardown sites (`0x23bf6f8`,
// `0x22bc0d9`, `0x22c9e63`).
const FOCUS_MGR_DTOR: usize = 0x022b_c100;
const FOCUS_MGR_DTOR_PROLOGUE: [u8; 9] = [0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28];
const FWUI_GET_BOUNDS: usize = 0x0108_abf0;
const FWUI_GET_BOUNDS_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x40, 0x48];
const FWUI_IS_FOCUSABLE_WIDGET: usize = 0x00c8_0b90;
const FWUI_IS_FOCUSABLE_WIDGET_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48];
const FWUI_WIDGET_FOCUS_SLOT: usize = 0x02a2_94d0;
const FWUI_WIDGET_FOCUS_SLOT_PROLOGUE: [u8; 8] = [0x48, 0x8b, 0x01, 0x48, 0x8b, 0x80, 0xd0, 0x02];
const FWUI_CTRL_SET_ACTIVE_CHILD: usize = 0x0232_e720;
const FWUI_CTRL_SET_ACTIVE_CHILD_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
const FWUI_DYN_CONTAINER_WIDGET: usize = 0x0059_1360;
const FWUI_DYN_CONTAINER_WIDGET_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x85];
const FWUI_DYN_LIST_WIDGET: usize = 0x008e_84e0;
const FWUI_DYN_LIST_WIDGET_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d];
const FWUI_LIST_ITEM_ID0: usize = 0x02a2_bc50;
const FWUI_LIST_ITEM_ID0_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x89, 0xd6];
const FWUI_CTRL_PROCESS_FOCUS: usize = 0x0232_e580;
const FWUI_CTRL_PROCESS_FOCUS_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57];
const FWUI_CTRL_SET_TARGET: usize = 0x0232_f300;
const FWUI_CTRL_SET_TARGET_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
const FWUI_MGR_PROCESS_FOCUS: usize = 0x02a2_8670;
const FWUI_MGR_PROCESS_FOCUS_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53];
const FWUI_MGR_SET_TARGET: usize = 0x02a2_8820;
const FWUI_MGR_SET_TARGET_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57];

static BASE: AtomicUsize = AtomicUsize::new(0);
static MAP_CAM_AFTER: AtomicUsize = AtomicUsize::new(0);
static LIVE_MAP_HANDLER: AtomicUsize = AtomicUsize::new(0);
static LIVE_MAP_CAM: AtomicUsize = AtomicUsize::new(0);
static MAP_UNZOOM: AtomicU32 = AtomicU32::new(DEFAULT_MAP_UNZOOM.to_bits());
const MAP_STATE_OFFSET: u64 = 0x10;
const MAP_DRAW_RENDERER_OFFSET: u64 = 0x19bd0;
const MAP_UPDATE_RENDERER_OFFSET: u64 = 0x1a4e0;
const MAP_EXTENT_CAP_STOCK: f32 = 8192.0;

#[derive(Clone, Copy)]
struct FloorSnapshot {
    cam: u64,
    map: u64,
    stock_floor: f32,
    interior: bool,
    applied_unzoom: f32,
}

impl FloorSnapshot {
    fn state_addr(self) -> u64 {
        self.map.wrapping_add(MAP_STATE_OFFSET)
    }

    fn draw_addr(self) -> u64 {
        self.map.wrapping_add(MAP_DRAW_RENDERER_OFFSET)
    }

    fn update_addr(self) -> u64 {
        self.map.wrapping_add(MAP_UPDATE_RENDERER_OFFSET)
    }
}

// Coherent active exterior pause-map snapshot recorded when the title computes
// the floor and cleared whenever the map closes or unbinds. F10 changes only
// `MAP_UNZOOM`; render-thread hooks compare pointer identities against this
// snapshot without dereferencing title memory.
static FLOOR_SNAPSHOT: Mutex<Option<FloorSnapshot>> = Mutex::new(None);
static LAST_MAP_UPDATE_US: AtomicU64 = AtomicU64::new(0);
static MAP_HOOKED: AtomicBool = AtomicBool::new(false);
static MAP_LIFECYCLE_HOOKED: AtomicBool = AtomicBool::new(false);
static MAP_MIN_ZOOM_HOOKED: AtomicBool = AtomicBool::new(false);
static MAP_ZOOM_HOOKED: AtomicBool = AtomicBool::new(false);
static MAP_HELPERS_OK: AtomicBool = AtomicBool::new(false);
static MAP_RAYCAST_OK: AtomicBool = AtomicBool::new(false);
static LOGGED_MAP: AtomicBool = AtomicBool::new(false);
static LOGGED_MENU: AtomicBool = AtomicBool::new(false);
static MENUS_ON: AtomicBool = AtomicBool::new(false);
static UI_TICK_HOOKED: AtomicBool = AtomicBool::new(false);
/// Live `fwuiFocusStackManager` instances (vtable `FOCUS_MGR_VTABLE`), updated on
/// stack events/activate/resume/input and cleared on destruction.
static LIVE_FOCUS_MGRS: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];
/// True once all 8 map cursor stage-offset call sites are installed together.
static MAP_RETICLE_STAGE_SHIFTED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static MAP_CAM_CALLS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

fn now_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

fn image_bytes(base: usize, rva: usize, n: usize) -> &'static [u8] {
    // SAFETY: inside the verified retail title image.
    unsafe { std::slice::from_raw_parts((base + rva) as *const u8, n) }
}

/// Current menu/map mouse mode (`UiMode::None` while in-world, while F10 is
/// open, or with the title's keyboard and mouse off).
pub fn ui_mode() -> UiMode {
    if !MENUS_ON.load(Ordering::Relaxed)
        || !super::keyboard_mouse()
        || crate::settings::menu_suppressed()
        || larp_gpu::pipeline::holding_input()
        || larp_gpu::overlay::boot::active()
    {
        return UiMode::None;
    }
    if map_active() {
        return UiMode::Map;
    }
    if super::radial::menu_or_paused() {
        UiMode::Menu
    } else {
        UiMode::None
    }
}

/// Whether the wheel zooms the map about the cursor via the native pivot hook.
pub fn map_zoom_hooked() -> bool {
    MAP_ZOOM_HOOKED.load(Ordering::Relaxed)
}

pub fn set_map_min_zoom_hooked(hooked: bool) {
    MAP_MIN_ZOOM_HOOKED.store(hooked, Ordering::Release);
}

pub(crate) fn map_min_zoom_hooked() -> bool {
    MAP_MIN_ZOOM_HOOKED.load(Ordering::Acquire)
}

pub fn map_lifecycle_hooked() -> bool {
    MAP_LIFECYCLE_HOOKED.load(Ordering::Acquire)
}

#[cfg(test)]
pub(crate) static MAP_ZOOM_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn set_map_lifecycle_hooked(hooked: bool) {
    MAP_LIFECYCLE_HOOKED.store(hooked, Ordering::Release);
}

pub(crate) fn ask_map_unzoom(factor: f32) {
    let factor = if factor.is_finite() { factor.clamp(1.0, 6.0) } else { DEFAULT_MAP_UNZOOM };
    if MAP_UNZOOM.swap(factor.to_bits(), Ordering::Relaxed) != factor.to_bits() {
        tracing::info!("settings: exterior map zoom-out set to {factor}x");
    }
}

pub(crate) fn current_unzoom() -> f32 {
    f32::from_bits(MAP_UNZOOM.load(Ordering::Relaxed))
}

fn clear_floor_snapshot() {
    *FLOOR_SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn selection_zoom(raw: f32, stock_floor: f32, unzoom: f32, interior: bool) -> f32 {
    if interior
        || !raw.is_finite()
        || raw <= 0.0
        || !stock_floor.is_finite()
        || stock_floor <= 0.0
        || !unzoom.is_finite()
        || unzoom <= 1.0
    {
        return raw;
    }
    raw.max(stock_floor)
}

fn active_exterior_snapshot() -> Option<(FloorSnapshot, f32)> {
    let snap = (*FLOOR_SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()))?;
    let unzoom = snap.applied_unzoom;
    if snap.interior
        || !snap.stock_floor.is_finite()
        || snap.stock_floor <= 0.0
        || !unzoom.is_finite()
        || unzoom <= 1.0
    {
        return None;
    }
    Some((snap, unzoom.clamp(1.0, 6.0)))
}

/// Clamps draw-time layer opacity zoom to the stock floor for the active
/// exterior pause-map shared state `S = M + 0x10`.
pub fn map_selection_zoom_for_state(state: u64, raw: f32) -> f32 {
    let Some((snap, unzoom)) = active_exterior_snapshot() else {
        return raw;
    };
    if state != snap.state_addr() {
        return raw;
    }
    selection_zoom(raw, snap.stock_floor, unzoom, snap.interior)
}

/// Clamps layer residency, sublayer visibility, and label zoom to the stock
/// floor for the active exterior pause-map update renderer `R = M + 0x1A4E0`.
pub fn map_selection_zoom_for_update(renderer: u64, raw: f32) -> f32 {
    let Some((snap, unzoom)) = active_exterior_snapshot() else {
        return raw;
    };
    if renderer != snap.update_addr() {
        return raw;
    }
    selection_zoom(raw, snap.stock_floor, unzoom, snap.interior)
}

/// Clamps geometry-record selection zoom to the stock floor for the active
/// exterior pause-map draw renderer `D = M + 0x19BD0`.
pub fn map_selection_zoom_for_draw(renderer: u64, raw: f32) -> f32 {
    let Some((snap, unzoom)) = active_exterior_snapshot() else {
        return raw;
    };
    if renderer != snap.draw_addr() {
        return raw;
    }
    selection_zoom(raw, snap.stock_floor, unzoom, snap.interior)
}

/// Clamps reciprocal zoom (`1 / zoom`) passed to draw-side region lookup for
/// the active exterior pause-map draw renderer `D = M + 0x19BD0`.
pub fn map_inv_selection_zoom_for_draw(renderer: u64, inv_raw: f32) -> f32 {
    if !inv_raw.is_finite() || inv_raw <= 0.0 {
        return inv_raw;
    }
    let raw = 1.0 / inv_raw;
    let sel = map_selection_zoom_for_draw(renderer, raw);
    if sel != raw && sel.is_finite() && sel > 0.0 {
        1.0 / sel
    } else {
        inv_raw
    }
}

/// Returns the region-mask half-height cap (`8192.0` stock, scaled by `unzoom`
/// for the active exterior pause-map draw renderer `D = M + 0x19BD0`).
pub fn map_extent_cap_for_draw(renderer: u64) -> f32 {
    let Some((snap, unzoom)) = active_exterior_snapshot() else {
        return MAP_EXTENT_CAP_STOCK;
    };
    if renderer != snap.draw_addr() {
        return MAP_EXTENT_CAP_STOCK;
    }
    MAP_EXTENT_CAP_STOCK * unzoom
}

/// Scales the perspective far plane (`30000.0` stock) for the active exterior
/// pause-map update or draw renderer so wide zoom distances are never clipped.
pub fn map_far_plane_for_renderer(renderer: u64, far: f32) -> f32 {
    if !far.is_finite() || far <= 0.0 {
        return far;
    }
    let Some((snap, unzoom)) = active_exterior_snapshot() else {
        return far;
    };
    if renderer != snap.update_addr() && renderer != snap.draw_addr() {
        return far;
    }
    let scaled = far * unzoom;
    if scaled.is_finite() { scaled } else { far }
}

/// # Safety
/// Called on the map thread with the live camera's map field at +0x1c0
/// and the unmodified result of the checked minimum-zoom call.
pub unsafe fn map_min_zoom(map_field: *const u8, stock: f32) -> f32 {
    if !MAP_LIFECYCLE_HOOKED.load(Ordering::Acquire) {
        clear_floor_snapshot();
        return stock;
    }
    let cam = (map_field as u64).wrapping_sub(0x1c0);
    // SAFETY: the title checked this field before calling. A null or
    // underflowing field address also fails the camera address check.
    if !ptr_ok(cam) || cam & 0xf != 0 {
        clear_floor_snapshot();
        return stock;
    }
    let map = unsafe { map_field.cast::<u64>().read() };
    if !ptr_ok(map) {
        clear_floor_snapshot();
        return stock;
    }
    // SAFETY: the caller holds this camera through the subsequent floor store.
    let interior = unsafe { ((cam + 0x3cc) as *const u8).read() != 0 };
    let unzoom = current_unzoom();
    let next = FloorSnapshot {
        cam,
        map,
        stock_floor: stock,
        interior,
        applied_unzoom: unzoom,
    };
    let mut guard = FLOOR_SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
    let changed = guard.is_none_or(|prev| {
        prev.cam != next.cam
            || prev.map != next.map
            || prev.stock_floor.to_bits() != next.stock_floor.to_bits()
            || prev.interior != next.interior
            || prev.applied_unzoom.to_bits() != next.applied_unzoom.to_bits()
    });
    *guard = Some(next);
    drop(guard);
    if changed {
        tracing::debug!(
            "map_unzoom: cam={cam:#x} map={map:#x} stock_floor={stock} interior={interior} unzoom={unzoom}x"
        );
    }
    effective_min_zoom(stock, unzoom, interior)
}

unsafe fn refresh_map_zoom(cam: u64) {
    if !MAP_LIFECYCLE_HOOKED.load(Ordering::Acquire) {
        return;
    }
    if cam == 0 {
        clear_floor_snapshot();
        return;
    }
    let snap = {
        let mut guard = FLOOR_SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
        let Some(snap) = *guard else {
            return;
        };
        if cam != snap.cam {
            // The bound map handler now resolves a different camera; drop the
            // previous snapshot so a reused renderer address cannot inherit it.
            *guard = None;
            return;
        }
        if !snap.stock_floor.is_finite() || snap.stock_floor <= 0.0 {
            return;
        }
        snap
    };
    // SAFETY: the bound handler's current camera matches the one that
    // computed the floor. Leave the actual zoom and its interpolation alone.
    unsafe {
        let current_map = ((cam + 0x1c0) as *const u64).read();
        if current_map != snap.map {
            clear_floor_snapshot();
            return;
        }
        let interior = ((cam + 0x3cc) as *const u8).read() != 0;
        let unzoom = current_unzoom();
        if interior != snap.interior || unzoom.to_bits() != snap.applied_unzoom.to_bits() {
            let mut guard = FLOOR_SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(live) = guard.as_mut()
                && live.cam == snap.cam
                && live.map == snap.map
            {
                live.interior = interior;
                live.applied_unzoom = unzoom;
            }
        }
        let desired = effective_min_zoom(snap.stock_floor, unzoom, interior);
        let floor = (cam + 0x3a4) as *mut f32;
        if floor.read() != desired {
            floor.write(desired);
        }
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct Vec4([f32; 4]);

#[repr(C)]
struct HitTarget {
    widget: u64,
    slot_idx: i32,
    sub_idx: i32,
    item_id0: i32,
    item_id1: i32,
}

impl HitTarget {
    fn widget(widget: u64) -> Self {
        Self {
            widget,
            slot_idx: -1,
            sub_idx: -1,
            item_id0: -1,
            item_id1: -1,
        }
    }
}

unsafe fn widget_from_holder(holder: u64) -> Option<u64> {
    if !ptr_ok(holder) {
        return None;
    }
    // SAFETY: live widget holder (`+0x10`).
    let w = unsafe { ((holder + 0x10) as *const u64).read_unaligned() };
    ptr_ok(w).then_some(w)
}

unsafe fn widget_visible(w: u64) -> bool {
    if !ptr_ok(w) {
        return false;
    }
    // SAFETY: live `fwuiWidget` visibility fields.
    unsafe {
        ptr_ok((w as *const u64).read_unaligned())
            && ((w + 0x148) as *const u32).read_unaligned() & 0x400 == 0
            && ((w + 0x153) as *const u8).read() == 1
            && ((w + 0x155) as *const u8).read() == 1
    }
}

unsafe fn map_handler_bound(base: usize, handler: u64) -> bool {
    if base == 0 || !ptr_ok(handler) {
        return false;
    }
    // SAFETY: checked pointer; checks handler vtable, active flag (+0x3c), and input (+0x48).
    unsafe {
        (handler as *const u64).read_unaligned() == (base + MAP_INPUT_HANDLER_VTABLE) as u64
            && ((handler + 0x3c) as *const u8).read() != 0
            && ptr_ok(((handler + 0x48) as *const u64).read_unaligned())
    }
}

unsafe fn map_active_at(base: usize, handler: u64, cam: u64, recent: bool) -> bool {
    // SAFETY: checked pointers on map state.
    unsafe {
        if !recent || !map_handler_bound(base, handler) {
            return false;
        }
        let cam = if ptr_ok(cam) && cam & 0x0f == 0 {
            cam
        } else {
            match widget_from_holder(((handler + 0x30) as *const u64).read_unaligned()) {
                Some(c) => c,
                None => return false,
            }
        };
        widget_visible(cam) && ptr_ok(((cam + 0x1c0) as *const u64).read_unaligned())
    }
}

/// Whether the title's map is open and actively updating.
pub fn map_active() -> bool {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !MAP_HOOKED.load(Ordering::Relaxed) {
        return false;
    }
    let last = LAST_MAP_UPDATE_US.load(Ordering::Acquire);
    let recent = last != 0 && now_us().saturating_sub(last) <= MAP_UPDATE_STALE_US;
    // SAFETY: verified image base and validated live map pointers.
    unsafe {
        map_active_at(
            base,
            LIVE_MAP_HANDLER.load(Ordering::Acquire) as u64,
            LIVE_MAP_CAM.load(Ordering::Acquire) as u64,
            recent,
        )
    }
}

fn forget_map() {
    clear_floor_snapshot();
    LIVE_MAP_HANDLER.store(0, Ordering::Release);
    LIVE_MAP_CAM.store(0, Ordering::Release);
    LAST_MAP_UPDATE_US.store(0, Ordering::Release);
    mm::set_map_cursor_active(false);
}

unsafe extern "C" fn map_update_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers.
    let handler = unsafe { (*regs).rcx };
    let base = BASE.load(Ordering::Acquire);
    // SAFETY: validated handler pointer.
    unsafe {
        if base == 0
            || !ptr_ok(handler)
            || (handler as *const u64).read_unaligned() != (base + MAP_INPUT_HANDLER_VTABLE) as u64
        {
            return;
        }
        if map_handler_bound(base, handler) {
            // Resolve the current camera from the live handler, even with
            // mouse input disabled or suppressed by the settings menu.
            if let Some(cam) = widget_from_holder(((handler + 0x30) as *const u64).read_unaligned())
            {
                refresh_map_zoom(cam);
            } else {
                clear_floor_snapshot();
            }
            LIVE_MAP_HANDLER.store(handler as usize, Ordering::Release);
            LAST_MAP_UPDATE_US.store(now_us().max(1), Ordering::Release);
        } else if LIVE_MAP_HANDLER.load(Ordering::Relaxed) == handler as usize {
            forget_map();
        }
    }
}

unsafe extern "C" fn map_bind_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers.
    let handler = unsafe { (*regs).rcx };
    let base = BASE.load(Ordering::Acquire);
    // SAFETY: validated handler pointer.
    unsafe {
        if !map_handler_bound(base, handler) {
            return;
        }
        LIVE_MAP_HANDLER.store(handler as usize, Ordering::Release);
        LAST_MAP_UPDATE_US.store(now_us().max(1), Ordering::Release);
        if let Some(cam) = widget_from_holder(((handler + 0x30) as *const u64).read_unaligned())
            && cam & 0x0f == 0
        {
            LIVE_MAP_CAM.store(cam as usize, Ordering::Release);
        }
    }
}

unsafe extern "C" fn map_unbound(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers.
    let handler = unsafe { (*regs).rcx as usize };
    let live = LIVE_MAP_HANDLER.load(Ordering::Acquire);
    if handler != 0 && (live == handler || live == 0) {
        forget_map();
    }
}

unsafe extern "C" fn map_center_cursor_before(regs: *mut Regs) {
    if ui_mode() != UiMode::Map || !mm::map_cursor_active() {
        return;
    }
    // SAFETY: `callhook`'s saved registers.
    let regs = unsafe { &*regs };
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !ptr_ok(regs.rcx) || !ptr_ok(regs.rdx) {
        return;
    }
    // SAFETY: `rdx` is the call's cursor buffer (`[f32; 4]` on stack).
    unsafe {
        (regs.rdx as *mut [f32; 2]).write_unaligned(mm::cursor_norm());
        if MAP_HELPERS_OK.load(Ordering::Relaxed) && ((regs.rcx + 0x159) as *const u8).read() == 0 {
            let set_active: unsafe extern "C" fn(u64, u8) =
                std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
            set_active(regs.rcx, 1);
        }
    }
}

unsafe extern "C" fn map_get_cam_before(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers and return slot.
    let regs = unsafe { &mut *regs };
    MAP_CAM_CALLS.with(|c| c.borrow_mut().push(regs.ret));
    regs.ret = MAP_CAM_AFTER.load(Ordering::Relaxed) as u64;
}

unsafe fn ensure_map_cursor(base: usize, handler: u64) {
    if !MAP_HELPERS_OK.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: live handler on the map thread; helper prologues verified.
    unsafe {
        if ((handler + 0x159) as *const u8).read() == 0 {
            let init: unsafe extern "C" fn(u64) = std::mem::transmute(base + MAP_INIT_CURSOR);
            let set_active: unsafe extern "C" fn(u64, u8) =
                std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
            init(handler);
            set_active(handler, 1);
        }
    }
}

unsafe fn after_pan_or_zoom(base: usize, handler: u64, cam: u64) {
    if !MAP_HELPERS_OK.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: live handler and camera; helper prologues verified.
    unsafe {
        ((cam + 0x48b) as *mut u8).write(2);
        let on_drag_post: unsafe extern "C" fn(u64) = std::mem::transmute(base + MAP_ON_DRAG_POST);
        on_drag_post(cam);
        let mgr = ((base + MAP_MGR) as *const u64).read_unaligned();
        if ptr_ok(mgr) {
            let reset_idle: unsafe extern "C" fn(u64) =
                std::mem::transmute(base + MAP_MGR_RESET_IDLE);
            reset_idle(mgr);
        }
        let mark_panned: unsafe extern "C" fn(u64, u8) =
            std::mem::transmute(base + MAP_MARK_PANNED);
        mark_panned(handler, 1);
    }
}

unsafe fn cancel_pan_lerp(cam: u64) {
    // SAFETY: live map camera.
    unsafe {
        if ((cam + 0x350) as *const u32).read_unaligned() != 0 {
            ((cam + 0x350) as *mut u32).write_unaligned(0);
            ((cam + 0x478) as *mut u32).write_unaligned(0);
        }
    }
}

unsafe fn drag_world_delta(base: usize, cam: u64, step: mm::DragStep) -> Option<[f32; 2]> {
    if !MAP_RAYCAST_OK.load(Ordering::Relaxed) || step.prev_norm == step.cur_norm {
        return None;
    }
    let safe = |p: [f32; 2]| (0.02..=0.98).contains(&p[0]) && (0.12..=0.98).contains(&p[1]);
    let (a, b) = if safe(step.prev_norm) && safe(step.cur_norm) {
        (step.prev_norm, step.cur_norm)
    } else {
        let dx = (step.cur_norm[0] - step.prev_norm[0]).clamp(-0.8, 0.8);
        let dy = (step.cur_norm[1] - step.prev_norm[1]).clamp(-0.7, 0.7);
        (
            [0.5 - 0.5 * dx, 0.5 - 0.5 * dy],
            [0.5 + 0.5 * dx, 0.5 + 0.5 * dy],
        )
    };
    // SAFETY: live map camera; raycast prologue verified.
    unsafe {
        let viewport = ((cam + 0x1c0) as *const u64).read_unaligned();
        let plane = ((cam + 0x308) as *const f32).read_unaligned();
        if !ptr_ok(viewport) || !plane.is_finite() {
            return None;
        }
        let to_world: unsafe extern "C" fn(u64, *const [f32; 4], f32, *mut [f32; 4]) -> u8 =
            std::mem::transmute(base + MAP_SCREEN_NORM_TO_WORLD);
        let (pa, pb) = (Vec4([a[0], a[1], 0.0, 0.0]), Vec4([b[0], b[1], 0.0, 0.0]));
        let (mut wa, mut wb) = (Vec4([f32::NAN; 4]), Vec4([f32::NAN; 4]));
        if to_world(viewport, &pa.0, plane, &mut wa.0) == 0
            || to_world(viewport, &pb.0, plane, &mut wb.0) == 0
        {
            return None;
        }
        let k = MAP_DRAG_SENS / 2.5;
        let (dx, dy) = ((wa.0[0] - wb.0[0]) * k, (wa.0[1] - wb.0[1]) * k);
        (dx.is_finite() && dy.is_finite() && (dx != 0.0 || dy != 0.0) && dx.hypot(dy) <= 8_000.0)
            .then_some([dx, dy])
    }
}

fn drag_pixels_delta(dx: i32, dy: i32, heading_deg: f32, zoom: f32) -> [f32; 2] {
    let (u, v) = (-(dx as f32), dy as f32);
    let zoom = if zoom.is_finite() && zoom >= 0.005 {
        zoom
    } else {
        1.0
    };
    let (s, c) = if heading_deg.is_finite() {
        heading_deg.to_radians().sin_cos()
    } else {
        (0.0, 1.0)
    };
    let k = MAP_DRAG_SENS / zoom;
    [(u * c + v * s) * k, (v * c - u * s) * k]
}

unsafe extern "C" fn map_cam_returned(rax: u64, slot: *mut u64) {
    let Some(ret) = MAP_CAM_CALLS.with(|c| c.borrow_mut().pop()) else {
        std::process::abort();
    };
    // SAFETY: return-address slot owned by our after_stub.
    unsafe { *slot = ret };
    let base = BASE.load(Ordering::Acquire);
    let handler = LIVE_MAP_HANDLER.load(Ordering::Acquire) as u64;
    let cam = rax;
    // SAFETY: validated map pointers.
    if base == 0
        || !ptr_ok(cam)
        || cam & 0x0f != 0
        || !unsafe { map_active_at(base, handler, cam, true) }
    {
        let _ = (mm::take_drag(), mm::take_zoom_wheel());
        return;
    }
    LIVE_MAP_CAM.store(cam as usize, Ordering::Release);
    LAST_MAP_UPDATE_US.store(now_us().max(1), Ordering::Release);
    if !LOGGED_MAP.swap(true, Ordering::Relaxed) {
        tracing::info!("menu mouse: map active, cursor/pan/zoom following mouse");
    }
    if ui_mode() != UiMode::Map {
        let _ = (mm::take_drag(), mm::take_zoom_wheel());
        return;
    }
    // SAFETY: live map camera.
    if unsafe { ((cam + 0x450) as *const u32).read_unaligned() } != 0 {
        return;
    }
    let drag = mm::take_drag();
    let wheel = mm::take_zoom_wheel();
    let follow = mm::map_cursor_active();
    if !follow && drag.is_none() && wheel == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: live handler and camera on the map thread; verified prologues.
        unsafe {
            if follow && MAP_HELPERS_OK.load(Ordering::Relaxed) {
                ensure_map_cursor(base, handler);
                ((cam + 0x48b) as *mut u8).write(2);
                let norm = mm::cursor_norm();
                let set_norm: unsafe extern "C" fn(u64, *const [f32; 2]) =
                    std::mem::transmute(base + MAP_SET_CURSOR_NORM);
                let set_active: unsafe extern "C" fn(u64, u8) =
                    std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
                set_norm(handler, &norm);
                set_active(handler, 1);
            }
            if let Some(step) = drag {
                ensure_map_cursor(base, handler);
                cancel_pan_lerp(cam);
                let delta = drag_world_delta(base, cam, step).unwrap_or_else(|| {
                    let heading = ((cam + 0x238) as *const f32).read_unaligned();
                    let zoom = ((cam + 0x314) as *const f32).read_unaligned();
                    drag_pixels_delta(step.dx_px, step.dy_px, heading, zoom)
                });
                if delta.iter().all(|d| d.is_finite()) && delta != [0.0, 0.0] {
                    let d = Vec4([delta[0], delta[1], 0.0, 0.0]);
                    let add: unsafe extern "C" fn(u64, *const [f32; 4]) -> u8 =
                        std::mem::transmute(base + MAP_ADD_TARGET_DELTA);
                    let _ = add(cam, &d.0);
                    after_pan_or_zoom(base, handler, cam);
                }
            }
            if wheel != 0 && MAP_ZOOM_HOOKED.load(Ordering::Relaxed) {
                ensure_map_cursor(base, handler);
                cancel_pan_lerp(cam);
                if ((cam + 0x3cc) as *const u8).read() != 0 {
                    let mgr = ((base + MAP_MGR) as *const u64).read_unaligned();
                    let locked = ptr_ok(mgr) && ((mgr + 0x486) as *const u8).read() != 0;
                    if wheel < 0 && !locked && MAP_HELPERS_OK.load(Ordering::Relaxed) {
                        let set_interior: unsafe extern "C" fn(u64, u8, u8) =
                            std::mem::transmute(base + MAP_SET_INTERIOR_MODE);
                        let set_active: unsafe extern "C" fn(u64, u8) =
                            std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
                        set_interior(cam, 0, 1);
                        set_active(handler, 1);
                        after_pan_or_zoom(base, handler, cam);
                    }
                } else {
                    let factor = 1.24_f32.powf((wheel as f32 / 120.0).clamp(-12.0, 12.0));
                    if factor.is_finite() && factor > 0.0 {
                        let [x, y] = mm::cursor_norm();
                        let pivot = Vec4([x, y, 0.0, 0.0]);
                        let zoom: unsafe extern "C" fn(u64, f32, *const [f32; 4]) -> u8 =
                            std::mem::transmute(base + MAP_ZOOM_STEP_PIVOT);
                        let _ = zoom(cam, factor, &pivot.0);
                        after_pan_or_zoom(base, handler, cam);
                    }
                }
            }
        }
    });
}

unsafe fn focus_input_active(node: u64) -> bool {
    // SAFETY: validated pointer chain.
    unsafe {
        ptr_ok(node) && {
            let p = ((node + 0x48) as *const u64).read_unaligned();
            ptr_ok(p) && ((p + 0x20) as *const u8).read() != 0
        }
    }
}

unsafe fn top_root_widget(mut w: u64) -> u64 {
    for _ in 0..16 {
        // SAFETY: validated parent chain.
        let parent = unsafe { ((w + 0x70) as *const u64).read_unaligned() };
        if !ptr_ok(parent) || parent == w {
            break;
        }
        w = parent;
    }
    w
}

unsafe fn widget_bounds(base: usize, w: u64) -> Option<[f32; 4]> {
    let mut rect = Vec4::default();
    // SAFETY: live widget; prologue verified.
    unsafe {
        let get: unsafe extern "C" fn(u64, *mut [f32; 4]) =
            std::mem::transmute(base + FWUI_GET_BOUNDS);
        get(w, &mut rect.0);
    }
    (rect.0.iter().all(|v| v.is_finite()) && rect.0[2] > 1e-4 && rect.0[3] > 1e-4).then_some(rect.0)
}

fn rect_area_at(rect: [f32; 4], px: f32, py: f32) -> Option<f32> {
    let [x, y, w, h] = rect;
    const EPS: f32 = 0.001;
    (w > 0.0
        && h > 0.0
        && px >= x - EPS
        && px <= x + w + EPS
        && py >= y - EPS
        && py <= y + h + EPS)
        .then_some(w * h)
}

#[derive(Clone, Copy)]
enum Hover {
    Widget {
        mgr: bool,
        root: u64,
        ctrl: u64,
        ctrl_widget: u64,
        widget: u64,
    },
    ListItem {
        mgr: bool,
        root: u64,
        list: u64,
        list_widget: u64,
        id0: i32,
    },
}

fn consider(best: &mut Option<(f32, Hover)>, area: f32, hover: Hover) {
    if area > 0.0 && best.is_none_or(|(a, _)| area < a) {
        *best = Some((area, hover));
    }
}

unsafe fn hovered_list_item(
    base: usize,
    root: u64,
    px: f32,
    py: f32,
    depth: usize,
) -> Option<(i32, f32)> {
    // SAFETY: live widget tree; prologues verified.
    unsafe {
        if depth > 5 || !widget_visible(root) {
            return None;
        }
        // Only `fwuiContainerWidget` subclasses carry the child array at `+0x16c/+0x170`;
        // leaf widgets (text, image, etc.) store unrelated subclass data at those offsets.
        let dyn_container: unsafe extern "C" fn(u64) -> u64 =
            std::mem::transmute(base + FWUI_DYN_CONTAINER_WIDGET);
        if dyn_container(root) == 0 {
            return None;
        }
        let count = ((root + 0x16c) as *const i32).read_unaligned();
        let children = ((root + 0x170) as *const u64).read_unaligned();
        if !(1..=512).contains(&count) || !ptr_ok(children) {
            return None;
        }
        let dyn_list: unsafe extern "C" fn(u64) -> u64 =
            std::mem::transmute(base + FWUI_DYN_LIST_WIDGET);
        let item_id0: unsafe extern "C" fn(u64, i32) -> i32 =
            std::mem::transmute(base + FWUI_LIST_ITEM_ID0);
        let is_list = dyn_list(root) != 0;
        let mut best: Option<(i32, f32)> = None;
        for i in 0..count as usize {
            let child = ((children + (i * 8) as u64) as *const u64).read_unaligned();
            if !widget_visible(child) {
                continue;
            }
            if let Some((id, area)) = hovered_list_item(base, child, px, py, depth + 1)
                && best.is_none_or(|(_, a)| area < a)
            {
                best = Some((id, area));
            }
            if is_list
                && let Some(bounds) = widget_bounds(base, child)
                && let Some(area) = rect_area_at(bounds, px, py)
                && best.is_none_or(|(_, a)| area < a)
            {
                let id = item_id0(root, i as i32);
                if id != -1 {
                    best = Some((id, area));
                }
            }
        }
        best
    }
}

unsafe fn hovered_focusable_widget(
    base: usize,
    cur: u64,
    px: f32,
    py: f32,
    depth: usize,
) -> Option<(u64, f32)> {
    // SAFETY: live widget tree; prologues verified.
    unsafe {
        if depth > 6 || !widget_visible(cur) {
            return None;
        }
        let is_focusable: unsafe extern "C" fn(u64) -> u8 =
            std::mem::transmute(base + FWUI_IS_FOCUSABLE_WIDGET);
        let mut best: Option<(u64, f32)> = None;
        if is_focusable(cur) != 0
            && let Some(bounds) = widget_bounds(base, cur)
            && let Some(area) = rect_area_at(bounds, px, py)
        {
            best = Some((cur, area));
        }
        let dyn_container: unsafe extern "C" fn(u64) -> u64 =
            std::mem::transmute(base + FWUI_DYN_CONTAINER_WIDGET);
        if dyn_container(cur) == 0 {
            return best;
        }
        let count = ((cur + 0x16c) as *const i32).read_unaligned();
        let children = ((cur + 0x170) as *const u64).read_unaligned();
        if !(1..=512).contains(&count) || !ptr_ok(children) {
            return best;
        }
        for i in 0..count as usize {
            let child = ((children + (i * 8) as u64) as *const u64).read_unaligned();
            if let Some((w, area)) = hovered_focusable_widget(base, child, px, py, depth + 1)
                && best.is_none_or(|(_, a)| area < a)
            {
                best = Some((w, area));
            }
        }
        best
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_focus(
    base: usize,
    mgr: bool,
    root: u64,
    node: u64,
    px: f32,
    py: f32,
    depth: usize,
    best: &mut Option<(f32, Hover)>,
) {
    let (children_at, count_at, list_at, expected_vtable) = if mgr {
        (0x58, 0x60, 0x198, (base + FOCUS_MGR_COMP_VTABLE) as u64)
    } else {
        (0x60, 0x68, 0x1a8, (base + FOCUS_CTRL_VTABLE) as u64)
    };
    // SAFETY: live focus tree; prologues and vtable verified.
    unsafe {
        if depth > 6
            || !focus_input_active(node)
            || (node as *const u64).read_unaligned() != expected_vtable
        {
            return;
        }
        let count = ((node + count_at) as *const u16).read_unaligned() as usize;
        let children = ((node + children_at) as *const u64).read_unaligned();
        if (1..=256).contains(&count) && ptr_ok(children) {
            for i in 0..count {
                let child = ((children + (i * 8) as u64) as *const u64).read_unaligned();
                if !focus_input_active(child) {
                    continue;
                }
                let Some(w) = widget_from_holder(((child + 0x30) as *const u64).read_unaligned())
                else {
                    continue;
                };
                if !widget_visible(w) {
                    continue;
                }
                walk_focus(base, mgr, root, child, px, py, depth + 1, best);
            }
            return;
        }
        let Some(w) = widget_from_holder(((node + 0x30) as *const u64).read_unaligned()) else {
            return;
        };
        if !widget_visible(w) {
            return;
        }
        if ((node + list_at) as *const u32).read_unaligned() != 0
            && let Some((id0, area)) = hovered_list_item(base, w, px, py, 0)
        {
            consider(
                best,
                area,
                Hover::ListItem {
                    mgr,
                    root,
                    list: node,
                    list_widget: w,
                    id0,
                },
            );
        }
        if let Some((widget, area)) = hovered_focusable_widget(base, w, px, py, 0) {
            consider(
                best,
                area,
                Hover::Widget {
                    mgr,
                    root,
                    ctrl: node,
                    ctrl_widget: w,
                    widget,
                },
            );
        }
    }
}

/// Returns `(ui_w, ui_h)` for the active run's UI plane (`3840x2160` on 16:9,
/// e.g. `5160x2160` on `3440x1440`, `3840x2880` on `1440x1080`).
fn ui_plane_size_for(out_w: u32, out_h: u32) -> (u32, u32) {
    larp_game::settings::ui_overlay_size(out_w, out_h).unwrap_or((3840, 2160))
}

fn ui_plane_size() -> Option<(u32, u32)> {
    let (w, h) = crate::settings::run_output()?;
    Some(ui_plane_size_for(w, h))
}

/// UI-pixel margin around the centered `3840x2160` Scaleform `ShowAll` stage.
/// Zero on all 16:9 outputs.
fn stage_margin_for(out_w: u32, out_h: u32) -> (f32, f32) {
    let (uw, uh) = ui_plane_size_for(out_w, out_h);
    (((uw as f32) - 3840.0) * 0.5, ((uh as f32) - 2160.0) * 0.5)
}

fn active_stage_margin() -> (f32, f32) {
    if !MAP_RETICLE_STAGE_SHIFTED.load(Ordering::Acquire) {
        return (0.0, 0.0);
    }
    let Some((w, h)) = crate::settings::run_output() else {
        return (0.0, 0.0);
    };
    stage_margin_for(w, h)
}

/// Maps normalized full-window cursor coordinates `(nx, ny)` into the `fwui`
/// root widget's normalized coordinates, accounting for Scaleform `ShowAll`
/// horizontal/vertical centering on non-16:9 aspect ratios.
fn screen_norm_to_stage_norm_for(
    nx: f32,
    ny: f32,
    root_w: f32,
    root_h: f32,
    out_w: u32,
    out_h: u32,
) -> (f32, f32) {
    if out_w == 0 || out_h == 0 || root_w <= 1e-4 || root_h <= 1e-4 {
        return (nx, ny);
    }
    let out_aspect = out_w as f32 / out_h as f32;
    let root_aspect = if root_w <= 1.5 && root_h <= 1.5 {
        16.0 / 9.0
    } else {
        root_w / root_h
    };
    let ratio = out_aspect / root_aspect;
    if (ratio - 1.0).abs() < 0.005 {
        (nx, ny)
    } else if ratio > 1.0 {
        (0.5 + (nx - 0.5) * ratio, ny)
    } else {
        (nx, 0.5 + (ny - 0.5) / ratio)
    }
}

fn screen_norm_to_stage_norm(nx: f32, ny: f32, root_w: f32, root_h: f32) -> (f32, f32) {
    let Some((out_w, out_h)) = crate::settings::run_output() else {
        return (nx, ny);
    };
    screen_norm_to_stage_norm_for(nx, ny, root_w, root_h, out_w, out_h)
}

/// Call-site hook at `MAP_NORM_TO_VP_SITE` (`0x23246fc` -> `0x2324770`):
/// converts normalized map cursor coords to Scaleform stage coordinates so the
/// Scaleform free reticle (which binds to `[handler + 0x140..0x144]` inside the
/// centered 16:9 stage) aligns with the viewport cursor on non-16:9 outputs.
extern "system" fn map_norm_to_stage_hook(ctx: usize, out: *mut [f32; 2], norm: *const [f32; 2]) {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: verified target in retail 1.0.2.1; identical ABI.
    unsafe {
        let orig: extern "system" fn(usize, *mut [f32; 2], *const [f32; 2]) =
            std::mem::transmute(base + MAP_NORM_TO_VP_TARGET);
        orig(ctx, out, norm);
        let (mx, my) = active_stage_margin();
        if (mx != 0.0 || my != 0.0) && ptr_ok(out as u64) {
            let mut p = out.read_unaligned();
            p[0] -= mx;
            p[1] -= my;
            out.write_unaligned(p);
        }
    }
}

/// Call-site hook at `MAP_CAM_CURSOR_SITE` (`0x2324757` -> `0x2a7ebe0`):
/// restores full-viewport coordinates for the map camera cursor state.
extern "system" fn map_cam_cursor_hook(cam_inner: usize, pos: *const [f32; 4]) {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: verified target in retail 1.0.2.1; 16-byte aligned Vec4 copy.
    unsafe {
        let orig: extern "system" fn(usize, *const [f32; 4]) =
            std::mem::transmute(base + MAP_CAM_CURSOR_TARGET);
        let (mx, my) = active_stage_margin();
        if (mx != 0.0 || my != 0.0) && ptr_ok(pos as u64) {
            let mut adj = Vec4(pos.read_unaligned());
            adj.0[0] += mx;
            adj.0[1] += my;
            orig(cam_inner, &adj.0);
        } else {
            orig(cam_inner, pos);
        }
    }
}

/// Call-site hook at `MAP_BLIP_HOVER_SITE` (`0x2323009` -> `0x2324d50`):
/// restores full-viewport coordinates for blip hover hit-testing.
extern "system" fn map_blip_hover_hook(handler: usize, out: usize, pos: *const [f32; 2]) {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: verified target in retail 1.0.2.1; identical ABI.
    unsafe {
        let orig: extern "system" fn(usize, usize, *const [f32; 2]) =
            std::mem::transmute(base + MAP_BLIP_HOVER_TARGET);
        let (mx, my) = active_stage_margin();
        if (mx != 0.0 || my != 0.0) && ptr_ok(pos as u64) {
            let mut adj = pos.read_unaligned();
            adj[0] += mx;
            adj[1] += my;
            orig(handler, out, &adj);
        } else {
            orig(handler, out, pos);
        }
    }
}

/// Call-site hook at `MAP_WAYPOINT_SITE` (`0x2324f38` -> `0x2a7eb60`):
/// restores full-viewport coordinates for map world-position / waypoint queries.
extern "system" fn map_waypoint_hook(
    cam_inner: usize,
    pos: *const [f32; 4],
    plane_z: f32,
    out: usize,
) {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: verified target in retail 1.0.2.1; 16-byte aligned Vec4 copy.
    unsafe {
        let orig: extern "system" fn(usize, *const [f32; 4], f32, usize) =
            std::mem::transmute(base + MAP_WAYPOINT_TARGET);
        let (mx, my) = active_stage_margin();
        if (mx != 0.0 || my != 0.0) && ptr_ok(pos as u64) {
            let mut adj = Vec4(pos.read_unaligned());
            adj.0[0] += mx;
            adj.0[1] += my;
            orig(cam_inner, &adj.0, plane_z, out);
        } else {
            orig(cam_inner, pos, plane_z, out);
        }
    }
}

/// Call-site hook at `MAP_HIT_INDEX_SITE` (`0x2324198` -> `0x22da890`):
/// restores full-viewport coordinates for map cursor region hit checks.
extern "system" fn map_hit_index_hook(cam_inner: usize, pos: *const [f32; 4]) -> u32 {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return u32::MAX;
    }
    // SAFETY: verified target in retail 1.0.2.1; 16-byte aligned Vec4 copy.
    unsafe {
        let orig: extern "system" fn(usize, *const [f32; 4]) -> u32 =
            std::mem::transmute(base + MAP_HIT_INDEX_TARGET);
        let (mx, my) = active_stage_margin();
        if (mx != 0.0 || my != 0.0) && ptr_ok(pos as u64) {
            let mut adj = Vec4(pos.read_unaligned());
            adj.0[0] += mx;
            adj.0[1] += my;
            orig(cam_inner, &adj.0)
        } else {
            orig(cam_inner, pos)
        }
    }
}

/// Call-site hook at `MAP_GET_PX_SITE_A/B` (`0x23237d2`, `0x23239fa` -> `0x23240d0`):
/// restores full-viewport coordinates when callers query the map cursor position.
extern "system" fn map_get_px_hook(handler: usize, out: *mut [f32; 2]) {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: verified target in retail 1.0.2.1; identical ABI.
    unsafe {
        let orig: extern "system" fn(usize, *mut [f32; 2]) =
            std::mem::transmute(base + MAP_GET_PX_TARGET);
        orig(handler, out);
        let (mx, my) = active_stage_margin();
        if (mx != 0.0 || my != 0.0) && ptr_ok(out as u64) {
            let mut p = out.read_unaligned();
            p[0] += mx;
            p[1] += my;
            out.write_unaligned(p);
        }
    }
}

/// Call-site hook at `MAP_GET_NORM_SITE` (`0x2323bc6` -> `0x2324330`):
/// restores full-viewport normalized coordinates when callers query cursor norm.
extern "system" fn map_get_norm_hook(handler: usize, out: *mut [f32; 2]) {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: verified target in retail 1.0.2.1; identical ABI.
    unsafe {
        let orig: extern "system" fn(usize, *mut [f32; 2]) =
            std::mem::transmute(base + MAP_GET_NORM_TARGET);
        orig(handler, out);
        let (mx, my) = active_stage_margin();
        if (mx != 0.0 || my != 0.0)
            && ptr_ok(out as u64)
            && let Some((uw, uh)) = ui_plane_size()
            && uw > 0
            && uh > 0
        {
            let mut p = out.read_unaligned();
            p[0] += mx / uw as f32;
            p[1] += my / uh as f32;
            out.write_unaligned(p);
        }
    }
}

/// Installs the 8 map cursor stage-offset call sites atomically so the Scaleform
/// free reticle matches viewport coordinates on non-16:9 aspect ratios for both
/// mouse and gamepad. Leaves `MAP_RETICLE_STAGE_SHIFTED = false` (pass-through)
/// unless every site matches and patches cleanly.
///
/// # Safety
/// `base` is the mapped retail 1.0.2.1 title image before title threads run.
unsafe fn install_map_reticle_stage_hooks(base: usize) {
    let sites: [(usize, [u8; 5], usize); 8] = [
        (MAP_NORM_TO_VP_SITE, MAP_NORM_TO_VP_BYTES, map_norm_to_stage_hook as *const () as usize),
        (MAP_CAM_CURSOR_SITE, MAP_CAM_CURSOR_BYTES, map_cam_cursor_hook as *const () as usize),
        (MAP_BLIP_HOVER_SITE, MAP_BLIP_HOVER_BYTES, map_blip_hover_hook as *const () as usize),
        (MAP_WAYPOINT_SITE, MAP_WAYPOINT_BYTES, map_waypoint_hook as *const () as usize),
        (MAP_HIT_INDEX_SITE, MAP_HIT_INDEX_BYTES, map_hit_index_hook as *const () as usize),
        (MAP_GET_PX_SITE_A, MAP_GET_PX_BYTES_A, map_get_px_hook as *const () as usize),
        (MAP_GET_PX_SITE_B, MAP_GET_PX_BYTES_B, map_get_px_hook as *const () as usize),
        (MAP_GET_NORM_SITE, MAP_GET_NORM_BYTES, map_get_norm_hook as *const () as usize),
    ];
    if !sites.iter().all(|(rva, bytes, _)| image_bytes(base, *rva, bytes.len()) == bytes) {
        tracing::warn!("widescreen: map reticle call-site signatures did not match");
        return;
    }
    let mut patched: Vec<(usize, [u8; 5])> = Vec::with_capacity(sites.len());
    for (rva, bytes, target) in sites {
        let site = base + rva;
        // SAFETY: verified 5-byte `E8` call site before title threads run.
        if let Err(e) = unsafe { larp_loader::call_site(site, &bytes, target) } {
            for &(prev_site, prev_bytes) in patched.iter().rev() {
                // SAFETY: `prev_site` was just patched by `call_site` before title threads run.
                let mut current = [0u8; 5];
                current.copy_from_slice(unsafe { std::slice::from_raw_parts(prev_site as *const u8, 5) });
                if let Err(re) = unsafe { larp_loader::patch(prev_site, &current, &prev_bytes) } {
                    tracing::warn!(
                        site = format_args!("{prev_site:#x}"),
                        "widescreen: map reticle rollback failed ({re})"
                    );
                }
            }
            tracing::warn!(site = format_args!("{site:#x}"), "widescreen: map reticle hook skipped ({e})");
            return;
        }
        patched.push((site, bytes));
    }
    MAP_RETICLE_STAGE_SHIFTED.store(true, Ordering::Release);
    tracing::info!("widescreen: map free reticle stage alignment hooked");
}

fn track_focus_mgr(base: usize, mgr: u64) {
    if base == 0 || !ptr_ok(mgr) {
        return;
    }
    // SAFETY: validated pointer; checks `fwuiFocusStackManager` vtable.
    if unsafe { (mgr as *const u64).read_unaligned() } != (base + FOCUS_MGR_VTABLE) as u64 {
        return;
    }
    let addr = mgr as usize;
    for slot in &LIVE_FOCUS_MGRS {
        if slot.load(Ordering::Relaxed) == addr {
            return;
        }
    }
    for slot in &LIVE_FOCUS_MGRS {
        if slot
            .compare_exchange(0, addr, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
}

fn forget_focus_mgr(mgr: u64) {
    let addr = mgr as usize;
    if addr == 0 {
        return;
    }
    for slot in &LIVE_FOCUS_MGRS {
        let _ = slot.compare_exchange(addr, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
}

unsafe extern "C" fn focus_mgr_seen(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers.
    let mgr = unsafe { (*regs).rcx };
    let base = BASE.load(Ordering::Acquire);
    track_focus_mgr(base, mgr);
}

unsafe extern "C" fn focus_mgr_dtor(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers.
    let mgr = unsafe { (*regs).rcx };
    forget_focus_mgr(mgr);
}

unsafe fn hit_test_wrapper(
    base: usize,
    wrapper: u64,
    nx: f32,
    ny: f32,
    best: &mut Option<(f32, Hover)>,
) {
    if !ptr_ok(wrapper) {
        return;
    }
    // SAFETY: live focus wrapper (`+0` object, `+8` kind: 0=controller, 1=manager).
    unsafe {
        let kind = ((wrapper + 8) as *const u8).read();
        let obj = (wrapper as *const u64).read_unaligned();
        if kind > 1 || !focus_input_active(obj) {
            return;
        }
        // Only `fwuiFocusController` (`0x61b9f10`) and `fwuiFocusManager` (`0x6314eb0`)
        // have focus-tree layout. The inline `+0x0c/+0x1c` lists also hold generic
        // `fwuiInputHandler` subclasses whose fields after `+0x3c` are unrelated.
        let vtbl = (obj as *const u64).read_unaligned();
        let is_mgr = if vtbl == (base + FOCUS_CTRL_VTABLE) as u64 {
            false
        } else if vtbl == (base + FOCUS_MGR_COMP_VTABLE) as u64 {
            true
        } else {
            return;
        };
        let Some(root_w) = widget_from_holder(((obj + 0x30) as *const u64).read_unaligned()) else {
            return;
        };
        if !widget_visible(root_w) {
            return;
        }
        let root_bounds = widget_bounds(base, top_root_widget(root_w));
        let (px, py) = match root_bounds {
            Some([rx, ry, rw, rh]) => {
                let (sx, sy) = screen_norm_to_stage_norm(nx, ny, rw, rh);
                if !LOGGED_MENU.swap(true, Ordering::Relaxed) {
                    tracing::info!(
                        mgr = is_mgr,
                        root = ?[rx, ry, rw, rh],
                        out = ?crate::settings::run_output(),
                        norm = ?[nx, ny],
                        stage = ?[sx, sy],
                        "menu mouse: active fwui screen coordinates"
                    );
                }
                (rx + sx * rw, ry + sy * rh)
            }
            None => (nx, ny),
        };
        walk_focus(base, is_mgr, obj, obj, px, py, 0, best);
    }
}

unsafe fn apply_hover(base: usize, hover: Hover) {
    // SAFETY: live focus objects on the title's UI thread; prologues verified at install.
    unsafe {
        let set_target = |mgr: bool, dest: u64, target: &HitTarget| {
            let (at, how) = if mgr {
                (FWUI_MGR_SET_TARGET, 2)
            } else {
                (FWUI_CTRL_SET_TARGET, 3)
            };
            let f: unsafe extern "C" fn(u64, *const HitTarget, u32) =
                std::mem::transmute(base + at);
            f(dest, target, how);
        };
        match hover {
            Hover::Widget {
                mgr,
                root,
                ctrl,
                ctrl_widget,
                widget,
            } => {
                let mut target = HitTarget::widget(widget);
                let get_slot: unsafe extern "C" fn(
                    u64,
                    u64,
                    *mut i32,
                    *mut i32,
                    *mut i32,
                    *mut i32,
                ) = std::mem::transmute(base + FWUI_WIDGET_FOCUS_SLOT);
                get_slot(
                    ctrl_widget,
                    widget,
                    &mut target.slot_idx,
                    &mut target.sub_idx,
                    &mut target.item_id0,
                    &mut target.item_id1,
                );
                if !mgr && ctrl != root {
                    let set_active_child: unsafe extern "C" fn(u64, u64) =
                        std::mem::transmute(base + FWUI_CTRL_SET_ACTIVE_CHILD);
                    let mut cur = ctrl;
                    for _ in 0..8 {
                        if cur == root {
                            break;
                        }
                        let parent = ((cur + 0x70) as *const u64).read_unaligned();
                        if !ptr_ok(parent)
                            || (parent as *const u64).read_unaligned()
                                != (base + FOCUS_CTRL_VTABLE) as u64
                        {
                            break;
                        }
                        set_active_child(parent, cur);
                        cur = parent;
                    }
                } else if ctrl != root {
                    set_target(mgr, root, &HitTarget::widget(ctrl_widget));
                }
                set_target(mgr, ctrl, &target);
            }
            Hover::ListItem {
                mgr,
                root,
                list,
                list_widget,
                id0,
            } => {
                if list != root {
                    set_target(mgr, root, &HitTarget::widget(list_widget));
                }
                let (current, wanted, how, process) = if mgr {
                    (0x190, 0x178, 2, FWUI_MGR_PROCESS_FOCUS)
                } else {
                    (0x19c, 0x180, 3, FWUI_CTRL_PROCESS_FOCUS)
                };
                if ((list + current) as *const i32).read_unaligned() != id0 {
                    ((list + wanted) as *mut u32).write_unaligned(id0 as u32);
                    ((list + wanted + 4) as *mut u32).write_unaligned(u32::MAX);
                    let f: unsafe extern "C" fn(u64, u32, u8) =
                        std::mem::transmute(base + process);
                    f(list, how, 1);
                }
            }
        }
    }
}

unsafe extern "C" fn ui_thread_update_before(_regs: *mut Regs) {
    if ui_mode() != UiMode::Menu {
        return;
    }
    let Some([nx, ny]) = mm::take_hover_if_moved() else {
        return;
    };
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: runs on the title's UI thread (`fwuiDataModel::Update`); every
        // focus stack manager is validated against `FOCUS_MGR_VTABLE`.
        unsafe {
            let mut best = None;
            for slot in &LIVE_FOCUS_MGRS {
                let mgr = slot.load(Ordering::Acquire) as u64;
                if !ptr_ok(mgr) {
                    continue;
                }
                if (mgr as *const u64).read_unaligned() != (base + FOCUS_MGR_VTABLE) as u64 {
                    let _ = slot.compare_exchange(
                        mgr as usize,
                        0,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                    continue;
                }
                let depth = ((mgr + 0x5c) as *const u32).read_unaligned() as usize;
                let entries = ((mgr + 0x60) as *const u64).read_unaligned();
                if !(1..=32).contains(&depth) || !ptr_ok(entries) {
                    continue;
                }
                let top = ((entries + ((depth - 1) * 8) as u64) as *const u64).read_unaligned();
                if !ptr_ok(top) {
                    continue;
                }
                // `fwuiFocusStackEntry` holds two inline arrays of 16-byte `Wrapper`
                // variants (`+0x1c/+0x20` and `+0x0c/+0x10`, matching `0x22bf000`) and
                // one array of 8-byte `Wrapper*` pointers (`+0x2c/+0x30`, matching
                // `UI_SCREENS_LOOP`). Match native input dispatch (`0x22bee30`) by
                // stopping at the first group that yields a hit so overlapping lower-
                // priority controls cannot steal focus from the group that handles A.
                let mut mgr_best = None;
                for (count_off, ptr_off) in [(0x1c_u64, 0x20_u64), (0x0c_u64, 0x10_u64)] {
                    let count = ((top + count_off) as *const u32).read_unaligned() as usize;
                    let ptr = ((top + ptr_off) as *const u64).read_unaligned();
                    if (1..=64).contains(&count) && ptr_ok(ptr) {
                        for i in 0..count {
                            hit_test_wrapper(base, ptr + (i * 16) as u64, nx, ny, &mut mgr_best);
                        }
                    }
                    if mgr_best.is_some() {
                        break;
                    }
                }
                if mgr_best.is_none() {
                    let count = ((top + 0x2c) as *const u32).read_unaligned() as usize;
                    let ptr = ((top + 0x30) as *const u64).read_unaligned();
                    if (1..=64).contains(&count) && ptr_ok(ptr) {
                        for i in 0..count {
                            let wrapper = ((ptr + (i * 8) as u64) as *const u64).read_unaligned();
                            hit_test_wrapper(base, wrapper, nx, ny, &mut mgr_best);
                        }
                    }
                }
                // Lower stack entries can still accept fallback input via `+0x0c/+0x10`
                // (`FOCUS_MGR_ON_INPUT` loop at `0x22bee08`).
                if mgr_best.is_none() && depth >= 2 {
                    for layer in (0..depth - 1).rev() {
                        let entry =
                            ((entries + (layer * 8) as u64) as *const u64).read_unaligned();
                        if !ptr_ok(entry) {
                            continue;
                        }
                        let count = ((entry + 0x0c) as *const u32).read_unaligned() as usize;
                        let ptr = ((entry + 0x10) as *const u64).read_unaligned();
                        if (1..=64).contains(&count) && ptr_ok(ptr) {
                            for i in 0..count {
                                hit_test_wrapper(base, ptr + (i * 16) as u64, nx, ny, &mut mgr_best);
                            }
                        }
                        if mgr_best.is_some() {
                            break;
                        }
                    }
                }
                if let Some((area, hover)) = mgr_best {
                    consider(&mut best, area, hover);
                }
            }
            if let Some((_, hover)) = best {
                apply_hover(base, hover);
            }
        }
    });
}

unsafe extern "C" fn ui_screens_before(regs: *mut Regs) {
    if UI_TICK_HOOKED.load(Ordering::Relaxed) || ui_mode() != UiMode::Menu {
        return;
    }
    let Some([nx, ny]) = mm::take_hover_if_moved() else {
        return;
    };
    let base = BASE.load(Ordering::Acquire);
    // SAFETY: `callhook`'s saved registers.
    let regs = unsafe { &*regs };
    let count = regs.rcx as u32 as usize;
    let screens = regs.rdx;
    if base == 0 || !(1..=64).contains(&count) || !ptr_ok(screens) {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: live focus objects; prologues verified at install.
        unsafe {
            let mut best = None;
            for i in 0..count {
                let wrapper = ((screens + (i * 8) as u64) as *const u64).read_unaligned();
                hit_test_wrapper(base, wrapper, nx, ny, &mut best);
            }
            if let Some((_, hover)) = best {
                apply_hover(base, hover);
            }
        }
    });
}

/// Installs the title menu hover-to-select and map cursor/pan/zoom hooks if the
/// loaded title matches the retail build.
///
/// # Safety
/// `base` is the mapped title image before any title thread runs.
pub unsafe fn install(blake3_hex: &str, base: usize) {
    if blake3_hex != RETAIL_BUILD {
        return;
    }
    BASE.store(base, Ordering::Release);
    // Always align the map free reticle for non-16:9 aspect ratios (benefits both
    // gamepad and mouse; zero-op on 16:9).
    // SAFETY: verified retail image before title threads run.
    unsafe { install_map_reticle_stage_hooks(base) };

    let menus_on = !std::env::var("LARP_MENU_MOUSE")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off"));
    MENUS_ON.store(menus_on, Ordering::Release);
    let same = |rva: usize, bytes: &[u8]| image_bytes(base, rva, bytes.len()) == bytes;

    // Controller zoom needs both the map update and close/dtor invalidation
    // hooks even when menu mouse is off, so a recreated camera at the same
    // address never inherits a stale stock floor.
    // SAFETY: verified retail image before title threads run; every prologue checked.
    match unsafe {
        callhook::hook_entry(base + MAP_UPDATE_ENTRY, &MAP_UPDATE_PROLOGUE, map_update_entered)
    } {
        Ok(()) => {
            let unbind_matched = same(MAP_UNBIND_INPUT, &MAP_UNBIND_CHECK);
            let unbind = if unbind_matched {
                unsafe {
                    callhook::hook_entry(base + MAP_UNBIND_INPUT, &MAP_UNBIND_PROLOGUE, map_unbound)
                }
            } else {
                Ok(())
            };
            let dtor = unsafe {
                callhook::hook_entry(base + MAP_DTOR_ENTRY, &MAP_DTOR_PROLOGUE, map_unbound)
            };
            let lifecycle_ok = unbind_matched && unbind.is_ok() && dtor.is_ok();
            MAP_LIFECYCLE_HOOKED.store(lifecycle_ok, Ordering::Release);
            if !unbind_matched {
                tracing::warn!("pause map: unbind signature mismatch; live zoom-out refresh disabled");
            }
            if menus_on {
                let bind = unsafe {
                    callhook::hook_entry(base + MAP_BIND_INPUT, &MAP_BIND_PROLOGUE, map_bind_entered)
                };
                if let Err(e) = bind.and(unbind).and(dtor) {
                    tracing::warn!("menu mouse: partial map hooks ({e})");
                }
                MAP_HOOKED.store(true, Ordering::Release);
            } else if let Err(e) = unbind.and(dtor) {
                tracing::warn!("pause map: partial lifecycle hooks ({e})");
            }
        }
        Err(e) => {
            MAP_LIFECYCLE_HOOKED.store(false, Ordering::Release);
            tracing::warn!("pause map: update hook skipped ({e})");
        }
    }
    if !menus_on {
        tracing::info!("menu mouse: disabled via LARP_MENU_MOUSE");
        return;
    }

    if MAP_HOOKED.load(Ordering::Relaxed)
        && same(MAP_ADD_TARGET_DELTA, &MAP_ADD_TARGET_DELTA_PROLOGUE)
    {
        match callhook::after_stub(map_cam_returned) {
            Ok(stub) => {
                MAP_CAM_AFTER.store(stub, Ordering::Relaxed);
                match unsafe {
                    callhook::redirect_call(
                        base + MAP_GET_CAM_SITE,
                        base + MAP_GET_CAM_TARGET,
                        map_get_cam_before,
                    )
                } {
                    Ok(()) => {
                        MAP_ZOOM_HOOKED.store(
                            same(MAP_ZOOM_STEP_PIVOT, &MAP_ZOOM_STEP_PIVOT_PROLOGUE),
                            Ordering::Release,
                        );
                        MAP_RAYCAST_OK.store(
                            same(MAP_SCREEN_NORM_TO_WORLD, &MAP_SCREEN_NORM_TO_WORLD_PROLOGUE),
                            Ordering::Release,
                        );
                        let helpers = same(MAP_SET_INTERIOR_MODE, &MAP_SET_INTERIOR_MODE_PROLOGUE)
                            && same(MAP_ON_DRAG_POST, &MAP_ON_DRAG_POST_PROLOGUE)
                            && same(MAP_SET_CURSOR_NORM, &MAP_SET_CURSOR_NORM_PROLOGUE)
                            && same(MAP_INIT_CURSOR, &MAP_INIT_CURSOR_PROLOGUE)
                            && same(MAP_SET_CURSOR_ACTIVE, &MAP_SET_CURSOR_ACTIVE_PROLOGUE)
                            && same(MAP_MARK_PANNED, &MAP_MARK_PANNED_PROLOGUE)
                            && same(MAP_MGR_RESET_IDLE, &MAP_MGR_RESET_IDLE_PROLOGUE);
                        MAP_HELPERS_OK.store(helpers, Ordering::Release);
                        if helpers
                            && let Err(e) = unsafe {
                                callhook::redirect_call(
                                    base + MAP_CENTER_CURSOR_SITE,
                                    base + MAP_SET_CURSOR_NORM,
                                    map_center_cursor_before,
                                )
                            }
                        {
                            tracing::warn!("menu mouse: map cursor recenter hook skipped ({e})");
                        }
                        tracing::info!(
                            zoom = map_zoom_hooked(),
                            raycast = MAP_RAYCAST_OK.load(Ordering::Relaxed),
                            helpers,
                            "menu mouse: map cursor, drag, and wheel zoom hooked"
                        );
                    }
                    Err(e) => tracing::warn!("menu mouse: map drag hook skipped ({e})"),
                }
            }
            Err(e) => tracing::warn!("menu mouse: map return stub failed ({e})"),
        }
    }

    let fwui = same(FWUI_GET_BOUNDS, &FWUI_GET_BOUNDS_PROLOGUE)
        && same(FWUI_IS_FOCUSABLE_WIDGET, &FWUI_IS_FOCUSABLE_WIDGET_PROLOGUE)
        && same(FWUI_WIDGET_FOCUS_SLOT, &FWUI_WIDGET_FOCUS_SLOT_PROLOGUE)
        && same(FWUI_CTRL_SET_ACTIVE_CHILD, &FWUI_CTRL_SET_ACTIVE_CHILD_PROLOGUE)
        && same(FWUI_DYN_CONTAINER_WIDGET, &FWUI_DYN_CONTAINER_WIDGET_PROLOGUE)
        && same(FWUI_DYN_LIST_WIDGET, &FWUI_DYN_LIST_WIDGET_PROLOGUE)
        && same(FWUI_LIST_ITEM_ID0, &FWUI_LIST_ITEM_ID0_PROLOGUE)
        && same(FWUI_CTRL_PROCESS_FOCUS, &FWUI_CTRL_PROCESS_FOCUS_PROLOGUE)
        && same(FWUI_CTRL_SET_TARGET, &FWUI_CTRL_SET_TARGET_PROLOGUE)
        && same(FWUI_MGR_PROCESS_FOCUS, &FWUI_MGR_PROCESS_FOCUS_PROLOGUE)
        && same(FWUI_MGR_SET_TARGET, &FWUI_MGR_SET_TARGET_PROLOGUE);
    if !fwui {
        tracing::warn!("menu mouse: fwui hover-to-select signatures did not match");
    } else {
        let tick_ready = same(UI_THREAD_UPDATE, &UI_THREAD_UPDATE_PROLOGUE)
            && same(FOCUS_MGR_ON_EVENT, &FOCUS_MGR_ON_EVENT_PROLOGUE)
            && same(FOCUS_MGR_ON_ACTIVATE, &FOCUS_MGR_ON_ACTIVATE_PROLOGUE)
            && same(FOCUS_MGR_ON_RESUME, &FOCUS_MGR_ON_RESUME_PROLOGUE)
            && same(FOCUS_MGR_ON_INPUT, &FOCUS_MGR_ON_INPUT_PROLOGUE)
            && same(FOCUS_MGR_DTOR, &FOCUS_MGR_DTOR_PROLOGUE);
        if tick_ready {
            // SAFETY: verified retail prologues before title threads run.
            let ok = unsafe {
                callhook::hook_entry(
                    base + FOCUS_MGR_ON_EVENT,
                    &FOCUS_MGR_ON_EVENT_PROLOGUE,
                    focus_mgr_seen,
                )
                .and_then(|()| {
                    callhook::hook_entry(
                        base + FOCUS_MGR_ON_ACTIVATE,
                        &FOCUS_MGR_ON_ACTIVATE_PROLOGUE,
                        focus_mgr_seen,
                    )
                })
                .and_then(|()| {
                    callhook::hook_entry(
                        base + FOCUS_MGR_ON_RESUME,
                        &FOCUS_MGR_ON_RESUME_PROLOGUE,
                        focus_mgr_seen,
                    )
                })
                .and_then(|()| {
                    callhook::hook_entry(
                        base + FOCUS_MGR_ON_INPUT,
                        &FOCUS_MGR_ON_INPUT_PROLOGUE,
                        focus_mgr_seen,
                    )
                })
                .and_then(|()| {
                    callhook::hook_entry(
                        base + FOCUS_MGR_DTOR,
                        &FOCUS_MGR_DTOR_PROLOGUE,
                        focus_mgr_dtor,
                    )
                })
                .and_then(|()| {
                    callhook::hook_entry(
                        base + UI_THREAD_UPDATE,
                        &UI_THREAD_UPDATE_PROLOGUE,
                        ui_thread_update_before,
                    )
                })
            };
            match ok {
                Ok(()) => {
                    UI_TICK_HOOKED.store(true, Ordering::Release);
                    tracing::info!("menu mouse: per-frame fwui hover-to-select hooked");
                }
                Err(e) => tracing::warn!("menu mouse: per-frame fwui tick hook skipped ({e})"),
            }
        }
        match unsafe {
            callhook::hook_entry(
                base + UI_SCREENS_LOOP,
                &UI_SCREENS_LOOP_PROLOGUE,
                ui_screens_before,
            )
        } {
            Ok(()) => tracing::info!("menu mouse: hover-to-select on title menus hooked"),
            Err(e) => tracing::warn!("menu mouse: hover-to-select hook skipped ({e})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{screen_norm_to_stage_norm_for, stage_margin_for};

    #[test]
    fn map_unzoom_refresh_uses_the_matching_cameras_stock_floor() {
        use super::{ask_map_unzoom, current_unzoom, map_min_zoom, refresh_map_zoom};
        let _guard = super::MAP_ZOOM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let mut camera = [0u128; 64];
        let cam = camera.as_mut_ptr() as u64;
        let map = (cam + 0x1c0) as *mut usize;
        let floor = (cam + 0x3a4) as *mut f32;
        let interior = (cam + 0x3cc) as *mut u8;
        // SAFETY: all fields are aligned and in this test's camera buffer.
        // The map field is checked for nonzero but never followed.
        unsafe {
            super::MAP_LIFECYCLE_HOOKED.store(false, std::sync::atomic::Ordering::Release);
            ask_map_unzoom(f32::NAN);
            assert_eq!(current_unzoom(), 2.);
            assert_eq!(map_min_zoom(map.cast(), 0.1), 0.1);
            map.write(cam as usize);
            // Without lifecycle invalidation hooks installed, map_min_zoom keeps
            // stock floor and never publishes a stale persistent renderer snapshot.
            floor.write(map_min_zoom(map.cast(), 0.1));
            assert_eq!(floor.read(), 0.1);
            ask_map_unzoom(4.);
            refresh_map_zoom(cam);
            assert_eq!(floor.read(), 0.1);
            super::MAP_LIFECYCLE_HOOKED.store(true, std::sync::atomic::Ordering::Release);
            ask_map_unzoom(2.);
            floor.write(map_min_zoom(map.cast(), 0.1));
            assert_eq!(floor.read(), 0.05);
            // A different camera observed by the bound handler clears the prior snapshot.
            refresh_map_zoom(cam + 16);
            assert_eq!(floor.read(), 0.05);
            ask_map_unzoom(4.);
            refresh_map_zoom(cam);
            assert_eq!(floor.read(), 0.05);
            // Re-establish on `cam`, then live-refresh works cleanly.
            ask_map_unzoom(2.);
            floor.write(map_min_zoom(map.cast(), 0.1));
            assert_eq!(floor.read(), 0.05);
            ask_map_unzoom(4.);
            refresh_map_zoom(cam);
            refresh_map_zoom(cam);
            assert_eq!(floor.read(), 0.025);
            interior.write(1);
            refresh_map_zoom(cam);
            assert_eq!(floor.read(), 0.1);
            interior.write(0);
            refresh_map_zoom(cam);
            assert_eq!(floor.read(), 0.025);
            ask_map_unzoom(1.);
            refresh_map_zoom(cam);
            assert_eq!(floor.read(), 0.1);
            ask_map_unzoom(2.);
            assert!(map_min_zoom(map.cast(), f32::NAN).is_nan());
            refresh_map_zoom(cam);
            assert_eq!(floor.read(), 0.1);
            assert_eq!(map_min_zoom(map.cast(), 0.1), 0.05);
            // Closing the map clears the snapshot so a new camera at the exact
            // same address cannot inherit the previous session's stock floor.
            super::forget_map();
            floor.write(0.2);
            refresh_map_zoom(cam);
            assert_eq!(floor.read(), 0.2);
            map.write(0);
            refresh_map_zoom(cam);
            assert_eq!(floor.read(), 0.2);
            assert_eq!(map_min_zoom(map.cast(), 0.1), 0.1);
            super::MAP_LIFECYCLE_HOOKED.store(false, std::sync::atomic::Ordering::Release);
        }
    }

    #[test]
    fn map_unzoom_selection_extent_and_far_plane_scope_strictly_to_active_exterior_map() {
        use super::{
            MAP_DRAW_RENDERER_OFFSET, MAP_STATE_OFFSET, MAP_UPDATE_RENDERER_OFFSET, ask_map_unzoom,
            forget_map, map_extent_cap_for_draw, map_far_plane_for_renderer,
            map_inv_selection_zoom_for_draw, map_min_zoom, map_selection_zoom_for_draw,
            map_selection_zoom_for_state, map_selection_zoom_for_update, refresh_map_zoom,
        };
        let _guard = super::MAP_ZOOM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let mut camera = [0u128; 64];
        let cam = camera.as_mut_ptr() as u64;
        let map_ptr_field = (cam + 0x1c0) as *mut u64;
        let floor = (cam + 0x3a4) as *mut f32;
        let interior = (cam + 0x3cc) as *mut u8;
        let map_addr: u64 = 0x0000_0001_2000_0000;
        let state = map_addr + MAP_STATE_OFFSET;
        let draw = map_addr + MAP_DRAW_RENDERER_OFFSET;
        let update = map_addr + MAP_UPDATE_RENDERER_OFFSET;
        let other = map_addr + 0x50000;

        // SAFETY: aligned fields inside this test's stack buffer; `map_addr` is never dereferenced.
        unsafe {
            super::MAP_LIFECYCLE_HOOKED.store(true, std::sync::atomic::Ordering::Release);
            forget_map();
            ask_map_unzoom(4.0);
            map_ptr_field.write(map_addr);
            interior.write(0);
            floor.write(map_min_zoom(map_ptr_field.cast(), 0.1));
            assert_eq!(floor.read(), 0.025);

            // Active exterior pause-map pointers clamp selection zoom up to stock_floor (0.1).
            assert_eq!(map_selection_zoom_for_state(state, 0.025), 0.1);
            assert_eq!(map_selection_zoom_for_update(update, 0.025), 0.1);
            assert_eq!(map_selection_zoom_for_draw(draw, 0.025), 0.1);
            assert!((map_inv_selection_zoom_for_draw(draw, 40.0) - 10.0).abs() < 1e-5);
            assert_eq!(map_extent_cap_for_draw(draw), 8192.0 * 4.0);
            assert_eq!(map_far_plane_for_renderer(update, 30000.0), 120000.0);
            assert_eq!(map_far_plane_for_renderer(draw, 30000.0), 120000.0);
            // Overflowing far-plane multiplication preserves the original finite value.
            assert_eq!(map_far_plane_for_renderer(draw, f32::MAX), f32::MAX);

            // Requested factor changing 4x -> 1x before refresh_map_zoom runs
            // keeps renderer clamping coherent with the camera's active 0.025 floor.
            ask_map_unzoom(1.0);
            assert_eq!(map_selection_zoom_for_update(update, 0.025), 0.1);
            assert_eq!(map_extent_cap_for_draw(draw), 8192.0 * 4.0);
            assert_eq!(map_far_plane_for_renderer(draw, 30000.0), 120000.0);
            ask_map_unzoom(4.0);

            // Zoom >= stock_floor is left unchanged.
            assert_eq!(map_selection_zoom_for_state(state, 0.25), 0.25);
            assert_eq!(map_selection_zoom_for_update(update, 0.25), 0.25);
            assert_eq!(map_selection_zoom_for_draw(draw, 0.25), 0.25);
            assert_eq!(map_inv_selection_zoom_for_draw(draw, 4.0), 4.0);

            // Unrelated renderers (e.g. minimap/radar) are never touched.
            assert_eq!(map_selection_zoom_for_state(other, 0.025), 0.025);
            assert_eq!(map_selection_zoom_for_update(other, 0.025), 0.025);
            assert_eq!(map_selection_zoom_for_draw(other, 0.025), 0.025);
            assert_eq!(map_inv_selection_zoom_for_draw(other, 40.0), 40.0);
            assert_eq!(map_extent_cap_for_draw(other), 8192.0);
            assert_eq!(map_far_plane_for_renderer(other, 30000.0), 30000.0);

            // Switching to interior disables all overrides immediately on refresh.
            interior.write(1);
            refresh_map_zoom(cam);
            assert_eq!(floor.read(), 0.1);
            assert_eq!(map_selection_zoom_for_state(state, 0.025), 0.025);
            assert_eq!(map_selection_zoom_for_update(update, 0.025), 0.025);
            assert_eq!(map_selection_zoom_for_draw(draw, 0.025), 0.025);
            assert_eq!(map_extent_cap_for_draw(draw), 8192.0);
            assert_eq!(map_far_plane_for_renderer(draw, 30000.0), 30000.0);

            // Switching back to exterior with 1x stock keeps everything untouched.
            interior.write(0);
            ask_map_unzoom(1.0);
            refresh_map_zoom(cam);
            assert_eq!(map_selection_zoom_for_update(update, 0.025), 0.025);
            assert_eq!(map_extent_cap_for_draw(draw), 8192.0);
            assert_eq!(map_far_plane_for_renderer(draw, 30000.0), 30000.0);

            // Closing the map clears snapshot so no renderer is affected.
            ask_map_unzoom(2.0);
            refresh_map_zoom(cam);
            assert_eq!(map_selection_zoom_for_update(update, 0.05), 0.1);
            // Camera replacement clears snapshot immediately so a reused renderer
            // address cannot inherit the prior camera's exterior override.
            refresh_map_zoom(cam + 16);
            assert_eq!(map_selection_zoom_for_update(update, 0.05), 0.05);
            assert_eq!(map_extent_cap_for_draw(draw), 8192.0);
            // Re-establish, then map pointer replacement also clears snapshot.
            floor.write(map_min_zoom(map_ptr_field.cast(), 0.1));
            assert_eq!(map_selection_zoom_for_update(update, 0.05), 0.1);
            map_ptr_field.write(map_addr + 0x1000);
            refresh_map_zoom(cam);
            assert_eq!(map_selection_zoom_for_update(update, 0.05), 0.05);
            // Missing camera (bound handler resolves None -> cam=0) clears snapshot
            // immediately so a reused renderer address cannot inherit it.
            map_ptr_field.write(map_addr);
            floor.write(map_min_zoom(map_ptr_field.cast(), 0.1));
            assert_eq!(map_selection_zoom_for_update(update, 0.05), 0.1);
            refresh_map_zoom(0);
            assert_eq!(map_selection_zoom_for_update(update, 0.05), 0.05);
            assert_eq!(map_extent_cap_for_draw(draw), 8192.0);
            // Re-establish, then closing via forget_map clears snapshot.
            floor.write(map_min_zoom(map_ptr_field.cast(), 0.1));
            forget_map();
            assert_eq!(map_selection_zoom_for_state(state, 0.05), 0.05);
            assert_eq!(map_selection_zoom_for_update(update, 0.05), 0.05);
            assert_eq!(map_extent_cap_for_draw(draw), 8192.0);
            assert_eq!(map_far_plane_for_renderer(draw, 30000.0), 30000.0);
            super::MAP_LIFECYCLE_HOOKED.store(false, std::sync::atomic::Ordering::Release);
        }
    }

    #[test]
    fn fallback_drag_scales_smoothly_down_to_extended_map_zoom_floor() {
        let [dx_stock, _] = super::drag_pixels_delta(10, 0, 0.0, 0.05);
        let [dx_wide, _] = super::drag_pixels_delta(10, 0, 0.0, 0.025);
        let [dx_floor, _] = super::drag_pixels_delta(10, 0, 0.0, 0.005);
        let [dx_below, _] = super::drag_pixels_delta(10, 0, 0.0, 0.004);
        assert!((dx_stock - (-500.0)).abs() < 1e-3);
        assert!((dx_wide - (-1000.0)).abs() < 1e-3);
        assert!((dx_floor - (-5000.0)).abs() < 1e-2);
        assert!((dx_below - (-25.0)).abs() < 1e-3);
    }

    #[test]
    fn stage_margin_matches_centered_16_9_ui_plane() {
        assert_eq!(stage_margin_for(3840, 2160), (0.0, 0.0));
        assert_eq!(stage_margin_for(2560, 1440), (0.0, 0.0));
        assert_eq!(stage_margin_for(1920, 1080), (0.0, 0.0));
        assert_eq!(stage_margin_for(3440, 1440), (660.0, 0.0));
        assert_eq!(stage_margin_for(3840, 1080), (1920.0, 0.0));
        assert_eq!(stage_margin_for(1440, 1080), (0.0, 360.0));
        assert_eq!(stage_margin_for(2560, 1600), (0.0, 120.0));
    }

    #[test]
    fn screen_norm_to_stage_norm_handles_ultrawide_narrow_and_expanded_roots() {
        // 16:9 stays identity.
        let (sx, sy) = screen_norm_to_stage_norm_for(0.25, 0.75, 3840.0, 2160.0, 2560, 1440);
        assert!((sx - 0.25).abs() < 1e-5 && (sy - 0.75).abs() < 1e-5);

        // 3440x1440 with 16:9 stage: screen x=440..3000 maps to stage 0.0..1.0.
        let (sx_left, sy_left) =
            screen_norm_to_stage_norm_for(440.0 / 3440.0, 0.5, 3840.0, 2160.0, 3440, 1440);
        let (sx_right, _) =
            screen_norm_to_stage_norm_for(3000.0 / 3440.0, 0.5, 3840.0, 2160.0, 3440, 1440);
        assert!(sx_left.abs() < 1e-4 && (sy_left - 0.5).abs() < 1e-5);
        assert!((sx_right - 1.0).abs() < 1e-4);

        // Normalized 1x1 root treats stage aspect as 16:9.
        let (sx_norm, _) =
            screen_norm_to_stage_norm_for(440.0 / 3440.0, 0.5, 1.0, 1.0, 3440, 1440);
        assert!(sx_norm.abs() < 1e-4);

        // If root already expanded to 5160x2160, no double-scaling.
        let (sx_exp, sy_exp) =
            screen_norm_to_stage_norm_for(0.2, 0.8, 5160.0, 2160.0, 3440, 1440);
        assert!((sx_exp - 0.2).abs() < 1e-5 && (sy_exp - 0.8).abs() < 1e-5);

        // 4:3 (1440x1080) with 16:9 stage: screen y=135..945 maps to stage 0.0..1.0.
        let (sx_43, sy_top) =
            screen_norm_to_stage_norm_for(0.3, 135.0 / 1080.0, 3840.0, 2160.0, 1440, 1080);
        let (_, sy_bot) =
            screen_norm_to_stage_norm_for(0.3, 945.0 / 1080.0, 3840.0, 2160.0, 1440, 1080);
        assert!((sx_43 - 0.3).abs() < 1e-5 && sy_top.abs() < 1e-4 && (sy_bot - 1.0).abs() < 1e-4);
    }
}
