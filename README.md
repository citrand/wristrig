# WristRig

[日本語版 README はこちら (Japanese)](README.ja.md)

**WristRig** is a modular SteamVR wrist-mounted overlay and skinnable launcher written in **Rust** and released under the **MIT License**.

Instead of mimicking a physical wristwatch bezel, WristRig treats the space around your wrist as a floating, modular UI surface supporting free-form shapes, shade folding, instant theme switching, telemetry, and asynchronous quick actions.

## Key Features

- **Wrist Tracking & Gaze Hysteresis**
  - Attach to the `left` or `right` hand with ergonomic presets (`back_of_wrist`, `inner_wrist`) plus fine-grained `position_offset` and `rotation_offset`.
  - Configurable overlay `curvature` and transparent RGBA rendering.
  - Gaze-to-wrist hysteresis (`show_angle_deg` / `hide_angle_deg`) with smooth fade transitions to prevent flickering, and low-power behavior when hidden.
  - The panel can also be mounted on the `head` (follows the headset) or in the `world` (stays where you put it); there it is always shown. Grab it with the grip to place it; each mount keeps its own placement.
  - Hold the keyboard button (X on most controllers) to hide or show the main panel. "Hide / Show Main Panel" and "Hide / Show Everything" are also separate actions you can bind in SteamVR.
- **Customizable Declarative Skin Switching (Native 2D)**
  - Ultra-lightweight native rendering (`tiny-skia` + `ab_glyph`, ~10–20 MB RAM, zero WebView/Chromium overhead) uploaded to a single persistent Direct3D 11 texture (`SetOverlayTexture` + `IsPremultiplied`).
  - Skins live under `skins/<skin-name>/skin.json` and declaratively define layout elements (`card`, `text`, `bar`, `button`, `list`), states (`compact`, `expanded`, etc.), color themes, and `{widget_id.key}` data bindings with live hot reload.
- **Language-Agnostic Widget Plugin Architecture**
  - **Built-in Core Providers**: OpenVR battery (`vr.*`) and local clock (`time.*`).
  - **Managed Widgets (`widgets/<id>/widget.json`)**: Any language (Rust, Python, Node.js, Go, C#, etc.) automatically launched and stopped with WristRig.
  - **External Widgets & Direct Integrations**: Connect over local WebSocket (`127.0.0.1:42100`), lightweight HTTP POST (`127.0.0.1:42101/api/widgets/<id>/state`), or optional UDP OSC receiver.
- **VRChat AFK Avoidance & Input Isolation**
  - Keeps `VROverlayInputMethod_None` with a custom 38° raycast + 90Hz pointer dot overlay so SteamVR's built-in laser never triggers AFK.
  - Uses OpenVR `IVRInput` 3-action-set priority capture (`main` / `trigger` / `stick`) so clicks and scrolling never bleed through into VR games.
- **Standard Outbound Action Transports**
  - Asynchronous execution with timeouts and live status feedback for **`osc`**, **`http` / `ws`**, **`launch`** (binaries & `steam://...` URIs), and **`widget`** events.
- **Optional External Notification Compatibility**
  - Clean-room listeners for receiving notifications from existing VR notification tools (such as XSOverlay-compatible WebSocket payloads on default port `42070` with `?client=` support, and Legacy UDP payloads on default port `42069`).
  - Both listeners are disabled by default and support custom ports in `wristrig.json` to avoid port conflicts with existing tools.

## Getting Started

### Prerequisites

- Rust toolchain (Edition 2024 / `cargo`)
- SteamVR (for live VR overlay runtime)

### Download

Pick one of the two packages from [Releases](https://github.com/citrand/wristrig/releases/latest), unpack it, run `wristrig.exe`, and look at the back of your left wrist in SteamVR.

- `WristRig-v*-full-windows-x64.zip` — the **full set**: the Keyboard, Desktop, Media, Notifications and Alarm apps are included and ready to use.
- `WristRig-v*-windows-x64.zip` — the standard package: WristRig and its themes only. Add apps from Settings → Catalog.

Apps and themes can be added or updated from the catalog later either way. If nothing appears, `%APPDATA%\WristRig\wristrig.log` holds a record of the start.

### Quick Setup

1. Copy the example configuration file:
   ```sh
   cp wristrig.example.json wristrig.json
   ```
2. Edit `wristrig.json` to customize your target hand, gaze angles, skin/theme, actions, and optional compatibility listeners.
   Released builds keep `wristrig.json` in `%APPDATA%\WristRig`, so settings survive unpacking a new version into another folder; a file found next to the executable is carried over on first start. If the settings or the chosen theme cannot be loaded, WristRig starts in a built-in safe mode instead of failing.
3. Build and check the project:
   ```sh
   cargo check
   cargo run
   ```

### Previewing the Default Skin in a Browser

You can open `skins/cyber-dock/layout.html` directly in any modern web browser to preview the default skin, switch between `shade` / `watch` / `expanded` states, test themes (`cyan`, `amber`, `magenta`), trigger mock actions, and preview incoming notifications without launching SteamVR.

## Project Structure

```text
wristrig/
├── Cargo.toml
├── LICENSE
├── README.md
├── README.ja.md
├── wristrig.example.json
├── skins/
│   └── cyber-dock/          # Default modular floating dock skin
│       ├── skin.json
│       ├── layout.html
│       ├── style.css
│       └── script.js
└── src/
    ├── main.rs              # Application entrypoint & async runtime wiring
    ├── config.rs            # wristrig.json configuration schema & loader
    ├── events.rs            # Internal telemetry, action, and notification events
    ├── vr/                  # Wrist tracking, gaze hysteresis & overlay backend
    ├── actions/             # Async action dispatcher (OSC, HTTP/WS, Launch, Hotkey)
    ├── compat/
    │   └── notifications.rs # Optional external VR notification WS/UDP listeners
    └── skin/                # Skin manifest loader, .wrskin support, hot reload & bridge
```

## Documentation

- [Skin Authoring Guide](docs/SKIN_GUIDE.md) — How to design declarative `skin.json` layouts, themes, and bindings
- [Widget Authoring Guide](docs/WIDGET_GUIDE.md) — How to build Managed (`widgets/<id>/`) and External Widgets in any language

## Acknowledgments & Inspirations

WristRig is an independent, clean-room open-source project built with deep respect for the pioneering software that inspired its design:

- **XSOverlay** — for pioneering wrist-mounted VR utility overlays, notifications, and a vibrant notification ecosystem.
- **Winamp** — for the timeless culture of user-customizable skins and expressive UI theming.
- **Visual Studio Code** — for its clean extension, theme, and settings architecture.
- **Android** — for the intuitive home-screen launcher model with freely arranged app shortcuts, embedded widgets, and installable web apps (PWAs).

WristRig is not affiliated with, endorsed by, or sponsored by any of the projects or organizations mentioned above. All product names and trademarks are the property of their respective owners.

## Disclaimer & Clean-Room Policy

WristRig is an independent, clean-room open-source project. Any compatibility with third-party notification protocols (such as XSOverlay WebSocket/UDP payloads) is **unofficial** and implemented solely from publicly documented protocol shapes without copying third-party source code, proprietary assets, or trademarks. All product names and trademarks remain the property of their respective owners.

## License

Licensed under the [MIT License](LICENSE).
