//! GTA VI (`1.0.2.1`) Pause Map Interior Zoom & Multi-Story Floor Engine Bridge.
//!
//! GTA VI stores all map-enabled interiors in the `CMapInteriors` singleton (`g_MapInteriors` at
//! `0x07BC_7EA0`), loaded from `map_interiors_attr`:
//! - `+0x10` / `+0x18`: interior groups (`0x60` bytes each: canonical hash, world pos, rot, child
//!   hashes).
//! - `+0x28` / `+0x30`: sorted array of all map-enabled interior definitions (`0x48` bytes each),
//!   including explicit multi-story `FloorDef` records (`24` bytes each: `x, y, z, rot, flags, level`).
//! - `+0x60` / `+0x68`: hash map of currently activated interior floorplans (`0x60`-byte nodes),
//!   each containing a Swiss-table of loaded floors (`+0x08` / `+0x10`) and the currently displayed
//!   floor level (`+0x40`).
//! - `+0x98` / `+0xA0`: Swiss-table of interior AABBs & transforms (`0x610`-byte groups, 96-byte
//!   slots).
//! - `+0xC8`: `u64` hash of the single currently focused interior on the Pause Map.
//!
//! Vanilla GTA VI only activates an interior in `CMapInteriors` (setting `+0xC8`) when the local
//! player physically walks inside it, and `PauseMap_ComputeModeTarget` (`0x022C_6EA0`, mode `2`)
//! hardcodes the player's position as the target when zooming into an interior.
//!
//! This module discovers all map-enabled interiors dynamically from `g_MapInteriors` and
//! `g_InteriorProxyPool`, tracks the live Pause Map cursor via three verified `CallSite` hooks
//! (cleanly restored to stock 5-byte instructions on `on_unload`), activates whichever interior the
//! cursor hovers over using GTA VI's native `MapInt_Add` / `MapInt_Remove` API, redirects mode-2
//! zoom targets to the remote interior's world coordinates, and exposes multi-story floor level
//! inspection and switching via `gMapInt_SetFloor` (`0x02A7_FAF0`) + `PauseMap_SetMode(..., 4, 0)`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use viper_rt::hooks::{self, CallSite, HookStatus};
use viper_rt::link::game_addr;

/// `CMapInteriors**` singleton pointer.
const RVA_G_MAP_INTERIORS: u32 = 0x07BC_7EA0;
/// `CMapViewportMgr**` singleton pointer (holds active `CMapRenderer*` list at `+0x148/+0x158`).
const RVA_G_MAP_VIEWPORT_MGR: u32 = 0x07BC_7E60;
/// `CInteriorProxy` pool pointer (matching GTA VI 1.0.2.1 pool layout).
const RVA_INTERIOR_PROXY_POOL: u32 = 0x09E5_76C8;

/// Engine functions (verified against GTA VI 1.0.2.1).
const RVA_GET_MGR_1: u32 = 0x04EC_8B40;
const RVA_GET_MGR_2: u32 = 0x051C_C7D0;
const RVA_MAPINT_ADD: u32 = 0x01B6_28E0;
const RVA_MAPINT_REMOVE: u32 = 0x01B6_2C30;
const RVA_RESOLVE_CANONICAL: u32 = 0x01B6_3720;
const RVA_INSERT_FLOOR: u32 = 0x01CF_7260;
const RVA_SET_FLOOR: u32 = 0x02A7_FAF0;
const RVA_RESET_FLOOR: u32 = 0x02A7_FB30;
const RVA_PAUSEMAP_SET_MODE: u32 = 0x022C_6C00;
const RVA_PAUSEMAP_SET_INT_MODE: u32 = 0x022D_A980;
const RVA_PAUSEMAP_MOVE_CAM: u32 = 0x022C_74C0;
const RVA_GET_FLOOR_Z: u32 = 0x022C_82C0;
const RVA_QUAT_TO_HEADING: u32 = 0x0586_9870;

const PROLOGUE_MAPINT_ADD: [u8; 4] = [0x41, 0x57, 0x41, 0x56];
const PROLOGUE_MAPINT_REMOVE: [u8; 4] = [0x56, 0x57, 0x48, 0x83];
const PROLOGUE_INSERT_FLOOR: [u8; 4] = [0x41, 0x57, 0x41, 0x56];
const PROLOGUE_SET_FLOOR: [u8; 4] = [0x4C, 0x8B, 0x89, 0xC8];
const PROLOGUE_PAUSEMAP_SET_MODE: [u8; 4] = [0x41, 0x57, 0x41, 0x56];
const PROLOGUE_PAUSEMAP_SET_INT_MODE: [u8; 4] = [0x56, 0x57, 0x53, 0x48];
const PROLOGUE_GET_FLOOR_Z: [u8; 4] = [0x56, 0x44, 0x8B, 0x05];

/// Verified direct `call rel32` sites and stock 5-byte instructions.
const CALL_PAUSEMAP_UI_GET_CTRL: u32 = 0x0232_2EC3;
const RVA_PAUSEMAP_UI_GET_CTRL: u32 = 0x0232_4020;
const ORIG_CALL_PAUSEMAP_UI_GET_CTRL: [u8; 5] = [0xE8, 0x58, 0x11, 0x00, 0x00];

const CALL_PAUSEMAP_COMPUTE_MODE_TARGET: u32 = 0x022C_6CD9;
const RVA_PAUSEMAP_COMPUTE_MODE_TARGET: u32 = 0x022C_6EA0;
const ORIG_CALL_PAUSEMAP_COMPUTE_MODE_TARGET: [u8; 5] = [0xE8, 0xC2, 0x01, 0x00, 0x00];

const CALL_PAUSEMAP_CAN_ZOOM_INT: u32 = 0x0232_3B8E;
const RVA_PAUSEMAP_CAN_ZOOM_INT: u32 = 0x022D_B0D0;
const ORIG_CALL_PAUSEMAP_CAN_ZOOM_INT: [u8; 5] = [0xE8, 0x3D, 0x75, 0xFB, 0xFF];

/// `CMapInteriors` struct offsets.
const MI_GROUPS_PTR_OFF: usize = 0x10;
const MI_GROUPS_COUNT_OFF: usize = 0x18;
const MI_GROUP_STRIDE: usize = 0x60;
const MI_DEFS_PTR_OFF: usize = 0x28;
const MI_DEFS_COUNT_OFF: usize = 0x30;
const MI_DEF_STRIDE: usize = 0x48;
const MI_LOADED_FLAG_OFF: usize = 0x38;
const MI_ACTIVE_BUCKETS_OFF: usize = 0x60;
const MI_ACTIVE_BUCKET_COUNT_OFF: usize = 0x68;
const MI_AABB_GROUP_COUNT_OFF: usize = 0x98;
const MI_AABB_GROUPS_PTR_OFF: usize = 0xA0;
const MI_FOCUSED_HASH_OFF: usize = 0xC8;

/// `CMapInteriorManager` offsets.
const MGR_PLAYER_INTERIOR_HASH_OFF: usize = 0x60;

/// `PauseMapCtrl` offsets.
const PM_CURSOR_POS_OFF: usize = 0x300;
const PM_ZOOM_OFF: usize = 0x314;
const PM_IS_INTERIOR_MODE_OFF: usize = 0x3CC;

