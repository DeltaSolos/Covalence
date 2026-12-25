# Ticket 02 Research Report: Minimal-Dependency Rust GUI & GPU Stack for Wayland + Wacom Intuos S

## Executive Summary

On Linux Wayland (`WAYLAND_DISPLAY=wayland-0`), **direct `wayland-client` + `smithay-client-toolkit` (SCTK) + `wayland-protocols` (`wp::tablet::zv2::client`) + `xkbcommon`** paired with **`tiny-skia` + `wl_shm`** (preferred initial backend; optional `wgpu` Vulkan WSI later behind a canvas trait) is the **only** minimal-dependency Rust stack that natively supports the **Wacom Intuos S** pen and pad (`zwp_tablet_manager_v2`, `zwp_tablet_tool_v2`, `zwp_tablet_pad_v2`) without dragging in GTK4 or Qt6.

Every mainstream pure-Rust GUI stack (`egui`/`eframe`, `iced`, `slint`) sits on `winit`, whose Wayland backend **still lacks `zwp_tablet_manager_v2`**, dropping pressure, tilt, hover proximity, eraser ID, and pad ExpressKeys on native Wayland.

## `zwp_tablet_manager_v2` Support Matrix

| Stack | Wayland `zwp_tablet_manager_v2` | Pressure / Tilt / Proximity | Eraser / Tool ID | Pad ExpressKeys (`zwp_tablet_pad_v2`) | Notes |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`wayland-client` + SCTK + `wayland-protocols`** | **Full (direct bindings)** | Yes (`pressure`, `tilt`, `distance`, `proximity_in/out`, `frame`) | Yes (`tool.type`, `hardware_id_wacom`) | Yes (`zwp_tablet_pad_v2::button`) | `wayland_protocols::wp::tablet::zv2::client` (~200–350 LoC dispatch). |
| **`winit` + `wgpu` + `egui`** | **Missing** | No on native Wayland | No | No | `rust-windowing/winit#99`; stylus degrades to pointer. |
| **`iced`** | **Missing** | No on native Wayland | No | No | Inherits `winit` gap. |
| **`slint`** | **Missing** | No on native Wayland | No | No | `slint-ui/slint#134`. |
| **GTK4 / Qt6 (baseline)** | **Full (mature)** | Yes | Yes | Yes | Heavy runtime closure + slower startup. |

## Performance, Footprint & XWayland Notes
- **Latency:** `tiny-skia` + `wl_shm` with damage-rect blitting over cached PDF page tiles gives instant startup, lowest RAM, and minimal NixOS closure (`wayland`, `libxkbcommon`). Move to `wgpu` (Vulkan-only via `raw-window-handle`) only if profiling shows 4K HiDPI pan/zoom CPU bottlenecks.
- **Vim modal editing:** Raw `wl_keyboard` + `xkbcommon` gives exact keysyms, repeat info, and modifiers with zero toolkit key-stealing.
- **Frame pacing:** Coalesce `zwp_tablet_tool_v2` samples per `frame` event and sync commits to `wl_surface::frame`.
- **XWayland pitfalls:** Fractional-scaling cursor offset, dropped pressure axes, and flaky ExpressKey bridging — do not rely on XWayland for the tablet path.

## Primary Sources
- `wayland-protocols` tablet-v2: https://docs.rs/wayland-protocols/latest/wayland_protocols/wp/tablet/zv2/client/index.html, https://wayland.app/protocols/tablet-unstable-v2
- `winit#99`: https://github.com/rust-windowing/winit/issues/99
- `slint#134`: https://github.com/slint-ui/slint/issues/134
- Qt6 `QTabletEvent`: https://doc.qt.io/qt-6/qtabletevent.html
- KDE Wayland tablet docs: https://develop.kde.org/docs/features/tablet/
