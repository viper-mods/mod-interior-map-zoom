//! Interior Map Zoom — VIper mod for GTA VI (`1.0.2.1`).
//!
//! Lets you zoom into any map-enabled interior on the Pause Map from anywhere in Leonida (not just
//! the interior you are currently standing inside), inspect every individual floor of multi-story
//! buildings, and browse/jump to interiors from a searchable Interior Directory menu.
//!
//! All memory hooks and map interior overrides are cleanly reverted when unzooming, closing the
//! Pause Map, or unloading the mod.

#![cfg_attr(not(test), no_std)]
#![cfg_attr(test, allow(dead_code))]

extern crate alloc;

mod config;
mod map_interiors;

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;

use viper::menu::{Event, Menu, MenuHandler, Page, Row};
use viper::{Args, Flow, Game, Mod, Result, Vec3};

use config::Config;
use map_interiors::{
    FloorChangeResult, FloorInfo, MapInteriorEntry, Region, DEFAULT_FLOOR_SENTINEL,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Main-thread poll cadence (ms) for Pause Map hover detection and close cleanup.
const TICK_INTERVAL_MS: u64 = 100;
/// Number of consecutive ticks with no Pause Map UI heartbeat before treating the map as closed.
const PAUSE_MAP_CLOSE_GRACE_TICKS: u32 = 4;

// Menu page IDs.
const PAGE_MAIN: u32 = 1;
const PAGE_ALL_INTERIORS: u32 = 2;
const PAGE_MULTI_STORY: u32 = 3;
const PAGE_REGIONS: u32 = 4;
const PAGE_REGION_LIST: u32 = 5;
const PAGE_INTERIOR_DETAIL: u32 = 6;

// Main page row indices.
const ROW_STATUS_ACTIVE: usize = 0;
const ROW_STATUS_FLOOR: usize = 1;
const ROW_STATUS_CATALOG: usize = 2;
const ROW_TOGGLE_ENABLED: usize = 3;
const ROW_SNAP_RADIUS: usize = 4;
const ROW_TOGGLE_HUD: usize = 5;
const ROW_TOGGLE_AUTO_CLEAR: usize = 6;
const ROW_FLOOR_UP: usize = 7;
const ROW_FLOOR_DOWN: usize = 8;
const ROW_BROWSE_MULTI: usize = 9;
const ROW_BROWSE_REGIONS: usize = 10;
const ROW_BROWSE_ALL: usize = 11;
const ROW_CLEAR_FOCUS: usize = 12;

struct State {
    cfg: Config,
    sig_ok: bool,
    hooks_ok: bool,
    catalog: Vec<MapInteriorEntry>,
    catalog_built: bool,
    /// Hash of the remote interior currently activated by this mod via `MapInt_Add` (`0` = none).
    active_remote_hash: u64,
    /// Catalog index of the currently activated remote interior (distinguishes buildings sharing
    /// the same archetype hash at different world coordinates).
    active_remote_idx: Option<usize>,
    /// True if the user explicitly picked an interior from the Directory / console (keeps focus
    /// latched until they open & pan away or click Clear).
    pinned_by_directory: bool,
    /// Last Pause Map UI heartbeat observed; used to detect Pause Map open/close cleanly.
    last_heartbeat: u32,
    stale_ticks: u32,
    pause_map_open: bool,
    /// Navigation state for sub-pages.
    selected_region: Region,
    selected_catalog_idx: usize,
    /// Cached index mapping for filtered directory pages.
    filtered_indices: Vec<usize>,
    /// Last HUD status key to avoid notification spam.
    last_notified_hash: u64,
}

impl State {
    fn new() -> Self {
        Self {
            cfg: Config::default(),
            sig_ok: false,
            hooks_ok: false,
            catalog: Vec::new(),
            catalog_built: false,
            active_remote_hash: 0,
            active_remote_idx: None,
            pinned_by_directory: false,
            last_heartbeat: 0,
            stale_ticks: PAUSE_MAP_CLOSE_GRACE_TICKS,
            pause_map_open: false,
            selected_region: Region::ViceCity,
            selected_catalog_idx: 0,
            filtered_indices: Vec::new(),
            last_notified_hash: 0,
        }
    }

    fn multi_story_count(&self) -> usize {
        self.catalog.iter().filter(|e| e.is_multi_story()).count()
    }

    fn entry_by_hash(&self, hash: u64) -> Option<&MapInteriorEntry> {
        if hash == 0 {
            return None;
        }
        self.catalog.iter().find(|e| e.hash == hash)
    }

    fn active_entry(&self) -> Option<&MapInteriorEntry> {
        let focused = map_interiors::current_focused_interior_hash();
        let h = if focused != 0 {
            focused
        } else {
            self.active_remote_hash
        };
        self.entry_by_hash(h)
    }
}

fn ensure_catalog(st: &mut State) {
    if st.catalog_built || !st.sig_ok {
        return;
    }
    let cat = map_interiors::build_catalog();
    if !cat.is_empty() {
        let multi = cat.iter().filter(|e| e.is_multi_story()).count();
        viper::log!(
            "interior-map-zoom: discovered {} map-enabled interiors ({} multi-story)",
            cat.len(),
            multi
        );
        for e in cat.iter().filter(|e| e.is_multi_story()).take(3) {
            viper::log!(
                "interior-map-zoom:   multi sample {} hash={:#x} pos=({:.1},{:.1},{:.1}) floors={} rot={:.1}",
                e.display_name(),
                e.hash,
                e.x,
                e.y,
                e.z,
                e.floor_count(),
                e.rot_deg,
            );
        }
        st.catalog = cat;
        st.catalog_built = true;
    }
}

fn clear_remote_focus(st: &mut State) {
    let prev = st.active_remote_hash;
    if prev != 0 {
        let player_int = map_interiors::current_player_interior_hash();
        if prev != player_int {
            map_interiors::remove_remote_interior(prev);
        } else {
            map_interiors::set_remote_hook_target(None, 0.0);
        }
        st.active_remote_hash = 0;
    } else {
        map_interiors::set_remote_hook_target(None, 0.0);
    }
    st.active_remote_idx = None;
    st.pinned_by_directory = false;
    st.last_notified_hash = 0;
}

fn activate_catalog_entry(
    st: &mut State,
    idx: usize,
    floor_level: i32,
    pinned: bool,
    g: Option<&Game<'_>>,
) -> bool {
    let Some(entry) = st.catalog.get(idx).cloned() else {
        return false;
    };
    let player_int = map_interiors::current_player_interior_hash();

    if st.active_remote_hash != 0 && st.active_remote_hash != entry.hash {
        if st.active_remote_hash != player_int {
            map_interiors::remove_remote_interior(st.active_remote_hash);
        }
        st.active_remote_hash = 0;
    }

    let ok = if entry.hash == player_int {
        // Player is already physically inside this interior; only update floor if requested.
        map_interiors::set_remote_hook_target(None, 0.0);
        if floor_level != DEFAULT_FLOOR_SENTINEL {
            let _ = map_interiors::set_focused_floor_level(floor_level);
        }
        true
    } else {
        let activated = map_interiors::activate_remote_interior(&entry, floor_level);
        if activated {
            st.active_remote_hash = entry.hash;
            st.active_remote_idx = Some(idx);
            let focused_now = map_interiors::current_focused_interior_hash();
            let zoom_avail = map_interiors::is_interior_zoom_available();
            let floor_z = map_interiors::current_floor_z();
            let live_floors = map_interiors::read_active_interior_floors(entry.hash)
                .map(|(lvl, fs)| (lvl, fs.len()))
                .unwrap_or((0, 0));
            viper::log!(
                "interior-map-zoom: activated remote {} hash={:#x} pos=({:.1},{:.1},{:.1}) focused={:#x} zoom_avail={} floor_lvl={} live_floors={} floor_z={:.1}",
                entry.display_name(),
                entry.hash,
                entry.x,
                entry.y,
                entry.z,
                focused_now,
                zoom_avail,
                live_floors.0,
                live_floors.1,
                floor_z,
            );
        }
        activated
    };

    if ok {
        st.pinned_by_directory = pinned;
        if st.cfg.show_hud_indicator && st.last_notified_hash != entry.hash {
            st.last_notified_hash = entry.hash;
            if let Some(game) = g {
                let floors_txt = if entry.is_multi_story() {
                    format!(" ({} floors)", entry.floor_count())
                } else {
                    String::new()
                };
                let _ = game.notify(&format!(
                    "Interior Zoom: {}{}",
                    entry.display_name(),
                    floors_txt
                ));
            }
        }
    }
    ok
}

fn format_floor_notice(name: &str, res: FloorChangeResult) -> String {
    format!(
        "{}: Floor {} / {} (Level {}, Z={:.1}m)",
        name, res.floor_index_1based, res.floor_count, res.level, res.z
    )
}

fn do_cycle_floor(state: &Rc<RefCell<State>>, g: &Game<'_>, delta: i32) -> Result<()> {
    let mut st = state.borrow_mut();
    if !st.sig_ok {
        return g.notify("Interior Map Zoom unavailable on this build.");
    }
    ensure_catalog(&mut st);
    let focused = map_interiors::current_focused_interior_hash();
    if focused == 0 {
        return g.notify("No interior focused. Hover over an interior on the Pause Map or pick one from the Directory.");
    }
    let name = st
        .entry_by_hash(focused)
        .map(|e| e.display_name())
        .unwrap_or_else(|| format!("Interior {:08X}", (focused & 0xFFFF_FFFF) as u32));
    match map_interiors::cycle_focused_floor(delta) {
        Some(res) => {
            let streamed = map_interiors::read_streamed_floor_levels(focused);
            viper::log!(
                "interior-map-zoom: floor cycle delta={} -> {} floor {}/{} (level={}, z={:.1}, streamed={:?})",
                delta,
                name,
                res.floor_index_1based,
                res.floor_count,
                res.level,
                res.z,
                streamed,
            );
            if st.cfg.show_hud_indicator {
                g.notify(&format_floor_notice(&name, res))
            } else {
                Ok(())
            }
        }
        None => g.notify("Could not read floors for the focused interior."),
    }
}

fn tick_pause_map_hover(state: &Rc<RefCell<State>>, g: &Game<'_>) {
    let mut st = state.borrow_mut();
    if !st.sig_ok {
        return;
    }
    ensure_catalog(&mut st);
    map_interiors::sync_hook_config(st.cfg.enabled, st.cfg.snap_radius_m());

    let snap = map_interiors::pause_map_snapshot();
    if snap.heartbeat != st.last_heartbeat {
        st.last_heartbeat = snap.heartbeat;
        st.stale_ticks = 0;
        st.pause_map_open = true;
    } else if st.stale_ticks < PAUSE_MAP_CLOSE_GRACE_TICKS {
        st.stale_ticks += 1;
        if st.stale_ticks >= PAUSE_MAP_CLOSE_GRACE_TICKS && st.pause_map_open {
            st.pause_map_open = false;
            if st.cfg.auto_clear_on_close && !st.pinned_by_directory && st.active_remote_hash != 0 {
                clear_remote_focus(&mut st);
            }
        }
    }

    let focused_now = map_interiors::current_focused_interior_hash();
    if focused_now != 0 {
        let count = map_interiors::sync_streamed_floors_into_active(focused_now);
        if count > 1 {
            if let Some((_, live_floors)) = map_interiors::read_active_interior_floors(focused_now) {
                for e in &mut st.catalog {
                    if e.hash == focused_now && e.floors.len() < live_floors.len() {
                        e.floors = live_floors.clone();
                    }
                }
            }
        }
    }

    if !st.cfg.enabled {
        if st.active_remote_hash != 0 {
            clear_remote_focus(&mut st);
        }
        return;
    }

    if !st.pause_map_open {
        return;
    }

    // While zoomed inside an interior (`is_interior_mode == true`), never swap the focused
    // interior out from underneath the user.
    if snap.is_interior_mode {
        return;
    }

    // If the user hovered over an interior on the Pause Map, activate it cleanly.
    let hovered = map_interiors::find_hovered_interior(
        &st.catalog,
        snap.cursor_x,
        snap.cursor_y,
        st.cfg.snap_radius_m(),
    );

    match hovered {
        Some(idx) => {
            if st.active_remote_idx != Some(idx) {
                let _ = activate_catalog_entry(&mut st, idx, DEFAULT_FLOOR_SENTINEL, false, Some(g));
            }
        }
        None => {
            // Cursor panned away from all interiors while zoomed out -> clear remote hover unless
            // explicitly pinned by the Interior Directory.
            if !st.pinned_by_directory && st.active_remote_hash != 0 {
                clear_remote_focus(&mut st);
            }
        }
    }
}

fn status_summary(st: &State) -> String {
    let focused = map_interiors::current_focused_interior_hash();
    let (m2, cz) = map_interiors::hook_hit_counts();
    let snap = map_interiors::pause_map_snapshot();
    let floor_info = if focused != 0 {
        map_interiors::read_active_interior_floors(focused)
            .map(|(lvl, fs)| format!("level={lvl} floors={} z={:.1}", fs.len(), map_interiors::current_floor_z()))
            .unwrap_or_else(|| String::from("none"))
    } else {
        String::from("none")
    };
    format!(
        "enabled={} hooks={} catalog={} (multi={}) pause_open={} int_mode={} zoom={:.2} active_remote={:#x} focused={:#x} floor=({}) hook_hits=(mode2={}, can_zoom={})",
        st.cfg.enabled,
        st.hooks_ok,
        st.catalog.len(),
        st.multi_story_count(),
        st.pause_map_open,
        snap.is_interior_mode,
        snap.zoom,
        st.active_remote_hash,
        focused,
        floor_info,
        m2,
        cz,
    )
}

fn build_main_page(st: &State) -> Page {
    let focused = map_interiors::current_focused_interior_hash();
    let active_detail = if let Some(e) = st.active_entry() {
        format!("{} ({:.0}, {:.0})", e.display_name(), e.x, e.y)
    } else if focused != 0 {
        format!("Interior {:08X}", (focused & 0xFFFF_FFFF) as u32)
    } else {
        String::from("None (hover on Pause Map)")
    };

    let floor_detail = if focused != 0 {
        match map_interiors::read_active_interior_floors(focused) {
            Some((lvl, fs)) if !fs.is_empty() => {
                let idx = fs.iter().position(|f| f.level == lvl).unwrap_or(0);
                format!("Floor {} / {} (L{}, Z={:.1}m)", idx + 1, fs.len(), lvl, fs[idx].z)
            }
            Some((lvl, _)) => format!("Level {lvl} (Z={:.1}m)", map_interiors::current_floor_z()),
            None => String::from("N/A"),
        }
    } else {
        String::from("N/A")
    };

    let catalog_detail = format!(
        "{} total ({} multi-story)",
        st.catalog.len(),
        st.multi_story_count()
    );

    let rows = alloc::vec![
        Row::action("Active Interior")
            .detail(active_detail)
            .description("Interior currently focused for Pause Map zoom and floor inspection."),
        Row::action("Current Floor")
            .detail(floor_detail)
            .description("Active elevation slice of the focused interior. Select to cycle up."),
        Row::action("Discovered Interiors")
            .detail(catalog_detail)
            .description("Map-enabled interiors discovered dynamically from GTA VI's map interior data."),
        Row::toggle("Enable Interior Map Zoom", st.cfg.enabled)
            .description("Allows zooming into any interior on the Pause Map from anywhere in Leonida."),
        Row::action("Cursor Snap Radius")
            .detail(st.cfg.snap_radius_label())
            .description("How close the Pause Map cursor needs to be to latch onto an interior (20 / 35 / 60 / 100 m)."),
        Row::toggle("Floor & Focus Notifications", st.cfg.show_hud_indicator)
            .description("Shows a brief HUD notice when latching onto an interior or switching floors."),
        Row::toggle("Auto-Clear on Map Close", st.cfg.auto_clear_on_close)
            .description("Clears hovered remote interior focus when closing the Pause Map so gameplay radar stays vanilla."),
        Row::action("Floor Up (Next Level)")
            .description("Switches the focused multi-story interior one floor higher (also bindable in Key Bindings)."),
        Row::action("Floor Down (Previous Level)")
            .description("Switches the focused multi-story interior one floor lower (also bindable in Key Bindings)."),
        Row::submenu("Large & Multi-Story Buildings")
            .detail(if st.multi_story_count() > 0 {
                format!("{} multi-story", st.multi_story_count())
            } else {
                format!(
                    "{} large",
                    st.catalog.iter().filter(|e| e.footprint_radius >= 28.0).count()
                )
            })
            .description("Browse multi-story and major buildings (hotels, clubs, estates, offices) sorted largest first."),
        Row::submenu("Browse Interiors by Region")
            .detail("6 regions")
            .description("Browse map-enabled interiors organized across Leonida's six regions."),
        Row::submenu("All Map Interiors")
            .detail(format!("{} interiors", st.catalog.len()))
            .description("Full directory of all discovered map-enabled interiors."),
        Row::action("Clear Remote Focus")
            .description("Clears any active remote interior focus and restores vanilla map & radar state."),
    ];

    Page::new(PAGE_MAIN, format!("Interior Map Zoom v{VERSION}"), rows)
}

fn build_filtered_rows(st: &State, indices: &[usize]) -> Vec<Row> {
    let mut rows = Vec::with_capacity(indices.len().max(1));
    if indices.is_empty() {
        rows.push(
            Row::action("No matching interiors")
                .description("Enter the world first or clear the search filter."),
        );
    } else {
        for &cat_idx in indices {
            if let Some(e) = st.catalog.get(cat_idx) {
                let tag = if e.is_multi_story() {
                    format!("{}F • ({:.0}, {:.0})", e.floor_count(), e.x, e.y)
                } else {
                    format!("1F • ({:.0}, {:.0})", e.x, e.y)
                };
                rows.push(
                    Row::submenu(e.display_name())
                        .detail(tag)
                        .description("Inspect this interior on the Pause Map, set a waypoint, or choose a specific floor."),
                );
            }
        }
    }
    rows
}

fn build_filtered_list_page(st: &mut State, page_id: u32, title: String, indices: Vec<usize>) -> Page {
    st.filtered_indices = indices;
    let rows = build_filtered_rows(st, &st.filtered_indices);
    Page::new(page_id, title, rows).with_search()
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| {
        w.iter()
            .zip(n.iter())
            .all(|(a, b)| a.to_ascii_lowercase() == b.to_ascii_lowercase())
    })
}