/// `CInteriorProxy` pool & object offsets (matches GTA VI 1.0.2.1 pool header).
const POOL_SLOTS_OFF: usize = 0x00;
const POOL_STRIDE_OFF: usize = 0x08;
const POOL_CAP_OFF: usize = 0x0C;
const POOL_FLAGS_OFF: usize = 0x28;
const POOL_LIVE_MASK_OFF: usize = 0x30;
const PROXY_ROT_QUAT_OFF: usize = 0x10;
const PROXY_POS_OFF: usize = 0x20;
const PROXY_NAME_HASH_OFF: usize = 0x110;

/// Active interior floor Swiss-table geometry (`0x1D0` bytes/group: 16 ctrl bytes + 16 * 28B slots).
const FLOOR_GROUP_STRIDE: usize = 0x1D0;
const FLOOR_SLOT_STRIDE: usize = 0x1C;

/// `CMapInteriorRenderer` streamed floor-asset Swiss-table geometry (`0x190` bytes/group:
/// 16 ctrl bytes + 16 * 24B slots: `+0x00 u64 hash`, `+0x0C u32 count`, `+0x10 FloorAsset*`).
const MAP_REND_INT_OFF: usize = 0x1A4E0;
const INT_REND_ASSET_COUNT_OFF: usize = 0x7C0;
const INT_REND_ASSET_PTR_OFF: usize = 0x7C8;
const ASSET_GROUP_STRIDE: usize = 0x190;
const ASSET_SLOT_STRIDE: usize = 0x18;
const FLOOR_ASSET_STRIDE: usize = 0x28;
const FLOOR_ASSET_LEVEL_OFF: usize = 0x1C;
/// Estimated vertical spacing between adjacent floors (metres) when synthesizing Z for streamed levels.
const FLOOR_Z_STEP_M: f32 = 3.5;

/// `g_MapInteriors + 0x98/+0xA0` AABB Swiss-table geometry (`0x610` bytes/group: 16 ctrl + 16 * 96B).
const AABB_GROUP_STRIDE: usize = 0x610;
const AABB_SLOT_STRIDE: usize = 0x60;

/// Sentinel passed to `MapInt_Add` for the interior's default floor level (`-99`).
pub const DEFAULT_FLOOR_SENTINEL: i32 = -99;
const RAD_TO_DEG: f32 = 57.295_776;

/// Lock-free state shared between our `CallSite` hooks and the main-thread tick.
static MOD_ENABLED: AtomicBool = AtomicBool::new(true);
static HOOKS_INSTALLED: AtomicBool = AtomicBool::new(false);
static PAUSE_MAP_CTRL: AtomicUsize = AtomicUsize::new(0);
static PAUSE_MAP_HEARTBEAT: AtomicU32 = AtomicU32::new(0);
static PAUSE_CURSOR_X_BITS: AtomicU32 = AtomicU32::new(0);
static PAUSE_CURSOR_Y_BITS: AtomicU32 = AtomicU32::new(0);
static PAUSE_ZOOM_BITS: AtomicU32 = AtomicU32::new(0);
static PAUSE_IS_INT_MODE: AtomicBool = AtomicBool::new(false);

/// Active remote interior target coordinates used by `PauseMap_ComputeModeTarget` (mode 2)
/// and `CanZoomIntoInterior` so remote interiors never snap back to the player.
static REMOTE_ACTIVE_HASH: AtomicU64 = AtomicU64::new(0);
static REMOTE_TARGET_X_BITS: AtomicU32 = AtomicU32::new(0);
static REMOTE_TARGET_Y_BITS: AtomicU32 = AtomicU32::new(0);
static REMOTE_TARGET_Z_BITS: AtomicU32 = AtomicU32::new(0);
static REMOTE_TARGET_RADIUS_BITS: AtomicU32 = AtomicU32::new(0);
static SNAP_RADIUS_BITS: AtomicU32 = AtomicU32::new(35.0f32.to_bits());

static MODE2_REDIRECT_HITS: AtomicU32 = AtomicU32::new(0);
static CAN_ZOOM_OVERRIDE_HITS: AtomicU32 = AtomicU32::new(0);

static mut PATCHED_UI_GET_CTRL: [u8; 5] = [0; 5];
static mut PATCHED_COMPUTE_MODE_TARGET: [u8; 5] = [0; 5];
static mut PATCHED_CAN_ZOOM_INT: [u8; 5] = [0; 5];

/// Coarse Leonida geographic region for organizing the Interior Directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    ViceCity,
    LeonidaKeys,
    Grassrivers,
    PortGellhorn,
    Ambrosia,
    MountKalaga,
}

impl Region {
    pub const ALL: [Region; 6] = [
        Region::ViceCity,
        Region::LeonidaKeys,
        Region::Grassrivers,
        Region::PortGellhorn,
        Region::Ambrosia,
        Region::MountKalaga,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Region::ViceCity => "Vice City",
            Region::LeonidaKeys => "Leonida Keys",
            Region::Grassrivers => "Grassrivers",
            Region::PortGellhorn => "Port Gellhorn",
            Region::Ambrosia => "Ambrosia",
            Region::MountKalaga => "Mount Kalaga",
        }
    }

    pub const fn short_tag(self) -> &'static str {
        match self {
            Region::ViceCity => "VC",
            Region::LeonidaKeys => "Keys",
            Region::Grassrivers => "Grass",
            Region::PortGellhorn => "PGH",
            Region::Ambrosia => "Amb",
            Region::MountKalaga => "Kalaga",
        }
    }

    /// Classifies a world `(x, y)` coordinate into its nearest Leonida region.
    pub fn from_xy(x: f32, y: f32) -> Self {
        if y < -2400.0 {
            Region::LeonidaKeys
        } else if y > 2600.0 {
            Region::MountKalaga
        } else if x < -1400.0 && y > 400.0 {
            Region::PortGellhorn
        } else if x < -900.0 && y <= 400.0 {
            Region::Grassrivers
        } else if x >= -900.0 && y > 800.0 {
            Region::Ambrosia
        } else {
            Region::ViceCity
        }
    }
}

/// One discrete floor / elevation slice of an interior map.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloorInfo {
    pub level: i32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub rot_deg: f32,
}

/// One map-enabled interior discovered from GTA VI's `CMapInteriors` + `CInteriorProxy` tables.
#[derive(Clone, Debug)]
pub struct MapInteriorEntry {
    pub hash: u64,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub rot_deg: f32,
    pub footprint_radius: f32,
    pub region: Region,
    pub floors: Vec<FloorInfo>,
}

impl MapInteriorEntry {
    /// Display title (concise readable label with region tag and short hash).
    pub fn display_name(&self) -> String {
        let short = (self.hash & 0xFFFF_FFFF) as u32;
        format!("Interior {:08X} ({})", short, self.region.short_tag())
    }

    /// Floor count (`>= 1`).
    pub fn floor_count(&self) -> usize {
        self.floors.len().max(1)
    }

    /// Whether this interior has multiple selectable levels.
    pub fn is_multi_story(&self) -> bool {
        self.floors.len() > 1
    }
}

/// Live snapshot of the Pause Map state observed via our hooks.
#[derive(Clone, Copy, Debug, Default)]
pub struct PauseMapSnapshot {
    pub ctrl: usize,
    pub heartbeat: u32,
    pub cursor_x: f32,
    pub cursor_y: f32,
    pub zoom: f32,
    pub is_interior_mode: bool,
}

/// Result of cycling or setting an interior floor level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloorChangeResult {
    pub floor_index_1based: usize,
    pub floor_count: usize,
    pub level: i32,
    pub z: f32,
}

#[inline]
unsafe fn rd<T: Copy>(addr: usize) -> T {
    ptr::read_unaligned(addr as *const T)
}

