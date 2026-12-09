# WristRig App Development Guide (`app.json` v1 / Theme v3.1)

WristRig apps are independent processes or declarative external services installed under:
```text
<WristRigRoot>/apps/<app_id>/
  ├── app.json          # Required manifest
  ├── icon.png          # Optional custom PNG icon (auto-detected)
  └── <your-binary>.exe # Optional managed executable
```

---

## 1. `app.json` Full Schema

```jsonc
{
  "id": "trueframe",
  "name": "TrueFrame",
  "version": "1.0.0",
  "author": "Your Name",
  "license": "MIT",
  "description": "VR photo gallery & slideshow app for WristRig.",
  "tags": ["photo", "gallery", "vr"],
  "min_wristrig_version": "0.1.0",
  "homepage": "https://github.com/...",
  "repository": "https://github.com/...",
  "update_url": "https://raw.githubusercontent.com/.../registry.json",

  // Built-in icon preset ("camera", "image", "music", "keyboard", "monitor", "browser", "bell", "settings", "gamepad", "clock", "terminal")
  // OR relative PNG path ("icon.png"). If omitted, `icon.png` in the app folder is auto-detected.
  "icon": "camera",

  // Managed app executable (omit if launched externally by the user)
  "command": "TrueFrame.exe",
  "args": [],

  // Optional outbound HTTP state polling (if the app exposes a local JSON endpoint instead of WebSocket)
  "state": {
    "http": {
      "url": "http://127.0.0.1:47110/state",
      "interval_ms": 1000,
      "timeout_ms": 500
    },
    "apply_action_response": true,
    "map": {
      "status": "$.status",
      "count": "$.photo_count",
      "current_photo": "$.current_photo"
    }
  },

  // Declared state keys (accessible in templates as `{<id>.<key>}`)
  "keys": {
    "status": "string",
    "count": "number",
    "current_photo": "string"
  },

  // Per-app settings, shown on the app's own page (Settings > Apps > the app's row)
  // Persisted in `wristrig.json` and replayed as `setting_changed` events on WebSocket register.
  "settings": [
    {
      "key": "interval_sec",
      "label": "Slide Interval",
      "kind": "select",
      "options": ["3s", "5s", "10s", "30s"],
      "default": "5s"
    },
    {
      "key": "shuffle",
      "label": "Shuffle",
      "kind": "toggle",
      "default": false
    }
  ],

  // Actions shown in the Apps Grid / Favorites Dock
  "actions": {
    "open": {
      "label": "TrueFrame",
      "presentation": "inline", // "inline" | "floating"
      "http": { "method": "POST", "url": "http://127.0.0.1:47110/toggle" }
    }
  },

  // Multiple named Home Screen embedded widgets (`embeds.<variant>`)
  // Single-widget apps can alternatively use `"embed": { ... }` (alias for variant "default").
  "embeds": {
    "gallery": {
      "type": "row",
      "h": 62,
      "padding": 10,
      "gap": 8,
      "align": "center",
      "card": "surface",
      "radius": 18,
      "children": [
        { "type": "icon", "name": "image", "size": 22, "color": "accent" },
        { "type": "text", "flex": 1, "text": "Gallery ({trueframe.count})", "size": 14, "color": "text" },
        { "type": "button", "w": 84, "h": 36, "shape": "pill", "label": "Open", "on_click": "action:trueframe.open" }
      ]
    },
    "slideshow": {
      "type": "row",
      "h": 62,
      "padding": 10,
      "gap": 8,
      "align": "center",
      "card": "surface",
      "radius": 18,
      "children": [
        { "type": "icon", "name": "camera", "size": 22, "color": "accent" },
        { "type": "text", "flex": 1, "text": "{trueframe.current_photo}", "size": 13.5, "color": "text" },
        { "type": "button", "w": 46, "h": 36, "shape": "pill", "label": "Prev", "on_click": "widget:trueframe:prev" },
        { "type": "button", "w": 64, "h": 36, "shape": "pill", "label": "{trueframe.status}", "on_click": "widget:trueframe:toggle_slide" },
        { "type": "button", "w": 46, "h": 36, "shape": "pill", "label": "Next", "on_click": "widget:trueframe:next" }
      ]
    }
  }
}
```

Declare a numeric app setting with `"kind": "number"` and a numeric `default`.
Use `min`, `max`, and `step` to define its range and increments (the default step is 1).
For an omitted bound, the slider extends ten steps past the default or the opposite bound,
whichever is farther in that direction, and includes any saved value on that side.
The slider snaps from its lower bound and can also select the upper endpoint.
Users can click or drag the track alongside the minus and plus buttons. The row previews
the value during the drag, then saves it and sends a numeric `setting_changed` event
on release. Rows with limited space keep the value and both buttons.

---

## 2. How Themes Place Your Embedded Widgets