fn refresh_current_page(m: &mut Menu, page: Page) {
    if let Some(cur) = m.page_mut() {
        cur.set_rows(page.rows);
    }
}

fn build_regions_page(st: &State) -> Page {
    let mut rows = Vec::with_capacity(Region::ALL.len());
    for reg in Region::ALL {
        let count = st.catalog.iter().filter(|e| e.region == reg).count();
        let multi = st
            .catalog
            .iter()
            .filter(|e| e.region == reg && e.is_multi_story())
            .count();
        rows.push(
            Row::submenu(reg.name())
                .detail(format!("{count} ({multi} multi)"))
                .description("Browse map-enabled interiors in this region."),
        );
    }
    Page::new(PAGE_REGIONS, "Regions of Leonida", rows)
}

fn build_interior_detail_page(st: &State) -> Page {
    let Some(entry) = st.catalog.get(st.selected_catalog_idx) else {
        return Page::new(
            PAGE_INTERIOR_DETAIL,
            "Interior Detail",
            alloc::vec![Row::action("Interior unavailable")],
        );
    };
    let mut rows = alloc::vec![
        Row::action("Focus on Pause Map & Waypoint")
            .detail(format!("({:.0}, {:.0}, {:.0})", entry.x, entry.y, entry.z))
            .description("Activates this interior for Pause Map zoom and places a GPS waypoint at its location."),
        Row::action("Set Waypoint Only")
            .detail(entry.region.name())
            .description("Places a GPS waypoint at this interior without changing map focus."),
        Row::action("Clear Remote Focus")
            .description("Removes remote focus and restores vanilla Pause Map state."),
    ];

    // Add direct buttons for every floor on this interior (preferring live floors if active).
    let live_floors: Vec<FloorInfo> = if map_interiors::current_focused_interior_hash() == entry.hash
    {
        map_interiors::read_active_interior_floors(entry.hash)
            .map(|(_, fs)| fs)
            .unwrap_or_else(|| entry.floors.clone())
    } else {
        entry.floors.clone()
    };

    if live_floors.is_empty() {
        rows.push(
            Row::action("Inspect Default Floor")
                .detail(format!("Z={:.1}m", entry.z))
                .description("Activates this interior at its default floor level."),
        );
    } else {
        for (i, fl) in live_floors.iter().enumerate() {
            rows.push(
                Row::action(format!("Inspect Floor {} (Level {})", i + 1, fl.level))
                    .detail(format!("Z={:.1}m", fl.z))
                    .description("Activates this interior and selects this specific floor level."),
            );
        }
    }

    Page::new(PAGE_INTERIOR_DETAIL, entry.display_name(), rows)
}