#[inline]
fn prologue_matches(rva: u32, expected: [u8; 4]) -> bool {
    let addr = game_addr(rva);
    if addr == 0 {
        return false;
    }
    let got: [u8; 4] = unsafe { rd(addr) };
    got == expected
}

/// Verifies all engine prologues required by Interior Map Zoom on GTA VI `1.0.2.1`.
pub fn verify_signatures() -> bool {
    prologue_matches(RVA_MAPINT_ADD, PROLOGUE_MAPINT_ADD)
        && prologue_matches(RVA_MAPINT_REMOVE, PROLOGUE_MAPINT_REMOVE)
        && prologue_matches(RVA_INSERT_FLOOR, PROLOGUE_INSERT_FLOOR)
        && prologue_matches(RVA_SET_FLOOR, PROLOGUE_SET_FLOOR)
        && prologue_matches(RVA_PAUSEMAP_SET_MODE, PROLOGUE_PAUSEMAP_SET_MODE)
        && prologue_matches(RVA_PAUSEMAP_SET_INT_MODE, PROLOGUE_PAUSEMAP_SET_INT_MODE)
        && prologue_matches(RVA_GET_FLOOR_Z, PROLOGUE_GET_FLOOR_Z)
}

/// Updates the lock-free enable flag and snap radius shared with the Pause Map hooks.
pub fn sync_hook_config(enabled: bool, snap_radius_m: f32) {
    MOD_ENABLED.store(enabled, Ordering::Relaxed);
    SNAP_RADIUS_BITS.store(snap_radius_m.to_bits(), Ordering::Relaxed);
}

/// Updates the remote interior focus coordinates read by the mode-2 zoom redirect hook.
pub fn set_remote_hook_target(entry: Option<&MapInteriorEntry>, active_z: f32) {
    match entry {
        Some(e) => {
            REMOTE_TARGET_X_BITS.store(e.x.to_bits(), Ordering::Relaxed);
            REMOTE_TARGET_Y_BITS.store(e.y.to_bits(), Ordering::Relaxed);
            REMOTE_TARGET_Z_BITS.store(active_z.to_bits(), Ordering::Relaxed);
            REMOTE_TARGET_RADIUS_BITS.store(e.footprint_radius.to_bits(), Ordering::Relaxed);
            REMOTE_ACTIVE_HASH.store(e.hash, Ordering::Release);
        }
        None => {
            REMOTE_ACTIVE_HASH.store(0, Ordering::Release);
        }
    }
}

/// Returns the latest Pause Map snapshot recorded by the UI hook.
pub fn pause_map_snapshot() -> PauseMapSnapshot {
    PauseMapSnapshot {
        ctrl: PAUSE_MAP_CTRL.load(Ordering::Acquire),
        heartbeat: PAUSE_MAP_HEARTBEAT.load(Ordering::Acquire),
        cursor_x: f32::from_bits(PAUSE_CURSOR_X_BITS.load(Ordering::Relaxed)),
        cursor_y: f32::from_bits(PAUSE_CURSOR_Y_BITS.load(Ordering::Relaxed)),
        zoom: f32::from_bits(PAUSE_ZOOM_BITS.load(Ordering::Relaxed)),
        is_interior_mode: PAUSE_IS_INT_MODE.load(Ordering::Relaxed),
    }
}

/// Returns cumulative `(mode2_redirects, can_zoom_overrides)` observed by the hooks.
pub fn hook_hit_counts() -> (u32, u32) {
    (
        MODE2_REDIRECT_HITS.load(Ordering::Relaxed),
        CAN_ZOOM_OVERRIDE_HITS.load(Ordering::Relaxed),
    )
}

/// Pure distance-squared check used by both `CanZoomIntoInterior` override and catalog picking.
#[inline]
pub fn point_within_radius_2d(px: f32, py: f32, cx: f32, cy: f32, radius: f32) -> bool {
    if !px.is_finite() || !py.is_finite() || !cx.is_finite() || !cy.is_finite() || radius <= 0.0 {
        return false;
    }
    let dx = px - cx;
    let dy = py - cy;
    (dx * dx + dy * dy) <= (radius * radius)
}

/// Picks the closest interior in `catalog` whose effective latch radius (`max(footprint, snap)`)
/// contains the Pause Map cursor `(cx, cy)`.
pub fn find_hovered_interior(
    catalog: &[MapInteriorEntry],
    cx: f32,
    cy: f32,
    snap_radius_m: f32,
) -> Option<usize> {
    if !cx.is_finite() || !cy.is_finite() {
        return None;
    }
    let mut best_idx: Option<usize> = None;
    let mut best_dist_sq = f32::MAX;
    for (idx, entry) in catalog.iter().enumerate() {
        let eff_r = entry.footprint_radius.max(snap_radius_m);
        let dx = cx - entry.x;
        let dy = cy - entry.y;
        let d2 = dx * dx + dy * dy;
        if d2 <= eff_r * eff_r && d2 < best_dist_sq {
            best_dist_sq = d2;
            best_idx = Some(idx);
        }
    }
    best_idx
}

/// Sorts and deduplicates floors by ascending `(level, z)` so floor cycling moves predictably
/// from lowest level (basement/ground) upward.
pub fn normalize_floors(floors: &mut Vec<FloorInfo>) {
    floors.sort_by(|a, b| {
        a.level
            .cmp(&b.level)
            .then_with(|| a.z.total_cmp(&b.z))
    });
    floors.dedup_by_key(|f| f.level);
}

/// Computes the next floor index when cycling by `delta` (`+1` up, `-1` down) with clean wrap.
#[inline]
pub fn step_floor_index(cur_idx: usize, count: usize, delta: i32) -> usize {
    if count <= 1 {
        return 0;
    }
    let c = count as i64;
    let next = ((cur_idx as i64) + (delta as i64)).rem_euclid(c);
    next as usize
}

/// Hook 1: `PauseMapUI_Update -> GetPauseMapCtrl` (`0x0232_2EC3 -> 0x0232_4020`).
/// Records the live `PauseMapCtrl*`, cursor `(x, y)`, zoom, and interior mode into lock-free
/// atomics without allocating or touching engine pools from the UI update call.
unsafe extern "C" fn hooked_pausemap_ui_get_ctrl(arg: usize) -> usize {
    let orig: unsafe extern "C" fn(usize) -> usize =
        core::mem::transmute(game_addr(RVA_PAUSEMAP_UI_GET_CTRL));
    let ctrl = orig(arg);
    if ctrl >= 0x10000 {
        let cx = rd::<f32>(ctrl + PM_CURSOR_POS_OFF);
        let cy = rd::<f32>(ctrl + PM_CURSOR_POS_OFF + 4);
        let zoom = rd::<f32>(ctrl + PM_ZOOM_OFF);
        let in_int = rd::<u8>(ctrl + PM_IS_INTERIOR_MODE_OFF) != 0;
        PAUSE_MAP_CTRL.store(ctrl, Ordering::Release);
        PAUSE_CURSOR_X_BITS.store(cx.to_bits(), Ordering::Relaxed);
        PAUSE_CURSOR_Y_BITS.store(cy.to_bits(), Ordering::Relaxed);
        PAUSE_ZOOM_BITS.store(zoom.to_bits(), Ordering::Relaxed);
        PAUSE_IS_INT_MODE.store(in_int, Ordering::Relaxed);
        PAUSE_MAP_HEARTBEAT.fetch_add(1, Ordering::Release);
    }
    ctrl
}

