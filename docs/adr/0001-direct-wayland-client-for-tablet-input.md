# Direct Wayland Client for Native Tablet Input

Covalence uses direct `wayland-client` + `smithay-client-toolkit` + `wayland-protocols` (`zwp_tablet_manager_v2`) + `xkbcommon` instead of `winit`-based GUI toolkits (`egui`, `iced`, `slint`) or linking GTK4/Qt6. System GTK color theming is read directly from `gtk-4.0`/`gtk-3.0` CSS color tokens and `xdg-desktop-portal` Settings rather than linking `libgtk-4`.

- **Considered Options**:
  - `egui` / `iced` / `slint` via `winit`: rejected because `winit`'s Wayland backend lacks `zwp_tablet_manager_v2`, dropping Wacom Intuos S pressure, tilt, eraser identity, and pad ExpressKeys.
  - GTK4 / Qt6: rejected due to heavy runtime closures and slower startup.
- **Consequences**: More low-level Wayland plumbing (~300–600 LoC) and Linux Wayland-first scope, in exchange for minimal RAM/startup, zero toolkit key-stealing for Vim motions, and full native Wacom Intuos S support.