struct InteriorZoomMenu {
    state: Rc<RefCell<State>>,
}

impl MenuHandler for InteriorZoomMenu {
    fn open(&mut self, _g: &Game<'_>) -> Result<Page> {
        let mut st = self.state.borrow_mut();
        ensure_catalog(&mut st);
        Ok(build_main_page(&st))
    }

    fn event(&mut self, g: &Game<'_>, m: &mut Menu, event: Event) -> Result<()> {
        match event {
            Event::Toggled { page: PAGE_MAIN, row, on } => match row {
                ROW_TOGGLE_ENABLED => {
                    {
                        let mut st = self.state.borrow_mut();
                        st.cfg.enabled = on;
                        map_interiors::sync_hook_config(on, st.cfg.snap_radius_m());
                        if !on {
                            clear_remote_focus(&mut st);
                        }
                        let _ = st.cfg.save(g);
                    }
                    let _ = g.notify(if on {
                        "Interior Map Zoom: ON"
                    } else {
                        "Interior Map Zoom: OFF (vanilla map restored)"
                    });
                    let p = build_main_page(&self.state.borrow());
                    refresh_current_page(m, p);
                }
                ROW_TOGGLE_HUD => {
                    let mut st = self.state.borrow_mut();
                    st.cfg.show_hud_indicator = on;
                    let _ = st.cfg.save(g);
                }
                ROW_TOGGLE_AUTO_CLEAR => {
                    let mut st = self.state.borrow_mut();
                    st.cfg.auto_clear_on_close = on;
                    let _ = st.cfg.save(g);
                }
                _ => {}
            },
            Event::Search { page, text }
                if matches!(page, PAGE_ALL_INTERIORS | PAGE_MULTI_STORY | PAGE_REGION_LIST) =>
            {
                let mut st = self.state.borrow_mut();
                let reg = st.selected_region;
                let needle = text.trim();
                let idxs: Vec<usize> = st
                    .catalog
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| match page {
                        PAGE_MULTI_STORY => e.is_multi_story() || e.footprint_radius >= 28.0,
                        PAGE_REGION_LIST => e.region == reg,
                        _ => true,
                    })
                    .filter(|(_, e)| {
                        contains_ascii_case_insensitive(&e.display_name(), needle)
                            || contains_ascii_case_insensitive(e.region.name(), needle)
                    })
                    .map(|(i, _)| i)
                    .collect();
                st.filtered_indices = idxs;
                let rows = build_filtered_rows(&st, &st.filtered_indices);
                drop(st);
                if let Some(cur) = m.page_mut() {
                    cur.set_rows(rows);
                }
            }
            Event::Selected { page: PAGE_MAIN, row } => match row {
                ROW_STATUS_ACTIVE | ROW_STATUS_CATALOG => {
                    let mut st = self.state.borrow_mut();
                    ensure_catalog(&mut st);
                    let p = build_main_page(&st);
                    drop(st);
                    refresh_current_page(m, p);
                }
                ROW_STATUS_FLOOR | ROW_FLOOR_UP => {
                    do_cycle_floor(&self.state, g, 1)?;
                    let p = build_main_page(&self.state.borrow());
                    refresh_current_page(m, p);
                }
                ROW_FLOOR_DOWN => {
                    do_cycle_floor(&self.state, g, -1)?;
                    let p = build_main_page(&self.state.borrow());
                    refresh_current_page(m, p);
                }
                ROW_SNAP_RADIUS => {
                    {
                        let mut st = self.state.borrow_mut();
                        st.cfg.cycle_snap_radius();
                        map_interiors::sync_hook_config(st.cfg.enabled, st.cfg.snap_radius_m());
                        let _ = st.cfg.save(g);
                    }
                    let p = build_main_page(&self.state.borrow());
                    refresh_current_page(m, p);
                }
                ROW_BROWSE_MULTI => {
                    let mut st = self.state.borrow_mut();
                    ensure_catalog(&mut st);
                    let idxs: Vec<usize> = st
                        .catalog
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| e.is_multi_story() || e.footprint_radius >= 28.0)
                        .map(|(i, _)| i)
                        .collect();
                    let p = build_filtered_list_page(
                        &mut st,
                        PAGE_MULTI_STORY,
                        String::from("Large & Multi-Story Buildings"),
                        idxs,
                    );
                    drop(st);
                    m.push(p);
                }
                ROW_BROWSE_REGIONS => {
                    let mut st = self.state.borrow_mut();
                    ensure_catalog(&mut st);
                    let p = build_regions_page(&st);
                    drop(st);
                    m.push(p);
                }
                ROW_BROWSE_ALL => {
                    let mut st = self.state.borrow_mut();
                    ensure_catalog(&mut st);
                    let idxs: Vec<usize> = (0..st.catalog.len()).collect();
                    let p = build_filtered_list_page(
                        &mut st,
                        PAGE_ALL_INTERIORS,
                        String::from("All Map Interiors"),
                        idxs,
                    );
                    drop(st);
                    m.push(p);
                }
                ROW_CLEAR_FOCUS => {
                    {
                        let mut st = self.state.borrow_mut();
                        clear_remote_focus(&mut st);
                    }
                    let _ = g.notify("Cleared remote interior focus (vanilla map restored).");
                    let p = build_main_page(&self.state.borrow());
                    refresh_current_page(m, p);
                }
                _ => {}
            },
            Event::Selected { page: PAGE_REGIONS, row } => {
                if let Some(&reg) = Region::ALL.get(row) {
                    let mut st = self.state.borrow_mut();
                    st.selected_region = reg;
                    let idxs: Vec<usize> = st
                        .catalog
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| e.region == reg)
                        .map(|(i, _)| i)
                        .collect();
                    let p = build_filtered_list_page(
                        &mut st,
                        PAGE_REGION_LIST,
                        reg.name().to_string(),
                        idxs,
                    );
                    drop(st);
                    m.push(p);
                }
            }
            Event::Selected {
                page: PAGE_ALL_INTERIORS | PAGE_MULTI_STORY | PAGE_REGION_LIST,
                row,
            } => {
                let maybe_cat_idx = self.state.borrow().filtered_indices.get(row).copied();
                if let Some(cat_idx) = maybe_cat_idx {
                    let p = {
                        let mut st = self.state.borrow_mut();
                        st.selected_catalog_idx = cat_idx;
                        build_interior_detail_page(&st)
                    };
                    m.push(p);
                }
            }
            Event::Selected {
                page: PAGE_INTERIOR_DETAIL,
                row,
            } => {
                let idx = self.state.borrow().selected_catalog_idx;
                let maybe_entry = self.state.borrow().catalog.get(idx).cloned();
                let Some(entry) = maybe_entry else {
                    return Ok(());
                };
                match row {
                    0 => {
                        let ok = {
                            let mut st = self.state.borrow_mut();
                            activate_catalog_entry(&mut st, idx, DEFAULT_FLOOR_SENTINEL, true, None)
                        };
                        let _ = g.set_waypoint(Vec3::new(entry.x, entry.y, entry.z));
                        let panned = map_interiors::focus_pause_map_on_interior(&entry);
                        if ok {
                            let msg = if panned {
                                format!("Focused {} on Pause Map.", entry.display_name())
                            } else {
                                format!(
                                    "Focused {} + set waypoint. Open Pause Map and zoom in!",
                                    entry.display_name()
                                )
                            };
                            let _ = g.notify(&msg);
                        }
                        let p = build_interior_detail_page(&self.state.borrow());
                        refresh_current_page(m, p);
                    }
                    1 => {
                        let _ = g.set_waypoint(Vec3::new(entry.x, entry.y, entry.z));
                        let _ = g.notify(&format!("Waypoint set to {}.", entry.display_name()));
                    }
                    2 => {
                        {
                            let mut st = self.state.borrow_mut();
                            clear_remote_focus(&mut st);
                        }
                        let _ = g.notify("Cleared remote interior focus.");
                        let p = build_interior_detail_page(&self.state.borrow());
                        refresh_current_page(m, p);
                    }
                    r if r >= 3 => {
                        let floor_idx = r - 3;
                        let live_floors = if map_interiors::current_focused_interior_hash()
                            == entry.hash
                        {
                            map_interiors::read_active_interior_floors(entry.hash)
                                .map(|(_, fs)| fs)
                                .unwrap_or_else(|| entry.floors.clone())
                        } else {
                            entry.floors.clone()
                        };
                        let level = live_floors
                            .get(floor_idx)
                            .map(|f| f.level)
                            .unwrap_or(DEFAULT_FLOOR_SENTINEL);
                        {
                            let mut st = self.state.borrow_mut();
                            let _ = activate_catalog_entry(&mut st, idx, level, true, None);
                        }
                        let _ = g.set_waypoint(Vec3::new(entry.x, entry.y, entry.z));
                        if level != DEFAULT_FLOOR_SENTINEL {
                            if let Some(res) = map_interiors::set_focused_floor_level(level) {
                                let _ = g.notify(&format_floor_notice(&entry.display_name(), res));
                            }
                        }
                        let _ = map_interiors::focus_pause_map_on_interior(&entry);
                        let p = build_interior_detail_page(&self.state.borrow());
                        refresh_current_page(m, p);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn parse_bool_arg(s: &str) -> Option<bool> {
    if s.eq_ignore_ascii_case("on")
        || s.eq_ignore_ascii_case("true")
        || s == "1"
        || s.eq_ignore_ascii_case("yes")
    {
        Some(true)
    } else if s.eq_ignore_ascii_case("off")
        || s.eq_ignore_ascii_case("false")
        || s == "0"
        || s.eq_ignore_ascii_case("no")
    {
        Some(false)
    } else {
        None
    }
}

fn register(m: &mut Mod) {
    let state = Rc::new(RefCell::new(State::new()));

    // Standardized mod menu (unbound so VIper Launcher assigns a free F5-F12 key).
    m.mod_menu(InteriorZoomMenu {
        state: state.clone(),
    });

    // Optional rebindable hotkeys (all unbound by default — zero conflicts).
    {
        let st_ref = state.clone();
        m.unbound_action("toggle_interior_zoom", move |g| {
            let next = {
                let mut st = st_ref.borrow_mut();
                st.cfg.enabled = !st.cfg.enabled;
                let n = st.cfg.enabled;
                map_interiors::sync_hook_config(n, st.cfg.snap_radius_m());
                if !n {
                    clear_remote_focus(&mut st);
                }
                let _ = st.cfg.save(g);
                n
            };
            viper::log!("interior-map-zoom: enabled={}", next);
            g.notify(if next {
                "Interior Map Zoom: ON"
            } else {
                "Interior Map Zoom: OFF"
            })
        });
    }
    {
        let st_ref = state.clone();
        m.unbound_action("floor_up", move |g| do_cycle_floor(&st_ref, g, 1));
    }
    {
        let st_ref = state.clone();
        m.unbound_action("floor_down", move |g| do_cycle_floor(&st_ref, g, -1));
    }
    {
        let st_ref = state.clone();
        m.unbound_action("clear_interior_focus", move |g| {
            clear_remote_focus(&mut st_ref.borrow_mut());
            let focused_after = map_interiors::current_focused_interior_hash();
            let zoom_avail = map_interiors::is_interior_zoom_available();
            viper::log!(
                "interior-map-zoom: remote focus cleared (focused={:#x}, zoom_avail={})",
                focused_after,
                zoom_avail
            );
            g.notify("Interior Map Zoom: cleared remote focus.")
        });
    }
    {
        let st_ref = state.clone();
        m.unbound_action("focus_next_multi_story", move |g| {
            let mut st = st_ref.borrow_mut();
            ensure_catalog(&mut st);
            let multi_idxs: Vec<usize> = st
                .catalog
                .iter()
                .enumerate()
                .filter(|(_, e)| e.is_multi_story())
                .map(|(i, _)| i)
                .collect();
            let target_idx = if multi_idxs.is_empty() {
                if st.catalog.is_empty() {
                    return g.notify("No map interiors loaded yet.");
                }
                let cur_pos = st
                    .catalog
                    .iter()
                    .position(|e| e.hash == st.active_remote_hash);
                match cur_pos {
                    Some(p) => (p + 1) % st.catalog.len(),
                    None => 0,
                }
            } else {
                let cur_pos = multi_idxs
                    .iter()
                    .position(|&i| st.catalog[i].hash == st.active_remote_hash);
                match cur_pos {
                    Some(p) => multi_idxs[(p + 1) % multi_idxs.len()],
                    None => multi_idxs[0],
                }
            };
            let entry = st.catalog[target_idx].clone();
            let ok = activate_catalog_entry(&mut st, target_idx, DEFAULT_FLOOR_SENTINEL, true, None);
            drop(st);
            let _ = g.set_waypoint(Vec3::new(entry.x, entry.y, entry.z));
            let _ = map_interiors::focus_pause_map_on_interior(&entry);
            if ok {
                g.notify(&format!(
                    "Focused {} ({} floors)",
                    entry.display_name(),
                    entry.floor_count()
                ))
            } else {
                g.notify("Failed to focus interior.")
            }
        });
    }

    // Console commands (available when the console mod is installed).
    {
        let st_ref = state.clone();
        m.command(
            "imz_status",
            "show Interior Map Zoom catalog, focus, and floor status",
            move |_, _| {
                let mut st = st_ref.borrow_mut();
                ensure_catalog(&mut st);
                Ok(Args::new().with(status_summary(&st)))
            },
        );
    }
    {
        let st_ref = state.clone();
        m.command(
            "imz_toggle",
            "toggle or set Interior Map Zoom (on|off)",
            move |g, args| {
                let next = args
                    .str(0)
                    .and_then(parse_bool_arg)
                    .unwrap_or_else(|| !st_ref.borrow().cfg.enabled);
                {
                    let mut st = st_ref.borrow_mut();
                    st.cfg.enabled = next;
                    map_interiors::sync_hook_config(next, st.cfg.snap_radius_m());
                    if !next {
                        clear_remote_focus(&mut st);
                    }
                    let _ = st.cfg.save(g);
                }
                Ok(Args::new().with(status_summary(&st_ref.borrow())))
            },
        );
    }
    {
        let st_ref = state.clone();
        m.command(
            "imz_floor",
            "cycle or set interior floor (up|down|<level>)",
            move |g, args| {
                let arg = args.str(0).unwrap_or("up");
                let res = if arg.eq_ignore_ascii_case("up") {
                    map_interiors::cycle_focused_floor(1)
                } else if arg.eq_ignore_ascii_case("down") {
                    map_interiors::cycle_focused_floor(-1)
                } else if let Ok(lvl) = arg.parse::<i32>() {
                    map_interiors::set_focused_floor_level(lvl)
                } else {
                    None
                };
                match res {
                    Some(r) => {
                        let _ = g.notify(&format!(
                            "Floor {} / {} (Level {}, Z={:.1}m)",
                            r.floor_index_1based, r.floor_count, r.level, r.z
                        ));
                        Ok(Args::new().with(format!(
                            "floor={}/{} level={} z={:.1}",
                            r.floor_index_1based, r.floor_count, r.level, r.z
                        )))
                    }
                    None => {
                        let _ = st_ref.borrow();
                        Ok(Args::new().with("no active interior"))
                    }
                }
            },
        );
    }
    {
        let st_ref = state.clone();
        m.command(
            "imz_focus",
            "focus a remote interior by directory index (0..N-1)",
            move |g, args| {
                let idx = args
                    .str(0)
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut st = st_ref.borrow_mut();
                ensure_catalog(&mut st);
                let ok = activate_catalog_entry(&mut st, idx, DEFAULT_FLOOR_SENTINEL, true, Some(g));
                let summary = status_summary(&st);
                Ok(Args::new().with(format!("ok={ok} {summary}")))
            },
        );
    }
    {
        let st_ref = state.clone();
        m.command(
            "imz_clear",
            "clear active remote interior focus",
            move |_, _| {
                clear_remote_focus(&mut st_ref.borrow_mut());
                Ok(Args::new().with(status_summary(&st_ref.borrow())))
            },
        );
    }

    // Startup: verify engine signatures, install Pause Map hooks, build catalog, start tick.
    {
        let st_ref = state.clone();
        m.on_start(move |g| {
            let cfg = Config::load(g);
            let sig_ok = map_interiors::verify_signatures();
            let hooks_ok = if sig_ok {
                map_interiors::install_hooks()
            } else {
                false
            };
            map_interiors::sync_hook_config(cfg.enabled, cfg.snap_radius_m());

            {
                let mut st = st_ref.borrow_mut();
                st.cfg = cfg;
                st.sig_ok = sig_ok;
                st.hooks_ok = hooks_ok;
                ensure_catalog(&mut st);
            }

            {
                let st = st_ref.borrow();
                viper::log!(
                    "interior-map-zoom: v{} ready (sig_ok={}, hooks={}, enabled={}, snap={}m, catalog={}, multi={})",
                    VERSION,
                    st.sig_ok,
                    st.hooks_ok,
                    st.cfg.enabled,
                    st.cfg.snap_radius_m(),
                    st.catalog.len(),
                    st.multi_story_count(),
                );
            }

            let tick_st = st_ref.clone();
            let _ = g.every(TICK_INTERVAL_MS, move |g| {
                tick_pause_map_hover(&tick_st, g);
                Ok(Flow::Continue)
            });
            Ok(())
        });
    }

    // Unload: remove any remote interior focus and restore all hooked call sites.
    {
        let st_ref = state.clone();
        m.on_unload(move |_g| {
            {
                let mut st = st_ref.borrow_mut();
                clear_remote_focus(&mut st);
                map_interiors::reset_focused_floor();
            }
            map_interiors::uninstall_hooks();
            viper::log!("interior-map-zoom: unloaded cleanly");
            Ok(())
        });
    }
}

viper::register!(register);

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn config_defaults_and_snap_radius_cycling() {
        let mut cfg = Config::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.snap_radius_m(), 35.0);
        assert_eq!(cfg.snap_radius_label(), "35 m");
        cfg.cycle_snap_radius();
        assert_eq!(cfg.snap_radius_m(), 60.0);
        cfg.cycle_snap_radius();
        assert_eq!(cfg.snap_radius_m(), 100.0);
        cfg.cycle_snap_radius();
        assert_eq!(cfg.snap_radius_m(), 20.0);
        assert_eq!(Config::clamp_snap_radius_index(99), 3);
    }

    #[test]
    fn region_classification_covers_leonida() {
        assert_eq!(Region::from_xy(-2350.0, -5530.0), Region::LeonidaKeys);
        assert_eq!(Region::from_xy(420.0, -1450.0), Region::ViceCity);
        assert_eq!(Region::from_xy(-2700.0, 1800.0), Region::PortGellhorn);
        assert_eq!(Region::from_xy(-2100.0, -400.0), Region::Grassrivers);
        assert_eq!(Region::from_xy(-400.0, 1500.0), Region::Ambrosia);
        assert_eq!(Region::from_xy(300.0, 3500.0), Region::MountKalaga);
    }

    #[test]
    fn floor_normalization_and_cycling_wrap_cleanly() {
        let mut floors = vec![
            FloorInfo { level: 2, x: 0.0, y: 0.0, z: 18.0, rot_deg: 0.0 },
            FloorInfo { level: -1, x: 0.0, y: 0.0, z: 2.0, rot_deg: 0.0 },
            FloorInfo { level: 0, x: 0.0, y: 0.0, z: 7.0, rot_deg: 0.0 },
            FloorInfo { level: 0, x: 0.0, y: 0.0, z: 7.0, rot_deg: 0.0 },
            FloorInfo { level: 1, x: 0.0, y: 0.0, z: 12.5, rot_deg: 0.0 },
        ];
        map_interiors::normalize_floors(&mut floors);
        assert_eq!(floors.len(), 4);
        assert_eq!(floors[0].level, -1);
        assert_eq!(floors[1].level, 0);
        assert_eq!(floors[2].level, 1);
        assert_eq!(floors[3].level, 2);

        assert_eq!(map_interiors::step_floor_index(0, 4, 1), 1);
        assert_eq!(map_interiors::step_floor_index(3, 4, 1), 0);
        assert_eq!(map_interiors::step_floor_index(0, 4, -1), 3);
        assert_eq!(map_interiors::step_floor_index(2, 4, -1), 1);
        assert_eq!(map_interiors::step_floor_index(0, 1, 1), 0);
    }

    #[test]
    fn hover_picker_selects_nearest_within_effective_radius() {
        let catalog = vec![
            MapInteriorEntry {
                hash: 0x1111,
                x: 100.0,
                y: 100.0,
                z: 10.0,
                rot_deg: 0.0,
                footprint_radius: 20.0,
                region: Region::ViceCity,
                floors: Vec::new(),
            },
            MapInteriorEntry {
                hash: 0x2222,
                x: 130.0,
                y: 100.0,
                z: 10.0,
                rot_deg: 0.0,
                footprint_radius: 45.0,
                region: Region::ViceCity,
                floors: Vec::new(),
            },
        ];
        // Cursor right over entry 0
        assert_eq!(map_interiors::find_hovered_interior(&catalog, 102.0, 100.0, 35.0), Some(0));
        // Cursor closer to entry 1
        assert_eq!(map_interiors::find_hovered_interior(&catalog, 125.0, 100.0, 35.0), Some(1));
        // Cursor far away
        assert_eq!(map_interiors::find_hovered_interior(&catalog, 500.0, 500.0, 35.0), None);
        // Non-finite cursor is safely ignored
        assert_eq!(map_interiors::find_hovered_interior(&catalog, f32::NAN, 100.0, 35.0), None);
    }

    #[test]
    fn point_within_radius_rejects_invalid_inputs() {
        assert!(map_interiors::point_within_radius_2d(10.0, 10.0, 13.0, 14.0, 5.0));
        assert!(!map_interiors::point_within_radius_2d(10.0, 10.0, 20.0, 20.0, 5.0));
        assert!(!map_interiors::point_within_radius_2d(f32::NAN, 0.0, 0.0, 0.0, 5.0));
        assert!(!map_interiors::point_within_radius_2d(0.0, 0.0, 0.0, 0.0, 0.0));
    }

    #[test]
    fn bool_arg_parser_handles_standard_values() {
        assert_eq!(parse_bool_arg("on"), Some(true));
        assert_eq!(parse_bool_arg("TRUE"), Some(true));
        assert_eq!(parse_bool_arg("1"), Some(true));
        assert_eq!(parse_bool_arg("off"), Some(false));
        assert_eq!(parse_bool_arg("0"), Some(false));
        assert_eq!(parse_bool_arg("maybe"), None);
    }
}
