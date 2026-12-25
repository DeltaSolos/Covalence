# GUI Toolkit and Wayland Tablet Input Stack

Type: research
Status: resolved

## Question

Which minimal-dependency Rust GUI and GPU rendering stack delivers the lowest latency and smallest footprint on **Linux Wayland** while natively supporting **Wacom tablet input** (`Wacom Intuos S Pen` and `Wacom Intuos S Pad`)?

Evaluate candidates such as **`wgpu` + custom minimal compositor/UI**, **`egui` (`eframe` / `wgpu`)**, **`iced`**, **`slint`**, and direct **`wayland-client` + `zwp_tablet_manager_v2`** (plus optional C++ options like Qt/GTK only as a comparison baseline).

Specifically verify:

1. **Wayland tablet protocol support** (`zwp_tablet_manager_v2` / `tablet-v2`): pen pressure, tilt, proximity/hover, eraser button, and pad express keys.
2. **Stroke-to-photon latency** for smooth vector ink drawing on top of high-DPI rasterized PDF pages.
3. **Keyboard-first Vim modal editing** ergonomics (custom key routing without fighting toolkit defaults).
4. **Dependency weight, startup time, RAM usage**, and clean **NixOS** build support.
5. Whether XWayland fallback has any tablet quirks versus native Wayland.

## Answer

**Direct `wayland-client` + `smithay-client-toolkit` + `wayland-protocols` (`wp::tablet::zv2::client`) + `xkbcommon`** with **`tiny-skia` + `wl_shm`** (optional `wgpu` Vulkan WSI later behind a canvas trait) is the only minimal-dependency Rust stack with full native **Wacom Intuos S** pen & pad support on Wayland. `egui`, `iced`, and `slint` all rely on `winit`, which still lacks `zwp_tablet_manager_v2` on Wayland.

Full findings: [02-gui-toolkit-and-wayland-tablet.md](../research/02-gui-toolkit-and-wayland-tablet.md).
