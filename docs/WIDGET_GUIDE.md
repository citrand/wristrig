# WristRig Widget Protocol & Authoring Guide (v1.1)

This guide defines how external applications and plugins integrate with **WristRig** in any language (Rust, C#, Python, Node.js, Go, etc.).

## Choosing an Integration Mode

"Who starts the process" (**External** vs. **Managed**) and "which direction communication flows" (**Outbound** vs. **Inbound**) are independent choices:

| Scenario | Recommended Mode | App Code Changes |
|---|---|---|
| Existing app with an HTTP / OSC API (e.g., TrueFrame) | **Outbound** (`widget.json` only) | **None** |
| High-frequency updates or custom WristRig-only widget | **Inbound** (WebSocket / HTTP push) | Uses v1 protocol |
| Hybrid (HTTP actions + pushed state) | **Outbound + Inbound** | Minimal |

### Naming & State Store Rules (Common)
- **Widget ID**: `^[a-z0-9][a-z0-9_-]{0,31}$`. Folder name under `widgets/<id>/` MUST match `"id"`.
- **Key Addressing**: `<widget_id>.<key>`. The **first `.`** separates `widget_id` from `key`.
- **Reserved Keys**:
  - `<id>._connected` (`bool`): Whether WristRig is currently communicating with the widget.
  - `<id>._running` (`bool`, Managed only): Whether the child process is alive (distinct from `_connected`).
- **Placement of `widget.json`**: Apps bundle `widget.json` in their distribution; the user (or WristRig's import flow) places it at `widgets/<id>/widget.json`. If the user changes the app's port, they must also update the URL port in `widget.json`.

---

## Part 1: Outbound (WristRig → App)

Ideal for existing apps that already expose a local HTTP or OSC API. No code changes are required in the app.

### Complete `widgets/<id>/widget.json` Example (TrueFrame)

```json
{
  "id": "trueframe",
  "name": "TrueFrame",
  "version": "1.0.0",
  "state": {
    "http": {
      "url": "http://127.0.0.1:47110/state",
      "interval_ms": 1000,
      "timeout_ms": 800,
      "retry_interval_ms": 3000
    },
    "map": {
      "gallery_shown": "galleryShown",
      "steam_vr": "steamVr"
    },
    "apply_action_response": true
  },
  "actions": {
    "toggle_gallery": {
      "label": "Gallery",
      "icon": "image",
      "state_key": "gallery_shown",
      "http": {
        "method": "POST",
        "url": "http://127.0.0.1:47110/gallery/toggle"
      }
    }
  },
  "keys": {
    "gallery_shown": "bool",
    "steam_vr": "bool"
  }
}
```

### Outbound State Polling (`state.http` + `map`)
- **`interval_ms`**: Polling interval on success (default `1000`, minimum `200`).
- **`timeout_ms`**: Per-request timeout (default `800`).
- **`retry_interval_ms`**: Backoff interval when the app is unreachable or returns non-2xx (default `3000`).
- **`map`**: Maps `{ "<wristrig_key>": "<json_field_or_dot_path>" }` from the JSON response into `<widget_id>.<wristrig_key>`.
- **`_connected`**: Automatically set to `true` on 2xx JSON response, and `false` on connection error / timeout / non-2xx.
- **`apply_action_response`** (default `true`): When an `http` action belonging to the same widget returns a 2xx JSON object, WristRig immediately applies `state.map` to that response so toggle indicators update without waiting for the next poll.
- Note: WristRig sends native HTTP requests without an `Origin` header, so companion apps do not need permissive CORS headers (`Access-Control-Allow-Origin: *`) and can safely reject `Origin`-bearing browser requests.

### Outbound Action Declarations (`actions`)
- Each action declares `label`, optional `icon`, optional `state_key` (for toggle highlighting in skins), optional `presentation`, and one transport (`http`, `ws`, `osc`, or `launch`).
- **`presentation`**:
  - `"inline"` *(default)*: Execute directly without opening a WristRig container (ideal for standalone VR apps like TrueFrame or quick toggles).
  - `"floating"`: Open a 3D floating window styled with the active skin's `floating_frame` defaults, automatically rendering the widget's `keys` and `actions` (optional `"floating": { "width_meters": 0.42, "distance_meters": 0.65, "curvature": 0.06 }` overrides).
  - `"modal"`: Present inside an in-panel modal.
- Actions declared in `widget.json` are registered as `action:<widget_id>.<action_name>` for skins.
- Supported `keys` types: `"bool"`, `"number"`, `"string"`, `"list"`.

---

## Part 2: Inbound (App → WristRig)

Use Inbound when an app pushes state to WristRig or receives click/scroll events over WebSocket.

### 2.1 Runtime Discovery (`%APPDATA%\WristRig\runtime.json`)
On startup, WristRig writes `%APPDATA%\WristRig\runtime.json` (and removes it on graceful shutdown):

```json
{
  "protocol_version": 1,
  "pid": 12345,
  "ws_url": "ws://127.0.0.1:42100",
  "http_url": "http://127.0.0.1:42101"
}
```

### 2.2 Local Security Policy (Loopback Only)
Both WebSocket and HTTP listeners bind exclusively to `127.0.0.1` and enforce:
1. **`Origin` rejection**: Any WS upgrade or HTTP request with an `Origin` header is rejected with `403 Forbidden`.
2. **`Host` validation**: Any request with a `Host` other than `127.0.0.1` or `localhost` (with optional port) is rejected with `403 Forbidden`.
3. **HTTP `Content-Type`**: `POST` requests must send `Content-Type: application/json` (`415 Unsupported Media Type` otherwise).
4. **Size limit**: Maximum `64 KiB` per message/request (`413 Payload Too Large`).

### 2.3 WebSocket Protocol (`protocol_version: 1`)
- **Register (Widget → WristRig)**:
  ```json
  { "type": "register", "protocol_version": 1, "widget": "my-widget", "version": "1.0.0" }
  ```
  Response:
  ```json
  { "type": "register_ack", "ok": true, "protocol_version": 1, "widget": "my-widget" }
  ```
  - Duplicate IDs replace the previous connection.
  - Malformed JSON returns `{"type":"error","code":"invalid_json","message":"..."}` without disconnecting.
- **State Update (Widget → WristRig)**:
  ```json
  { "type": "state_update", "widget": "my-widget", "replace": false, "data": { "status": "ONLINE" } }
  ```
  - Shallow merge by default (`null` deletes a key; `"replace": true` replaces all keys except `_connected`). Recommended max cadence: **30 Hz**.
- **UI Event (WristRig → Widget)**:
  ```json
  { "type": "ui_event", "widget": "my-widget", "event": "click", "target": "play_pause", "value": null }
  ```
  - `value` is reserved for future slider/hold interactions.
- **Reconnect & Disconnect**:
  - Registering sets `_connected = true`; disconnecting sets `_connected = false`.
  - State Store is in-memory; on WristRig restart, reconnect with exponential backoff (`1s → 2s → 5s` cap) and re-send full state.

### 2.4 HTTP One-Shot Push
- **`POST /api/widgets/<id>/state`**:
  - Sets `<id>._connected = true` and merges the JSON object body into `<id>.*`.
  - Optional query params: `?ttl_ms=10000` (auto-marks `_connected = false` if no update arrives before expiry) and `?replace=true`.
  - Status codes: `200`, `400`, `403`, `413`, `415`.
- **`DELETE /api/widgets/<id>/state`**:
  - Clears all keys for `<id>` and sets `<id>._connected = false`.

### 2.5 Optional UDP OSC Receiver
- Disabled by default because port `9001` conflicts with other VRChat OSC receivers (such as VRCFT). Manual port config is a fallback; **OSCQuery** automatic port discovery is planned as the primary path.

---

## Part 3: Managed Widget Lifecycle (`command` Present)

Add `"command"` to `widgets/<id>/widget.json` and include `<id>` in `widgets.managed` in `wristrig.json` so WristRig starts and stops the widget automatically:

```json
{
  "id": "my-widget",
  "name": "My Managed Widget",
  "version": "1.0.0",
  "command": "my-widget.exe",
  "args": [],
  "env": {}
}
```

- **Command Sandboxing & Working Directory**: Working directory is always `widgets/<id>/`. For security and portability, `command` MUST be a relative path to an executable inside `widgets/<id>/` (absolute paths, `..`, and system `PATH` lookups such as `"python"` are rejected). Self-contained binaries are required for Managed distribution.
- **Injected Environment Variables**: `WRISTRIG_WIDGET_ID`, `WRISTRIG_WS_URL`, `WRISTRIG_HTTP_URL`.
- **Port Allocation for Outbound-Only Managed Widgets**: Declare the fixed local port in `widget.json` (`state.http.url` / `actions.*.http.url` and `env` / `args`).
- **Process vs. Communication State**:
  - `<id>._running` reflects process liveness (`true` while spawned, `false` on stop/exit).
  - `<id>._connected` reflects active communication (WebSocket connected, HTTP POST within TTL, or Outbound `state.http` succeeding).
- **Graceful Shutdown**: On exit, WristRig broadcasts `{"type": "shutdown"}` over WebSocket, waits briefly, and then terminates child processes. Managed widgets that do not connect via WebSocket are terminated directly; connect to WebSocket if you need a graceful shutdown signal.