Any WristRig theme (`themes/<id>/theme.json`) can embed your named widgets anywhere using:
```json
{ "type": "widget_embed", "widget_id": "trueframe", "variant": "gallery" }
{ "type": "widget_embed", "widget_id": "trueframe", "variant": "slideshow" }
```
- If `variant` is omitted, WristRig selects `"default"` (from `"embed"`) or the first alphabetical variant in `"embeds"`.
- Supported Flexbox nodes inside `embed` / `embeds` and floating `content`: `row`, `col`, `spacer`, `text`, `button`, `bar`, `ring`, `icon`, `image`, `list`, `badge`, `divider`, `switch`, `tabs`, `slider`, `dropdown` (all nodes also support `"visible_if": "<app>.<flag>"` / `"!<app>.<flag>"`).
- Supported `on_click` commands inside embeds:
  - `action:<app_id>.<action_name>` — executes an HTTP/OSC/WS/Launch action declared in `actions`
  - `widget:<app_id>:<target>` — sends a WebSocket `ui_event` (`event: "click"`, `target: "<target>"`) to the app
  - `flick:<app_id>:<target>` — sends a directional flick `ui_event` (`event: "flick"`, `value: { "dir": "center"|"left"|"up"|"right"|"down" }`)
  - `toggle_widget_float:<app_id>` — toggles the app's 3D floating overlay window

---

## 3. Floating 3D Windows (Optional)

To give an app its own 3D spatial floating window in SteamVR (with optional zero-copy GPU texture video surface):
```jsonc
"actions": {
  "open": {
    "label": "Gallery",
    "presentation": "floating",
    "floating": {
      "title": "TrueFrame",
      "width_meters": 0.80,
      "distance_meters": 0.90,
      "curvature": 0.05,
      "canvas_width": 900,
      "canvas_height": 160,
      "default_state": "gallery",
      "content": { "type": "col", "gap": 8, "children": [ { "type": "state_switch" } ] },
      "states": {
        "gallery": { "...": "..." },
        "slideshow": { "...": "..." }
      },
      // Optional per-state physical & canvas size overrides (e.g. wide TKL vs compact Flick):
      "state_sizes": {
        "gallery":   { "width_meters": 0.80, "canvas_width": 900, "canvas_height": 160 },
        "slideshow": { "width_meters": 0.50, "canvas_width": 560, "canvas_height": 160 }
      },
      // Optional zero-copy D3D11_RESOURCE_MISC_SHARED texture attached seamlessly beneath the toolbar:
      "video_source": {
        "handle_key": "trueframe.gpu_handle",
        "width_key": "trueframe.gpu_w",
        "height_key": "trueframe.gpu_h",
        "widget_id": "trueframe",
        "target": "viewport"
      }
    }
  }
}
```
When the floating window is shown/hidden/closed in VR, WristRig sends `ui_event` with `event: "slot_shown"` / `"slot_hidden"` / `"slot_closed"` so your app can pause GPU rendering when hidden.

### Theme Sync (`theme_changed` event) & Live Rescan (`rescan_apps`)
- **Theme Sync**: Upon WebSocket `register` and whenever the user changes themes or accent colors, WristRig sends a `theme_changed` message containing the active `theme_id`, `color_name`, and full hex palette (`bg`, `surface`, `border`, `accent`, `text`, `muted`, `success`, `danger`) so your app can harmonize its own UI or rendering.
- **Zero-Process Hosted Apps (`host_widget` + `host_payload`)**: An app manifest with no `command` can specify `"host_widget": "desktop"` and `"host_payload": { ... }` inside `floating`, delegating lifecycle & video capture to a host app. Send `{"type": "rescan_apps"}` over WebSocket after generating a new `apps/<id>/app.json` to make it appear immediately without restarting WristRig.

---

### Text Fields (typed with the Keyboard app)

There is no text box node. A field is a button that asks the Keyboard app to type for it:

```json
{ "type": "button", "flex": 1, "h": 42, "text_align": "left", "label": "{myapp.name_preview}",
  "on_click": "text_input:myapp:name:myapp.name" }
```

`text_input:<app id>:<field>[:<state key holding the current text>]` opens the keyboard (if it is not open) and puts it in field mode, starting from the current text. While the user types, your app receives
`{"type":"ui_event","event":"text_input","target":"<field>","value":{"text":"...","done":false}}` with the whole text each time, and once more with `"done": true` when Enter is pressed. Show the text through your own state key. Japanese input works as in the keyboard's VRChat mode. The Keyboard app must be enabled, and a WristRig core older than 0.1.14 ignores the command, so keep another way in (paste, presets) where it matters.

## 4. IPC Protocols

- **WebSocket v1** (`ws://127.0.0.1:42100`, env `WRISTRIG_WS_PORT`):
  - Register: `{"type":"register","protocol_version":1,"widget":"<id>","version":"1.0.0"}`
  - Push state: `{"type":"state_update","widget":"<id>","data":{"key":"value"}}`
  - Receive UI events: `{"type":"ui_event","widget":"<id>","event":"click|flick|setting_changed|pointer_click|pointer_scroll|slot_shown|slot_hidden","target":"...","value":...}`
  - Receive shutdown: `{"type":"shutdown"}`
- **HTTP Push** (`http://127.0.0.1:42101`, env `WRISTRIG_HTTP_PORT`):
  - `POST /api/apps/<id>/state` (JSON object body, `Content-Type: application/json`)
  - `POST /api/notifications` (`{"title":"...","content":"...","source":"TrueFrame","timeout_ms":4000}`) — pops up a HUD toast in VR.