/// Hook 2: `PauseMap_SetMode -> PauseMap_ComputeModeTarget` (`0x022C_6CD9 -> 0x022C_6EA0`).
/// In vanilla GTA VI, mode `2` (entering interior zoom) overwrites `*out_pos` with the player's
/// own world coordinates (`MAP_STATE + 0x420`). When inspecting a remote interior, we redirect
/// `*out_pos` to that remote interior's coordinates & active floor elevation instead.
unsafe extern "C" fn hooked_compute_mode_target(
    ctrl: usize,
    mode: u8,
    out_pos: *mut [f32; 4],
    out_zoom: *mut f32,
    out_arg5: *mut f32,
    out_arg6: *mut f32,
    out_arg7: *mut u32,
) {
    let orig: unsafe extern "C" fn(
        usize,
        u8,
        *mut [f32; 4],
        *mut f32,
        *mut f32,
        *mut f32,
        *mut u32,
    ) = core::mem::transmute(game_addr(RVA_PAUSEMAP_COMPUTE_MODE_TARGET));

    orig(ctrl, mode, out_pos, out_zoom, out_arg5, out_arg6, out_arg7);

    if mode == 2 && MOD_ENABLED.load(Ordering::Relaxed) && !out_pos.is_null() {
        let remote_hash = REMOTE_ACTIVE_HASH.load(Ordering::Acquire);
        if remote_hash != 0 {
            let tx = f32::from_bits(REMOTE_TARGET_X_BITS.load(Ordering::Relaxed));
            let ty = f32::from_bits(REMOTE_TARGET_Y_BITS.load(Ordering::Relaxed));
            let tz = f32::from_bits(REMOTE_TARGET_Z_BITS.load(Ordering::Relaxed));
            if tx.is_finite() && ty.is_finite() && tz.is_finite() {
                let get_z: extern "C" fn() -> f32 =
                    core::mem::transmute(game_addr(RVA_GET_FLOOR_Z));
                let live_z = get_z();
                let z = if live_z.is_finite() && live_z != 0.0 {
                    live_z
                } else {
                    tz
                };
                ptr::write_unaligned(out_pos, [tx, ty, z, 0.0]);
                MODE2_REDIRECT_HITS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Hook 3: `PauseMapUI_ZoomHandler -> CanZoomIntoInterior` (`0x0232_3B8E -> 0x022D_B0D0`).
/// Allows zooming into an active remote interior smoothly even while its map bounds cache is
/// still warming up on the first frame.
unsafe extern "C" fn hooked_can_zoom_into_interior(ctrl: usize) -> u8 {
    let orig: unsafe extern "C" fn(usize) -> u8 =
        core::mem::transmute(game_addr(RVA_PAUSEMAP_CAN_ZOOM_INT));
    let stock = orig(ctrl);
    if stock != 0 {
        return stock;
    }
    if MOD_ENABLED.load(Ordering::Relaxed) && ctrl >= 0x10000 {
        let remote_hash = REMOTE_ACTIVE_HASH.load(Ordering::Acquire);
        if remote_hash != 0 {
            let cx = rd::<f32>(ctrl + PM_CURSOR_POS_OFF);
            let cy = rd::<f32>(ctrl + PM_CURSOR_POS_OFF + 4);
            let tx = f32::from_bits(REMOTE_TARGET_X_BITS.load(Ordering::Relaxed));
            let ty = f32::from_bits(REMOTE_TARGET_Y_BITS.load(Ordering::Relaxed));
            let fp_r = f32::from_bits(REMOTE_TARGET_RADIUS_BITS.load(Ordering::Relaxed));
            let snap_r = f32::from_bits(SNAP_RADIUS_BITS.load(Ordering::Relaxed));
            if point_within_radius_2d(cx, cy, tx, ty, fp_r.max(snap_r)) {
                CAN_ZOOM_OVERRIDE_HITS.fetch_add(1, Ordering::Relaxed);
                return 1;
            }
        }
    }
    0
}

/// Installs the three verified Pause Map `CallSite` hooks (idempotent).
pub fn install_hooks() -> bool {
    if HOOKS_INSTALLED.load(Ordering::Acquire) {
        return true;
    }
    if !verify_signatures() {
        return false;
    }
    let base = hooks::game_base();
    let size = hooks::game_size();
    if base == 0 {
        return false;
    }
    let calls = [
        CallSite {
            call_rva: CALL_PAUSEMAP_UI_GET_CTRL,
            original_rva: RVA_PAUSEMAP_UI_GET_CTRL,
            replacement: hooked_pausemap_ui_get_ctrl as *const c_void,
        },
        CallSite {
            call_rva: CALL_PAUSEMAP_COMPUTE_MODE_TARGET,
            original_rva: RVA_PAUSEMAP_COMPUTE_MODE_TARGET,
            replacement: hooked_compute_mode_target as *const c_void,
        },
        CallSite {
            call_rva: CALL_PAUSEMAP_CAN_ZOOM_INT,
            original_rva: RVA_PAUSEMAP_CAN_ZOOM_INT,
            replacement: hooked_can_zoom_into_interior as *const c_void,
        },
    ];
    match unsafe { hooks::redirect_with_tail_jumps(base, size, &calls, &[]) } {
        Ok(HookStatus::Installed) => {
            unsafe {
                PATCHED_UI_GET_CTRL = rd(base + CALL_PAUSEMAP_UI_GET_CTRL as usize);
                PATCHED_COMPUTE_MODE_TARGET =
                    rd(base + CALL_PAUSEMAP_COMPUTE_MODE_TARGET as usize);
                PATCHED_CAN_ZOOM_INT = rd(base + CALL_PAUSEMAP_CAN_ZOOM_INT as usize);
            }
            HOOKS_INSTALLED.store(true, Ordering::Release);
            true
        }
        Ok(HookStatus::AlreadyPatched) => false,
        Err(_) => false,
    }
}

/// Restores all three hooked call sites back to stock 5-byte instructions on mod unload.
pub fn uninstall_hooks() {
    MOD_ENABLED.store(false, Ordering::Release);
    REMOTE_ACTIVE_HASH.store(0, Ordering::Release);
    PAUSE_MAP_CTRL.store(0, Ordering::Release);

    if HOOKS_INSTALLED.swap(false, Ordering::AcqRel) {
        let base = hooks::game_base();
        let size = hooks::game_size();
        if base != 0 {
            unsafe {
                let p1 = PATCHED_UI_GET_CTRL;
                let p2 = PATCHED_COMPUTE_MODE_TARGET;
                let p3 = PATCHED_CAN_ZOOM_INT;
                let _ = hooks::patch_bytes(
                    base,
                    size,
                    CALL_PAUSEMAP_UI_GET_CTRL,
                    &ORIG_CALL_PAUSEMAP_UI_GET_CTRL,
                    &p1,
                    false,
                );
                let _ = hooks::patch_bytes(
                    base,
                    size,
                    CALL_PAUSEMAP_COMPUTE_MODE_TARGET,
                    &ORIG_CALL_PAUSEMAP_COMPUTE_MODE_TARGET,
                    &p2,
                    false,
                );
                let _ = hooks::patch_bytes(
                    base,
                    size,
                    CALL_PAUSEMAP_CAN_ZOOM_INT,
                    &ORIG_CALL_PAUSEMAP_CAN_ZOOM_INT,
                    &p3,
                    false,
                );
            }
        }
    }
}

/// Returns the live `CMapInteriors*` singleton, or `0` if not yet initialized.
unsafe fn get_map_interiors() -> usize {
    let pp = game_addr(RVA_G_MAP_INTERIORS);
    if pp < 0x10000 {
        return 0;
    }
    let ptr = rd::<usize>(pp);
    if ptr < 0x10000 {
        return 0;
    }
    if rd::<u8>(ptr + MI_LOADED_FLAG_OFF) != 1 {
        return 0;
    }
    ptr
}

/// Returns the live `CMapInteriorManager*`, or `0` if unavailable.
unsafe fn get_map_interior_mgr() -> usize {
    let f1: extern "C" fn() = core::mem::transmute(game_addr(RVA_GET_MGR_1));
    let f2: extern "C" fn() -> usize = core::mem::transmute(game_addr(RVA_GET_MGR_2));
    f1();
    let mgr = f2();
    if mgr < 0x10000 { 0 } else { mgr }
}

/// Returns the interior hash the player is currently physically inside (`0` if outdoors).
pub fn current_player_interior_hash() -> u64 {
    if !verify_signatures() {
        return 0;
    }
    unsafe {
        let mgr = get_map_interior_mgr();
        if mgr == 0 {
            return 0;
        }
        rd::<u64>(mgr + MGR_PLAYER_INTERIOR_HASH_OFF)
    }
}

/// Returns true if `CMapInteriorManager` currently reports Pause Map interior zoom available
/// (either the player is physically inside an interior or a remote interior entry is active).
pub fn is_interior_zoom_available() -> bool {
    if !verify_signatures() {
        return false;
    }
    unsafe {
        let mgr = get_map_interior_mgr();
        if mgr == 0 {
            return false;
        }
        rd::<u64>(mgr + MGR_PLAYER_INTERIOR_HASH_OFF) != 0 || rd::<u16>(mgr + 0x20) != 0
    }
}

/// Returns `g_MapInteriors + 0xC8` (the currently focused interior hash on the Pause Map).
pub fn current_focused_interior_hash() -> u64 {
    unsafe {
        let mi = get_map_interiors();
        if mi == 0 {
            return 0;
        }
        rd::<u64>(mi + MI_FOCUSED_HASH_OFF)
    }
}

/// Looks up an active interior entry in `g_MapInteriors + 0x60` by `hash`.
unsafe fn find_active_entry(mi: usize, hash: u64) -> usize {
    if mi == 0 || hash == 0 {
        return 0;
    }
    let bcount = rd::<u32>(mi + MI_ACTIVE_BUCKET_COUNT_OFF) as u64;
    let buckets = rd::<usize>(mi + MI_ACTIVE_BUCKETS_OFF);
    if bcount == 0 || buckets < 0x10000 {
        return 0;
    }
    let bidx = (hash % bcount) as usize;
    let mut node = rd::<usize>(buckets + bidx * 8);
    let mut guard = 0usize;
    while node >= 0x10000 && guard < 256 {
        if rd::<u64>(node) == hash {
            return node;
        }
        node = rd::<usize>(node + 0x58);
        guard += 1;
    }
    0
}

/// Reads all distinct floor levels present in the streamed vector map asset for `hash`
/// from `g_MapViewportMgr` (`0x07BC_7E60`) -> `renderer[i] + 0x1A4E0 + 0x7C0/+0x7C8`.
pub fn read_streamed_floor_levels(hash: u64) -> Vec<i32> {
    let mut levels = Vec::new();
    if hash == 0 {
        return levels;
    }
    unsafe {
        let mgr_pp = game_addr(RVA_G_MAP_VIEWPORT_MGR);
        if mgr_pp < 0x10000 {
            return levels;
        }
        let mgr = rd::<usize>(mgr_pp);
        if mgr < 0x10000 {
            return levels;
        }
        let n_rend = (rd::<u32>(mgr + 0x158) as usize).min(8);
        for i in 0..n_rend {
            let rend = rd::<usize>(mgr + 0x148 + i * 8);
            if rend < 0x10000 {
                continue;
            }
            let int_rend = rend + MAP_REND_INT_OFF;
            let group_count = rd::<u32>(int_rend + INT_REND_ASSET_COUNT_OFF) as usize;
            let groups = rd::<usize>(int_rend + INT_REND_ASSET_PTR_OFF);
            if group_count == 0 || group_count > 1024 || groups < 0x10000 {
                continue;
            }
            for g in 0..group_count {
                let gbase = groups + g * ASSET_GROUP_STRIDE;
                for s in 0..16usize {
                    let ctrl = rd::<u8>(gbase + s);
                    if (ctrl & 0x80) != 0 {
                        continue;
                    }
                    let slot = gbase + 0x10 + s * ASSET_SLOT_STRIDE;
                    if rd::<u64>(slot) != hash {
                        continue;
                    }
                    let floor_cnt = rd::<u32>(slot + 0x0C) as usize;
                    let floor_ptr = rd::<usize>(slot + 0x10);
                    if floor_cnt > 0 && floor_cnt <= 64 && floor_ptr >= 0x10000 {
                        for f in 0..floor_cnt {
                            let lvl = rd::<i32>(floor_ptr + f * FLOOR_ASSET_STRIDE + FLOOR_ASSET_LEVEL_OFF);
                            if !levels.contains(&lvl) {
                                levels.push(lvl);
                            }
                        }
                    }
                }
            }
            if !levels.is_empty() {
                break;
            }
        }
    }
    levels.sort_unstable();
    levels
}

/// Inserts a floor level into `active_entry + 0x08` using GTA VI's native `InsertFloor`
/// (`0x01CF_7260`) if not already present.
unsafe fn insert_floor_into_active(
    node: usize,
    level: i32,
    x: f32,
    y: f32,
    z: f32,
    rot_deg: f32,
) {
    #[repr(C)]
    struct InsertOut {
        groups: usize,
        _pad: u32,
        slot_idx: u32,
        inserted: u8,
        _tail: [u8; 7],
    }
    let mut out = InsertOut {
        groups: 0,
        _pad: 0,
        slot_idx: 0,
        inserted: 0,
        _tail: [0; 7],
    };
    let insert_fn: extern "C" fn(usize, *mut InsertOut, *const i32) =
        core::mem::transmute(game_addr(RVA_INSERT_FLOOR));
    insert_fn(node + 0x08, &mut out as *mut InsertOut, &level as *const i32);
    if out.groups < 0x10000 {
        return;
    }
    let g = (out.slot_idx >> 4) as usize;
    let lane = (out.slot_idx & 0xF) as usize;
    let slot = out.groups + g * FLOOR_GROUP_STRIDE + 0x10 + lane * FLOOR_SLOT_STRIDE;
    if out.inserted != 0 {
        *(slot as *mut i32) = level;
        *(slot.wrapping_add(0x04) as *mut f32) = x;
        *(slot.wrapping_add(0x08) as *mut f32) = y;
        *(slot.wrapping_add(0x0C) as *mut f32) = z;
        *(slot.wrapping_add(0x10) as *mut f32) = rot_deg;
        *(slot.wrapping_add(0x14) as *mut u32) = 0;
        *(slot.wrapping_add(0x18) as *mut i32) = level;
    }
}

/// Discovers any extra floor levels from the streamed vector map asset for `hash` and registers
/// them into `g_MapInteriors + 0x60`'s floor Swiss-table so BOTH GTA VI's native Pause Map floor
/// selector (`0x022C_6A50`) and our Floor Up / Floor Down controls see every level!
pub fn sync_streamed_floors_into_active(hash: u64) -> usize {
    if hash == 0 || !verify_signatures() {
        return 0;
    }
    let streamed = read_streamed_floor_levels(hash);
    if streamed.is_empty() {
        return 0;
    }
    unsafe {
        let mi = get_map_interiors();
        let node = find_active_entry(mi, hash);
        if node == 0 {
            return 0;
        }
        let existing = read_raw_node_floors(node);
        let base = existing.first().copied().unwrap_or(FloorInfo {
            level: 0,
            x: 0.0,
            y: 0.0,
            z: 0.0,
            rot_deg: 0.0,
        });
        let mut added = 0usize;
        for &lvl in &streamed {
            if !existing.iter().any(|f| f.level == lvl) {
                let z = base.z + (lvl - base.level) as f32 * FLOOR_Z_STEP_M;
                insert_floor_into_active(node, lvl, base.x, base.y, z, base.rot_deg);
                added += 1;
            }
        }
        existing.len() + added
    }
}

unsafe fn read_raw_node_floors(node: usize) -> Vec<FloorInfo> {
    let group_count = rd::<u32>(node + 0x08) as usize;
    let groups = rd::<usize>(node + 0x10);
    let mut floors = Vec::new();
    if group_count > 0 && group_count <= 256 && groups >= 0x10000 {
        for g in 0..group_count {
            let gbase = groups + g * FLOOR_GROUP_STRIDE;
            for s in 0..16usize {
                let ctrl = rd::<u8>(gbase + s);
                if (ctrl & 0x80) == 0 {
                    let slot = gbase + 0x10 + s * FLOOR_SLOT_STRIDE;
                    let level = rd::<i32>(slot);
                    let x = rd::<f32>(slot + 0x04);
                    let y = rd::<f32>(slot + 0x08);
                    let z = rd::<f32>(slot + 0x0C);
                    let rot_deg = rd::<f32>(slot + 0x10);
                    floors.push(FloorInfo {
                        level,
                        x,
                        y,
                        z,
                        rot_deg,
                    });
                }
            }
        }
    }
    normalize_floors(&mut floors);
    floors
}

/// Reads the live floors and currently displayed floor level of the active interior `hash`
/// directly from `g_MapInteriors + 0x60`'s floor Swiss-table (first syncing any newly streamed
/// floors from `CMapInteriorRenderer`).
pub fn read_active_interior_floors(hash: u64) -> Option<(i32, Vec<FloorInfo>)> {
    if hash == 0 {
        return None;
    }
    let _ = sync_streamed_floors_into_active(hash);
    unsafe {
        let mi = get_map_interiors();
        let node = find_active_entry(mi, hash);
        if node == 0 {
            return None;
        }
        let displayed_level = rd::<i32>(node + 0x40);
        let floors = read_raw_node_floors(node);
        Some((displayed_level, floors))
    }
}

/// Reads the live `GetFloorZ` (`0x022C_82C0`) elevation for the currently focused interior.
pub fn current_floor_z() -> f32 {
    if !verify_signatures() {
        return 0.0;
    }
    unsafe {
        let f: extern "C" fn() -> f32 = core::mem::transmute(game_addr(RVA_GET_FLOOR_Z));
        f()
    }
}

/// Counts how many entries in `mgr + 0x18` (`0x20`-byte records, canonical hash at `+0x10`)
/// match `canon_hash`.
unsafe fn count_mgr_forced_entries(mgr: usize, canon_hash: u64) -> usize {
    let cnt = rd::<u16>(mgr + 0x20) as usize;
    let ptr = rd::<usize>(mgr + 0x18);
    if ptr < 0x10000 || cnt == 0 || cnt > 256 {
        return 0;
    }
    let mut hits = 0usize;
    for i in 0..cnt {
        if rd::<u64>(ptr + i * 0x20 + 0x10) == canon_hash {
            hits += 1;
        }
    }
    hits
}

/// Activates a remote interior on the Pause Map via GTA VI's native `MapInt_Add` (`0x01B6_28E0`).
/// Returns `true` if `g_MapInteriors + 0xC8` now points to `entry.hash`.
pub fn activate_remote_interior(entry: &MapInteriorEntry, floor_level: i32) -> bool {
    if !verify_signatures() {
        return false;
    }
    unsafe {
        let mgr = get_map_interior_mgr();
        if mgr == 0 {
            return false;
        }
        // If the same archetype hash is already forced at the same XY spot, just update floor;
        // if it's a different physical building sharing the same archetype hash, replace it.
        if count_mgr_forced_entries(mgr, entry.hash) > 0 {
            let prev_x = f32::from_bits(REMOTE_TARGET_X_BITS.load(Ordering::Relaxed));
            let prev_y = f32::from_bits(REMOTE_TARGET_Y_BITS.load(Ordering::Relaxed));
            let same_spot = (prev_x - entry.x) * (prev_x - entry.x)
                + (prev_y - entry.y) * (prev_y - entry.y)
                < 4.0;
            if same_spot && current_focused_interior_hash() == entry.hash {
                if floor_level != DEFAULT_FLOOR_SENTINEL {
                    let _ = set_focused_floor_level(floor_level);
                }
                set_remote_hook_target(Some(entry), current_floor_z());
                return true;
            }
            remove_remote_interior(entry.hash);
        }
        let add_fn: extern "C" fn(usize, u64, i32, *const [f32; 4], f32) =
            core::mem::transmute(game_addr(RVA_MAPINT_ADD));
        #[repr(align(16))]
        struct AlignedVec4([f32; 4]);
        let pos = AlignedVec4([entry.x, entry.y, entry.z, 0.0]);
        add_fn(mgr, entry.hash, floor_level, &pos.0 as *const [f32; 4], entry.rot_deg);
        set_remote_hook_target(Some(entry), entry.z);
        current_focused_interior_hash() == entry.hash
    }
}

/// Removes a previously activated remote interior via GTA VI's native `MapInt_Remove`
/// (`0x01B6_2C30`), leaving any interior the player is genuinely inside untouched.
pub fn remove_remote_interior(hash: u64) {
    if hash == 0 || !verify_signatures() {
        set_remote_hook_target(None, 0.0);
        return;
    }
    unsafe {
        let mgr = get_map_interior_mgr();
        if mgr != 0 {
            let rem_fn: extern "C" fn(usize, u64) =
                core::mem::transmute(game_addr(RVA_MAPINT_REMOVE));
            // Drain all matching forced entries from `mgr + 0x18`.
            let mut guard = 0usize;
            while count_mgr_forced_entries(mgr, hash) > 0 && guard < 16 {
                rem_fn(mgr, hash);
                guard += 1;
            }
            // If `MapInt_Remove` queued cleanup asynchronously on the map thread, restore
            // `g_MapInteriors + 0xC8` immediately to the player's actual interior (or 0).
            let mi = get_map_interiors();
            let player_int = rd::<u64>(mgr + MGR_PLAYER_INTERIOR_HASH_OFF);
            if mi != 0 && rd::<u64>(mi + MI_FOCUSED_HASH_OFF) == hash && player_int != hash {
                *(mi.wrapping_add(MI_FOCUSED_HASH_OFF) as *mut u64) = player_int;
            }
        }
    }
    if REMOTE_ACTIVE_HASH.load(Ordering::Acquire) == hash {
        set_remote_hook_target(None, 0.0);
    }
}

/// Switches the currently focused interior's displayed floor level via `gMapInt_SetFloor`
/// (`0x02A7_FAF0`), and refreshes the Pause Map view (`PauseMap_SetMode(..., 4, 0)`) if zoomed in.
pub fn set_focused_floor_level(level: i32) -> Option<FloorChangeResult> {
    if !verify_signatures() {
        return None;
    }
    let hash = current_focused_interior_hash();
    if hash == 0 {
        return None;
    }
    unsafe {
        let mi = get_map_interiors();
        if mi == 0 {
            return None;
        }
        // Sync any streamed floors and ensure `level` exists in the active floor Swiss-table so
        // `MapRenderer` and `GetFloorZ` both resolve it cleanly.
        let _ = sync_streamed_floors_into_active(hash);
        let node = find_active_entry(mi, hash);
        if node != 0 {
            let existing = read_raw_node_floors(node);
            if !existing.iter().any(|f| f.level == level) {
                let base = existing.first().copied().unwrap_or(FloorInfo {
                    level: 0,
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    rot_deg: 0.0,
                });
                let z = base.z + (level - base.level) as f32 * FLOOR_Z_STEP_M;
                insert_floor_into_active(node, level, base.x, base.y, z, base.rot_deg);
            }
        }
        let set_floor: extern "C" fn(usize, i32) = core::mem::transmute(game_addr(RVA_SET_FLOOR));
        set_floor(mi, level);

        let snap = pause_map_snapshot();
        if snap.ctrl >= 0x10000 && snap.is_interior_mode {
            let set_mode: extern "C" fn(usize, u8, u8) =
                core::mem::transmute(game_addr(RVA_PAUSEMAP_SET_MODE));
            set_mode(snap.ctrl, 4, 0);
        }
    }

    let (disp, floors) = read_active_interior_floors(hash)?;
    if floors.is_empty() {
        return Some(FloorChangeResult {
            floor_index_1based: 1,
            floor_count: 1,
            level: disp,
            z: current_floor_z(),
        });
    }
    let idx = floors.iter().position(|f| f.level == disp).unwrap_or(0);
    let f = floors[idx];
    if REMOTE_ACTIVE_HASH.load(Ordering::Acquire) == hash {
        REMOTE_TARGET_Z_BITS.store(f.z.to_bits(), Ordering::Relaxed);
    }
    Some(FloorChangeResult {
        floor_index_1based: idx + 1,
        floor_count: floors.len(),
        level: f.level,
        z: f.z,
    })
}

/// Cycles the currently focused interior's floor level up (`delta = +1`) or down (`delta = -1`).
pub fn cycle_focused_floor(delta: i32) -> Option<FloorChangeResult> {
    let hash = current_focused_interior_hash();
    if hash == 0 {
        return None;
    }
    let (cur_level, floors) = read_active_interior_floors(hash)?;
    if floors.len() <= 1 {
        let f = floors.first().copied().unwrap_or(FloorInfo {
            level: cur_level,
            x: 0.0,
            y: 0.0,
            z: current_floor_z(),
            rot_deg: 0.0,
        });
        return Some(FloorChangeResult {
            floor_index_1based: 1,
            floor_count: floors.len().max(1),
            level: f.level,
            z: f.z,
        });
    }
    let cur_idx = floors.iter().position(|f| f.level == cur_level).unwrap_or(0);
    let next_idx = step_floor_index(cur_idx, floors.len(), delta);
    set_focused_floor_level(floors[next_idx].level)
}

/// Resets the currently focused interior back to its default floor level (`0x02A7_FB30`).
pub fn reset_focused_floor() {
    if !verify_signatures() {
        return;
    }
    unsafe {
        let mi = get_map_interiors();
        if mi != 0 {
            let reset_fn: extern "C" fn(usize) = core::mem::transmute(game_addr(RVA_RESET_FLOOR));
            reset_fn(mi);
        }
    }
}

/// Pans the open Pause Map camera directly to `entry` and zooms into its interior view.
pub fn focus_pause_map_on_interior(entry: &MapInteriorEntry) -> bool {
    if !verify_signatures() {
        return false;
    }
    let snap = pause_map_snapshot();
    if snap.ctrl < 0x10000 {
        return false;
    }
    unsafe {
        #[repr(align(16))]
        struct AlignedVec4([f32; 4]);
        let pos = AlignedVec4([entry.x, entry.y, entry.z, 0.0]);
        let move_cam: extern "C" fn(usize, *const [f32; 4]) =
            core::mem::transmute(game_addr(RVA_PAUSEMAP_MOVE_CAM));
        move_cam(snap.ctrl, &pos.0 as *const [f32; 4]);
        let set_int: extern "C" fn(usize, u8, u8) =
            core::mem::transmute(game_addr(RVA_PAUSEMAP_SET_INT_MODE));
        set_int(snap.ctrl, 1, 0);
    }
    true
}

/// Looks up an AABB record in `g_MapInteriors + 0x98/+0xA0` to estimate footprint radius.
unsafe fn lookup_aabb_radius(mi: usize, hash: u64) -> Option<f32> {
    let gcount = rd::<u32>(mi + MI_AABB_GROUP_COUNT_OFF) as usize;
    let groups = rd::<usize>(mi + MI_AABB_GROUPS_PTR_OFF);
    if gcount == 0 || gcount > 4096 || groups < 0x10000 {
        return None;
    }
    for g in 0..gcount {
        let gbase = groups + g * AABB_GROUP_STRIDE;
        for s in 0..16usize {
            let ctrl = rd::<u8>(gbase + s);
            if (ctrl & 0x80) == 0 {
                let slot = gbase + 0x10 + s * AABB_SLOT_STRIDE;
                if rd::<u64>(slot) == hash {
                    let min_x = rd::<f32>(slot + 0x10);
                    let min_y = rd::<f32>(slot + 0x14);
                    let max_x = rd::<f32>(slot + 0x20);
                    let max_y = rd::<f32>(slot + 0x24);
                    let hx = (max_x - min_x).abs() * 0.5;
                    let hy = (max_y - min_y).abs() * 0.5;
                    let r = libm_hypot(hx, hy);
                    if r.is_finite() && r > 1.0 && r < 500.0 {
                        return Some(r);
                    }
                }
            }
        }
    }
    None
}

#[inline]
fn libm_hypot(a: f32, b: f32) -> f32 {
    let s = a * a + b * b;
    if s <= 0.0 || !s.is_finite() {
        return 0.0;
    }
    // Newton-Raphson sqrt in no_std.
    let mut x = s;
    let mut i = 0;
    while i < 8 {
        x = 0.5 * (x + s / x);
        i += 1;
    }
    x
}

/// Builds the complete catalog of map-enabled interiors by scanning `g_MapInteriors + 0x28`
/// (`map_interiors_attr` definitions), `g_MapInteriors + 0x10` (groups), `g_MapInteriors + 0x98`
/// (AABBs), and `g_InteriorProxyPool` (live world positions & rotations).
pub fn build_catalog() -> Vec<MapInteriorEntry> {
    let mut entries = Vec::new();
    if !verify_signatures() {
        return entries;
    }
    unsafe {
        let mi = get_map_interiors();
        if mi == 0 {
            return entries;
        }
        let def_ptr = rd::<usize>(mi + MI_DEFS_PTR_OFF);
        let def_count = rd::<u16>(mi + MI_DEFS_COUNT_OFF) as usize;
        if def_ptr < 0x10000 || def_count == 0 || def_count > 4096 {
            return entries;
        }

        // 1. Collect world positions & headings from `CInteriorProxy` pool keyed by canonical hash.
        let mut proxy_locs: Vec<(u64, f32, f32, f32, f32)> = Vec::new();
        let resolve_fn: extern "C" fn(usize, *mut u64, u64) =
            core::mem::transmute(game_addr(RVA_RESOLVE_CANONICAL));
        let quat_heading_fn: extern "C" fn(*const [f32; 4], *const [f32; 4]) -> f32 =
            core::mem::transmute(game_addr(RVA_QUAT_TO_HEADING));

        let pool_pp = game_addr(RVA_INTERIOR_PROXY_POOL);
        if pool_pp >= 0x10000 {
            let pool = rd::<usize>(pool_pp);
            if pool >= 0x10000 {
                let slots = rd::<usize>(pool + POOL_SLOTS_OFF);
                let stride = rd::<u32>(pool + POOL_STRIDE_OFF) as usize;
                let cap = rd::<u32>(pool + POOL_CAP_OFF) as usize;
                let flags = rd::<usize>(pool + POOL_FLAGS_OFF);
                let live_mask = rd::<u32>(pool + POOL_LIVE_MASK_OFF);
                if slots >= 0x10000 && flags >= 0x10000 && stride >= 0x120 && cap <= 16384 {
                    for i in 0..cap {
                        let fl = rd::<u32>(flags + i * 4);
                        if (fl & live_mask) != live_mask {
                            continue;
                        }
                        let proxy = slots + i * stride;
                        let raw_hash = rd::<u64>(proxy + PROXY_NAME_HASH_OFF);
                        if raw_hash == 0 {
                            continue;
                        }
                        let mut canon: u64 = 0;
                        resolve_fn(mi, &mut canon as *mut u64, raw_hash);
                        if canon == 0 {
                            continue;
                        }
                        let px = rd::<f32>(proxy + PROXY_POS_OFF);
                        let py = rd::<f32>(proxy + PROXY_POS_OFF + 4);
                        let pz = rd::<f32>(proxy + PROXY_POS_OFF + 8);
                        if !px.is_finite() || !py.is_finite() || !pz.is_finite() {
                            continue;
                        }
                        if px == 0.0 && py == 0.0 && pz == 0.0 {
                            continue;
                        }
                        #[repr(align(16))]
                        struct Aligned4([f32; 4]);
                        let q = Aligned4([
                            rd::<f32>(proxy + PROXY_ROT_QUAT_OFF),
                            rd::<f32>(proxy + PROXY_ROT_QUAT_OFF + 4),
                            rd::<f32>(proxy + PROXY_ROT_QUAT_OFF + 8),
                            rd::<f32>(proxy + PROXY_ROT_QUAT_OFF + 12),
                        ]);
                        let p = Aligned4([px, py, pz, 0.0]);
                        let yaw_rad = quat_heading_fn(&q.0 as *const [f32; 4], &p.0 as *const [f32; 4]);
                        let rot_deg = if yaw_rad.is_finite() {
                            yaw_rad * RAD_TO_DEG
                        } else {
                            0.0
                        };
                        // Keep every physical building instance (e.g., multiple shops/safehouses
                        // sharing an archetype hash), skipping only duplicate proxies at the same
                        // XY spot (< 5 m).
                        let dup = proxy_locs.iter().any(|&(h, x, y, _, _)| {
                            h == canon && (x - px) * (x - px) + (y - py) * (y - py) < 25.0
                        });
                        if !dup {
                            proxy_locs.push((canon, px, py, pz, rot_deg));
                        }
                    }
                }
            }
        }

        // 2. Also collect group overrides from `g_MapInteriors + 0x10` (`0x60` bytes each).
        let grp_ptr = rd::<usize>(mi + MI_GROUPS_PTR_OFF);
        let grp_count = rd::<u16>(mi + MI_GROUPS_COUNT_OFF) as usize;
        let mut group_locs: Vec<(u64, f32, f32, f32, f32)> = Vec::new();
        if grp_ptr >= 0x10000 && grp_count > 0 && grp_count <= 2048 {
            for i in 0..grp_count {
                let g = grp_ptr + i * MI_GROUP_STRIDE;
                let h = rd::<u64>(g);
                let gx = rd::<f32>(g + 0x20);
                let gy = rd::<f32>(g + 0x24);
                let gz = rd::<f32>(g + 0x28);
                let grot = rd::<f32>(g + 0x30);
                if h != 0 && gx.is_finite() && gy.is_finite() && (gx != 0.0 || gy != 0.0) {
                    group_locs.push((h, gx, gy, gz, if grot.is_finite() { grot } else { 0.0 }));
                }
            }
        }

        // 3. Walk every definition in `g_MapInteriors + 0x28` (`0x48` bytes each).
        for i in 0..def_count {
            let rec = def_ptr + i * MI_DEF_STRIDE;
            let hash = rd::<u64>(rec);
            if hash == 0 {
                continue;
            }
            let def = rec + 0x08;
            let floor_ptr = rd::<usize>(def + 0x30);
            let floor_count = rd::<u16>(def + 0x38) as usize;

            let mut floors = Vec::new();
            if floor_ptr >= 0x10000 && floor_count > 0 && floor_count <= 64 {
                for f in 0..floor_count {
                    let fp = floor_ptr + f * 0x18;
                    let fx = rd::<f32>(fp);
                    let fy = rd::<f32>(fp + 0x04);
                    let fz = rd::<f32>(fp + 0x08);
                    let frot = rd::<f32>(fp + 0x0C);
                    let level = rd::<i32>(fp + 0x14);
                    if fx.is_finite() && fy.is_finite() && fz.is_finite() {
                        floors.push(FloorInfo {
                            level,
                            x: fx,
                            y: fy,
                            z: fz,
                            rot_deg: if frot.is_finite() { frot } else { 0.0 },
                        });
                    }
                }
                normalize_floors(&mut floors);
            }

            let footprint_radius = lookup_aabb_radius(mi, hash).unwrap_or(24.0).clamp(12.0, 220.0);

            // Emit one catalog entry per physical `CInteriorProxy` matching `hash` (so every
            // physical shop, apartment, and safehouse across Leonida can be hover-zoomed).
            let mut emitted_any = false;
            for &(ph, px, py, pz, prot) in &proxy_locs {
                if ph == hash {
                    entries.push(MapInteriorEntry {
                        hash,
                        x: px,
                        y: py,
                        z: pz,
                        rot_deg: prot,
                        footprint_radius,
                        region: Region::from_xy(px, py),
                        floors: floors.clone(),
                    });
                    emitted_any = true;
                }
            }
            if emitted_any {
                continue;
            }

            // Fallback: explicit FloorDef or group coordinates (`g_MapInteriors + 0x10`).
            let loc = floors
                .first()
                .filter(|f| f.x != 0.0 || f.y != 0.0)
                .map(|f| (f.x, f.y, f.z, f.rot_deg))
                .or_else(|| {
                    group_locs
                        .iter()
                        .find(|(h, ..)| *h == hash)
                        .map(|&(_, x, y, z, r)| (x, y, z, r))
                });

            let Some((x, y, z, rot_deg)) = loc else {
                continue;
            };

            entries.push(MapInteriorEntry {
                hash,
                x,
                y,
                z,
                rot_deg,
                footprint_radius,
                region: Region::from_xy(x, y),
                floors,
            });
        }
    }

    // Sort multi-story buildings first, then largest footprints first, then by region & hash.
    entries.sort_by(|a, b| {
        b.floor_count()
            .cmp(&a.floor_count())
            .then_with(|| {
                (b.footprint_radius as i32).cmp(&(a.footprint_radius as i32))
            })
            .then_with(|| (a.region as usize).cmp(&(b.region as usize)))
            .then_with(|| a.hash.cmp(&b.hash))
    });
    entries
}
