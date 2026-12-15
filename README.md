# Interior Map Zoom

A native VIper mod for GTA VI that unlocks **Pause Map interior zoom for any interior from anywhere in Leonida**—not just the building you are currently standing inside—and lets you inspect **every individual floor / level** of multi-story buildings.

## Features

- **Zoom Into Any Interior From Anywhere**: Open the Pause Map, move the cursor over any map-enabled interior anywhere on the map, and zoom in normally. The pause-map camera focuses on that remote interior instead of snapping back to the player.
- **Multi-Story Floor / Level Inspection**: Switch between individual floors of multi-story interiors using GTA VI's native pause-map floor selector, the **Floor Up / Floor Down** rebindable actions, the built-in mod menu, or the console.
- **Built-In Interior Directory**: Open the **Interior Map Zoom** mod menu (auto-assigned under VIper's Mod Menus / `F5`–`F12`) to:
  - Browse **Multi-Story Buildings** directly
  - Browse interiors **By Region** (Vice City, Leonida Keys, Grassrivers, Port Gellhorn, Ambrosia, Mount Kalaga)
  - Inspect **All Map Interiors** sorted by name and floor count
  - **Focus on Pause Map** (activates the interior floorplan, pans the Pause Map camera, and sets a GPS waypoint) and jump straight to any individual floor
- **Clean Vanilla Restore**: Unzooming, closing the Pause Map (configurable), disabling the mod, or unloading cleanly removes the forced remote interior focus and restores vanilla map and radar state.

## Controls & Commands

- **Mod Menu**: Open VIper's menu and select **Interior Map Zoom** (or use its auto-assigned `F5`–`F12` slot, configurable in **Key Bindings**).
- **Optional Hotkeys** (unbound by default to avoid conflicting with other mods; bind in VIper's **Key Bindings**):
  - `Floor Up (Next Level)`
  - `Floor Down (Prev Level)`
  - `Toggle Interior Map Zoom`
  - `Clear Remote Interior Focus`
- **Console Commands**:
  - `imz_status` — Print catalog counts, active interior focus, and floor info
  - `imz_toggle` — Toggle remote interior zoom on/off
  - `imz_floor <up|down|reset|LEVEL>` — Cycle or jump to a specific floor level
  - `imz_focus <index|hash|multi>` — Focus a catalog interior by index, hex hash, or first multi-story building
  - `imz_clear` — Clear remote interior focus and restore vanilla map state

## Settings

Settings are persisted to `mods/viper-interior-map-zoom/settings.toml` and can be edited either in-game or via the VIper Launcher settings UI:

- `enabled` (`true`) — Enable remote interior hover-zoom on the Pause Map
- `snap_radius_index` (`1` = `35 m`) — Cursor snap margin (`20 m`, `35 m`, `60 m`, `100 m`)
- `show_hud_indicator` (`true`) — Show HUD notification with interior name and floor level
- `auto_clear_on_close` (`true`) — Clear remote interior focus automatically when leaving the Pause Map

## Building From Source

```sh
cargo test --lib --target aarch64-apple-darwin
cargo build --release --locked
```

The release DLL is written to `target/x86_64-pc-windows-msvc/release/viper_interior_map_zoom.dll`.
