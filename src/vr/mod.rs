//! VR wrist tracking, gaze hysteresis, custom raycast pointer, IVRInput, and declarative native rendering.

pub mod gaze;
pub mod input;
pub mod openvr_ffi;
pub mod overlay;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use chrono::Local;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::config::{AppConfig, HudNotificationConfig, SkinConfig, WristConfig};
use crate::events::NotificationEvent;
use crate::skin::d2d::UiDrawCmd;
use crate::skin::renderer::{NativeSkinRenderer, SkinUiCommand};
use crate::skin::{FloatingWindowDef, GpuVideoSource, SkinManager, SkinManifest};
use crate::vr::overlay::{OpenVrOverlayBackend, VrPointerEvent, VrPointerTarget};
use crate::widgets::manager::{
    WidgetManifest, build_widget_floating_window, is_multi_instance_floating,
};
use crate::widgets::store::WidgetStateStore;

/// Handle to control and stop the background SteamVR tracking & rendering thread.
pub struct VrRuntimeHandle {
    stop_flag: Arc<AtomicBool>,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

impl VrRuntimeHandle {
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for VrRuntimeHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawn the unified SteamVR + declarative native `tiny-skia` rendering thread.
pub fn spawn_vr_runtime(
    wrist_config: WristConfig,
    skin_config: SkinConfig,
    manifest: SkinManifest,
    skins_root: PathBuf,
    actions_manifest_path: PathBuf,
    widget_manifests: Arc<std::sync::Mutex<HashMap<String, WidgetManifest>>>,
    store: WidgetStateStore,
    ui_cmd_tx: mpsc::UnboundedSender<SkinUiCommand>,
    mut wrist_override_rx: watch::Receiver<Option<WristConfig>>,
    mut skin_override_rx: watch::Receiver<Option<String>>,
    mut hud_notif_rx: mpsc::UnboundedReceiver<NotificationEvent>,
    mut notif_cfg_rx: watch::Receiver<HudNotificationConfig>,
    mut autolaunch_cmd_rx: watch::Receiver<Option<bool>>,
) -> VrRuntimeHandle {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop_flag);

    let join_handle = std::thread::Builder::new()
        .name("wristrig-vr".to_string())
        .spawn(move || {
            let canvas_width = manifest.canvas.width;
            let canvas_height = manifest.canvas.height;
            let mut skin_name = skin_config.active.clone();
            let skin_hot_reload = skin_config.hot_reload;

            let mut renderer = match NativeSkinRenderer::new(manifest, &skin_config) {
                Ok(r) => r,
                Err(err) => {
                    warn!(error = %err, "failed to initialize native skin renderer");
                    return;
                }
            };

            // SteamVR may not be up yet (or not answering yet): keep trying rather than leave
            // a WristRig that runs but can never show anything.
            let mut waiting_said = false;
            let mut backend = loop {
                match OpenVrOverlayBackend::connect(
                    wrist_config.clone(),
                    canvas_width,
                    canvas_height,
                    &actions_manifest_path,
                ) {
                    Ok(mut b) => {
                        b.set_skin_metrics(canvas_width, canvas_height, renderer.anchor());
                        let registered = b.is_steamvr_autolaunch();
                        store.set("_sys", "steamvr_autolaunch", Value::Bool(registered));
                        let _ = ui_cmd_tx.send(SkinUiCommand::SystemCommand("refresh_settings".to_string()));
                        crate::notice::steamvr_connected();
                        break b;
                    }
                    Err(err) => {
                        if !waiting_said {
                            waiting_said = true;
                            warn!(error = %err, "could not connect to SteamVR; waiting for it");
                            crate::notice::waiting_for_steamvr();
                        }
                        std::thread::sleep(Duration::from_secs(3));
                    }
                }
            };

            let skin_manager = SkinManager::new(&skins_root);
            let mut skin_manifest_path = skin_manager.resolve_manifest_path(&skin_name);
            let mut last_skin_mtime = file_mtime(&skin_manifest_path);

            let mut widget_embeds: HashMap<(String, String), crate::skin::SkinNode> = HashMap::new();
            if let Ok(manifests) = widget_manifests.lock() {
                for (id, m) in manifests.iter() {
                    if let Some(e) = &m.embed {
                        widget_embeds.insert((id.clone(), "default".to_string()), e.clone());
                    }
                    for (var, e) in &m.embeds {
                        widget_embeds.insert((id.clone(), var.clone()), e.clone());
                    }
                }
            }
            renderer.set_widget_embeds(widget_embeds);
            renderer.set_theme_dir(skin_manager.resolve_skin_path(&skin_name));

            let config_path = AppConfig::active_config_path();
            let mut last_config_mtime = file_mtime(&config_path);

            let mut floating_renderers: HashMap<String, NativeSkinRenderer> = HashMap::new();
            let mut floating_video_sources: HashMap<String, GpuVideoSource> = HashMap::new();
            let mut floating_host_meta: HashMap<String, (String, String, Option<serde_json::Value>)> =
                HashMap::new();
            let mut floating_hidden: HashSet<String> = HashSet::new();
            // Last accepted launcher tap per app: showing / hiding a window starts or stops its app's
            // capture, so taps that arrive faster than that can settle are dropped.
            let mut last_float_toggle: HashMap<String, Instant> = HashMap::new();
            let mut last_video_uv: HashMap<String, (f32, f32)> = HashMap::new();
            let mut notif_cfg = notif_cfg_rx.borrow().clone();
            let mut active_toasts: Vec<ActiveHudToast> = Vec::new();
            let mut pending_toasts: VecDeque<NotificationEvent> = VecDeque::new();
            let mut hud_toasts_dirty = false;
            // Frames left on which the pop-up picture is handed to SteamVR again (see below).
            let mut hud_toast_resubmit = 0u8;
            let session_start = Instant::now();
            let mut last_tick = Instant::now();
            let mut last_telemetry_push = Instant::now() - Duration::from_secs(10);
            let mut last_watch_check = Instant::now();
            let mut fps_window_start = Instant::now();
            let mut fps_frame_count: u32 = 0;
            let mut acc_tick_ms: f32 = 0.0;
            let mut acc_render_ms: f32 = 0.0;
            let mut acc_video_ms: f32 = 0.0;
            let mut acc_wait_ms: f32 = 0.0;
            let mut uploaded_first_frame = false;
            let mut last_ui_upload = Instant::now() - Duration::from_secs(1);
            let mut ui_upload_ema_ms: f32 = 0.0;
            let mut last_video_sync = Instant::now() - Duration::from_secs(1);
            let mut video_sync_ema_ms: f32 = 0.0;

            while !thread_stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                let dt = now.duration_since(last_tick).as_secs_f32().min(0.1);
                last_tick = now;

                // Apply immediate wrist transform updates from in-VR skin settings buttons.
                if wrist_override_rx.has_changed().unwrap_or(false) {
                    if let Some(new_wrist) = wrist_override_rx.borrow_and_update().clone() {
                        backend.apply_wrist_config(new_wrist);
                    }
                }
                if autolaunch_cmd_rx.has_changed().unwrap_or(false) {
                    if let Some(target_enabled) = *autolaunch_cmd_rx.borrow_and_update() {
                        match backend.set_steamvr_autolaunch(target_enabled) {
                            Ok(actual) => {
                                store.set("_sys", "steamvr_autolaunch", Value::Bool(actual));
                            }
                            Err(err) => {
                                warn!(error = %err, "failed to update SteamVR auto-launch registration");
                                let actual = backend.is_steamvr_autolaunch();
                                store.set("_sys", "steamvr_autolaunch", Value::Bool(actual));
                            }
                        }
                        let _ = ui_cmd_tx.send(SkinUiCommand::SystemCommand("refresh_settings".to_string()));
                    }
                }

                // Switch active skin live when `sys:cycle_skin` is triggered.
                if skin_override_rx.has_changed().unwrap_or(false) {
                    if let Some(next_skin) = skin_override_rx.borrow_and_update().clone() {
                        match skin_manager.load_manifest(&next_skin) {
                            Ok(new_manifest) => {
                                let (nw, nh, n_anchor) = (
                                    new_manifest.canvas.width,
                                    new_manifest.canvas.height,
                                    new_manifest.anchor,
                                );
                                skin_name = next_skin;
                                skin_manifest_path = skin_manager.resolve_manifest_path(&skin_name);
                                last_skin_mtime = file_mtime(&skin_manifest_path);
                                renderer.reload_manifest(new_manifest, skin_manager.resolve_skin_path(&skin_name));
                                backend.set_skin_metrics(nw, nh, n_anchor);
                                // Apps must hear that their windows are gone, or they keep
                                // capturing for windows that no longer exist.
                                for win_id in floating_renderers.keys() {
                                    if let Some(ev) = slot_closed_event(win_id, floating_host_meta.remove(win_id)) {
                                        let _ = ui_cmd_tx.send(ev);
                                    }
                                }
                                floating_host_meta.clear();
                                floating_renderers.clear();
                                floating_video_sources.clear();
                                floating_hidden.clear();
                                backend.close_all_floating_windows();
                            }
                            Err(err) => warn!(skin = %next_skin, error = %err, "failed to switch skin"),
                        }
                    }
                }

                // Hot-reload wristrig.json and skin.json once per second.
                if now.duration_since(last_watch_check) >= Duration::from_secs(1) {
                    last_watch_check = now;
                    let cfg_mtime = file_mtime(&config_path);
                    if cfg_mtime.is_some() && cfg_mtime != last_config_mtime {
                        last_config_mtime = cfg_mtime;
                        match AppConfig::load_from_path(&config_path) {
                            Ok(reloaded) => {
                                backend.apply_wrist_config(reloaded.wrist);
                                if reloaded.skin.active != skin_name {
                                    match skin_manager.load_manifest(&reloaded.skin.active) {
                                        Ok(new_manifest) => {
                                            let (nw, nh, n_anchor) = (
                                                new_manifest.canvas.width,
                                                new_manifest.canvas.height,
                                                new_manifest.anchor,
                                            );
                                            skin_name = reloaded.skin.active.clone();
                                            skin_manifest_path =
                                                skin_manager.resolve_manifest_path(&skin_name);
                                            last_skin_mtime = file_mtime(&skin_manifest_path);
                                            renderer.reload_manifest(new_manifest, skin_manager.resolve_skin_path(&skin_name));
                                            backend.set_skin_metrics(nw, nh, n_anchor);
                                            for win_id in floating_renderers.keys() {
                                                if let Some(ev) = slot_closed_event(win_id, floating_host_meta.remove(win_id)) {
                                                    let _ = ui_cmd_tx.send(ev);
                                                }
                                            }
                                            floating_host_meta.clear();
                                            floating_renderers.clear();
                                            floating_video_sources.clear();
                                            floating_hidden.clear();
                                            backend.close_all_floating_windows();
                                            info!(theme = %skin_name, "hot-reloaded active theme from wristrig.json");
                                        }
                                        Err(err) => warn!(
                                            skin = %reloaded.skin.active,
                                            error = %err,
                                            "failed to hot-reload active skin from wristrig.json"
                                        ),
                                    }
                                }
                            }
                            Err(err) => warn!(error = %err, "failed to hot-reload wristrig config"),
                        }
                    }

                    if skin_hot_reload {
                        let sk_mtime = file_mtime(&skin_manifest_path);
                        if sk_mtime.is_some() && sk_mtime != last_skin_mtime {
                            last_skin_mtime = sk_mtime;
                            match skin_manager.load_manifest(&skin_name) {
                                Ok(new_manifest) => {
                                    let (nw, nh, n_anchor) = (
                                        new_manifest.canvas.width,
                                        new_manifest.canvas.height,
                                        new_manifest.anchor,
                                    );
                                    renderer.reload_manifest(new_manifest, skin_manager.resolve_skin_path(&skin_name));
                                    backend.set_skin_metrics(nw, nh, n_anchor);
                                }
                                Err(err) => warn!(error = %err, "failed to hot-reload skin.json"),
                            }
                        }
                    }
                }

                // Tick SteamVR poses, gaze hysteresis, custom raycast, grip-grab, and IVRInput.
                let t0 = Instant::now();
                let tick = backend.tick(dt);
                acc_tick_ms += t0.elapsed().as_secs_f32() * 1000.0;
                if tick.quit_requested {
                    info!("SteamVR requested application quit");
                    break;
                }
                if let Some(grabbed_wrist) = tick.grabbed_wrist_config {
                    let _ = ui_cmd_tx.send(SkinUiCommand::WristGrabbed(grabbed_wrist));
                }

                // Handle 90Hz pointer hover/click/scroll across both wrist overlay and 3D floating windows.
                let mut pending_cmds: Vec<SkinUiCommand> = Vec::new();
                let mut had_urgent_ui_event = tick.toggle_keyboard_requested;
                if tick.toggle_keyboard_requested {
                    pending_cmds.push(SkinUiCommand::ToggleWidgetFloat("keyboard".to_string()));
                }
                for targeted in tick.pointer_events {
                    if !matches!(targeted.event, VrPointerEvent::Move { .. }) {
                        had_urgent_ui_event = true;
                    }
                    let cmd_opt = match targeted.target {
                        VrPointerTarget::Main => renderer.handle_pointer(targeted.event),
                        VrPointerTarget::Floating(win_id) => {
                            let res = floating_renderers
                                .get_mut(&win_id)
                                .and_then(|fr| fr.handle_pointer(targeted.event));
                            if let Some(SkinUiCommand::StateChanged(ref new_state)) = res {
                                if let Some(fr) = floating_renderers.get_mut(&win_id) {
                                    if let Some(sz) = fr.manifest().state_sizes.get(new_state).cloned() {
                                        let cw = sz.canvas_width.unwrap_or(fr.manifest().canvas.width);
                                        let ch = sz.canvas_height.unwrap_or(fr.manifest().canvas.height);
                                        fr.resize_canvas(cw, ch);
                                        if let Some(wm) = sz.width_meters {
                                            backend.set_floating_size(&win_id, wm, cw, ch);
                                        }
                                    }
                                }
                            }
                            res
                        }
                        VrPointerTarget::FloatingResizeHandle(_) => None,
                        VrPointerTarget::FloatingVideo {
                            win_id, widget_id, target,
                        } => match targeted.event {
                            VrPointerEvent::Move { x, y, .. } => {
                                let moved = last_video_uv
                                    .get(&win_id)
                                    .map(|&(lx, ly)| (x - lx).abs() > 0.0015 || (y - ly).abs() > 0.0015)
                                    .unwrap_or(true);
                                if moved {
                                    last_video_uv.insert(win_id, (x, y));
                                    Some(SkinUiCommand::WidgetEvent {
                                        widget_id,
                                        event: "surface_move".to_string(),
                                        target,
                                        value: Some(serde_json::json!({ "u": x, "v": y })),
                                    })
                                } else {
                                    None
                                }
                            }
                            VrPointerEvent::ButtonDown { x, y, button } => {
                                last_video_uv.insert(win_id, (x, y));
                                Some(SkinUiCommand::WidgetEvent {
                                    widget_id,
                                    event: "surface_click".to_string(),
                                    target,
                                    value: Some(serde_json::json!({ "u": x, "v": y, "button": button })),
                                })
                            }
                            VrPointerEvent::ButtonUp { x, y, button } => {
                                Some(SkinUiCommand::WidgetEvent {
                                    widget_id,
                                    event: "surface_up".to_string(),
                                    target,
                                    value: Some(serde_json::json!({ "u": x, "v": y, "button": button })),
                                })
                            }
                            VrPointerEvent::Scroll { x, y, dy } => {
                                Some(SkinUiCommand::WidgetEvent {
                                    widget_id,
                                    event: "surface_scroll".to_string(),
                                    target,
                                    value: Some(serde_json::json!({ "u": x, "v": y, "dy": dy })),
                                })
                            }
                            _ => None,
                        },
                    };
                    if let Some(cmd) = cmd_opt {
                        pending_cmds.push(cmd);
                    }
                }

                if !pending_cmds.is_empty() {
                    had_urgent_ui_event = true;
                }
                // A text field was pressed: give the keyboard the field's current text and
                // bring its window up if it is not open.
                let mut open_keyboard = false;
                for cmd in pending_cmds.iter_mut() {
                    if let SkinUiCommand::WidgetEvent { widget_id, event, value: Some(value), .. } = cmd {
                        if widget_id == crate::skin::renderer::TEXT_INPUT_APP && event == "text_target" {
                            let key = value.get("value_key").and_then(|k| k.as_str()).unwrap_or("").to_string();
                            let text = store
                                .get_value(&key)
                                .and_then(|v| v.as_str().map(str::to_string))
                                .unwrap_or_default();
                            value["text"] = serde_json::Value::String(text);
                            let win_key = format!("widget_{}", crate::skin::renderer::TEXT_INPUT_APP);
                            open_keyboard |= !floating_renderers.contains_key(&win_key);
                        }
                    }
                }
                if open_keyboard {
                    pending_cmds.insert(0, SkinUiCommand::ToggleWidgetFloat(crate::skin::renderer::TEXT_INPUT_APP.to_string()));
                }
                for cmd in pending_cmds {
                    match cmd {
                        SkinUiCommand::OpenWindow(win_id) => {
                            open_floating(&win_id, &renderer, &mut backend, &mut floating_renderers, &store);
                        }
                        SkinUiCommand::CloseWindow(win_id) => {
                            floating_renderers.remove(&win_id);
                            floating_video_sources.remove(&win_id);
                            floating_hidden.remove(&win_id);
                            let host_meta = floating_host_meta.remove(&win_id);
                            backend.close_floating_window(&win_id);
                            if let Some((host_w, logical_target, payload)) = host_meta {
                                let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                    widget_id: host_w,
                                    event: "slot_closed".to_string(),
                                    target: logical_target,
                                    value: payload,
                                });
                            } else if let Some(rest) = win_id.strip_prefix("widget_") {
                                if let Some((wid, inst)) = rest.rsplit_once('_') {
                                    if inst.chars().all(|c| c.is_ascii_digit()) {
                                        let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                            widget_id: wid.to_string(),
                                            event: "slot_closed".to_string(),
                                            target: format!("slot_{inst}"),
                                            value: None,
                                        });
                                    } else {
                                        let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                            widget_id: rest.to_string(),
                                            event: "slot_closed".to_string(),
                                            target: "main".to_string(),
                                            value: None,
                                        });
                                    }
                                } else {
                                    let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                        widget_id: rest.to_string(),
                                        event: "slot_closed".to_string(),
                                        target: "main".to_string(),
                                        value: None,
                                    });
                                }
                            }
                        }
                        SkinUiCommand::ToggleWindow(win_id) => {
                            if floating_renderers.contains_key(&win_id) {
                                floating_renderers.remove(&win_id);
                                backend.close_floating_window(&win_id);
                            } else {
                                open_floating(&win_id, &renderer, &mut backend, &mut floating_renderers, &store);
                            }
                        }
                        SkinUiCommand::WindowCurve(win_id) => {
                            if let Some(next_c) = backend.cycle_floating_curvature(&win_id) {
                                let pct = (next_c * 100.0).round() as i32;
                                store.set(
                                    "_win",
                                    &format!("{win_id}.curve_label"),
                                    serde_json::Value::String(format!("⌒ {pct}%")),
                                );
                                store.set(
                                    "_win",
                                    &format!("{win_id}.curved"),
                                    serde_json::Value::Bool(next_c > 0.01),
                                );
                            }
                        }
                        SkinUiCommand::WindowLock(win_id) => {
                            if let Some(locked) = backend.toggle_floating_lock(&win_id) {
                                store.set(
                                    "_win",
                                    &format!("{win_id}.locked"),
                                    serde_json::Value::Bool(locked),
                                );
                            }
                        }
                        SkinUiCommand::ToggleWidgetFloat(widget_id) => {
                            if last_float_toggle
                                .get(&widget_id)
                                .is_some_and(|t| now.duration_since(*t) < FLOAT_TOGGLE_MIN_INTERVAL)
                            {
                                continue;
                            }
                            last_float_toggle.insert(widget_id.clone(), now);
                            let w_manifest_opt = widget_manifests
                                .lock()
                                .ok()
                                .and_then(|m| m.get(&widget_id).cloned());
                            if let Some(w_manifest) = w_manifest_opt.as_ref() {
                                if is_multi_instance_floating(w_manifest) {
                                    let prefix = format!("widget_{widget_id}_");
                                    let existing: Vec<String> = floating_renderers
                                        .keys()
                                        .filter(|k| k.starts_with(&prefix))
                                        .cloned()
                                        .collect();

                                    if existing.is_empty() {
                                        // None open yet -> spawn instance #1.
                                        let (win_key, win_def) = build_widget_floating_window(
                                            w_manifest,
                                            &renderer.manifest().floating_frame,
                                            Some(1),
                                        );
                                        if let Some(vs) = win_def.video_source.clone() {
                                            floating_video_sources.insert(win_key.clone(), vs);
                                        }
                                        open_floating_def(
                                            &win_key,
                                            &win_def,
                                            &renderer,
                                            &mut backend,
                                            &mut floating_renderers,
                                            &store,
                                        );
                                        let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                            widget_id: widget_id.clone(),
                                            event: "slot_opened".to_string(),
                                            target: "slot_1".to_string(),
                                            value: None,
                                        });
                                    } else {
                                        // Toggle visibility of all existing instances (suspend rendering & capture when hidden).
                                        let any_visible =
                                            existing.iter().any(|k| !floating_hidden.contains(k));
                                        for win_key in existing {
                                            let inst = win_key.rsplit('_').next().unwrap_or("1");
                                            if any_visible {
                                                floating_hidden.insert(win_key.clone());
                                                backend.set_floating_hidden(&win_key, true);
                                                let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                                    widget_id: widget_id.clone(),
                                                    event: "slot_hidden".to_string(),
                                                    target: format!("slot_{inst}"),
                                                    value: None,
                                                });
                                            } else {
                                                floating_hidden.remove(&win_key);
                                                backend.set_floating_hidden(&win_key, false);
                                                if let Some(fr) = floating_renderers.get_mut(&win_key) {
                                                    fr.mark_dirty();
                                                }
                                                let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                                    widget_id: widget_id.clone(),
                                                    event: "slot_shown".to_string(),
                                                    target: format!("slot_{inst}"),
                                                    value: None,
                                                });
                                            }
                                        }
                                    }
                                } else {
                                    let win_key = format!("widget_{widget_id}");
                                    if floating_renderers.contains_key(&win_key) {
                                        floating_renderers.remove(&win_key);
                                        floating_video_sources.remove(&win_key);
                                        floating_hidden.remove(&win_key);
                                        let host_meta = floating_host_meta.remove(&win_key);
                                        backend.close_floating_window(&win_key);
                                        if let Some((host_w, logical_target, payload)) = host_meta {
                                            let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                                widget_id: host_w,
                                                event: "slot_closed".to_string(),
                                                target: logical_target,
                                                value: payload,
                                            });
                                        } else {
                                            let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                                widget_id: widget_id.clone(),
                                                event: "slot_hidden".to_string(),
                                                target: "main".to_string(),
                                                value: None,
                                            });
                                        }
                                    } else {
                                        let (built_key, win_def) = build_widget_floating_window(
                                            w_manifest,
                                            &renderer.manifest().floating_frame,
                                            None,
                                        );
                                        if let Some(vs) = win_def.video_source.clone() {
                                            floating_video_sources.insert(built_key.clone(), vs);
                                        }
                                        let host_w = win_def.host_widget.clone();
                                        let host_p = win_def.host_payload.clone();
                                        open_floating_def(
                                            &built_key,
                                            &win_def,
                                            &renderer,
                                            &mut backend,
                                            &mut floating_renderers,
                                            &store,
                                        );
                                        if let Some(hw) = host_w {
                                            floating_host_meta.insert(
                                                built_key.clone(),
                                                (hw.clone(), widget_id.clone(), host_p.clone()),
                                            );
                                            let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                                widget_id: hw,
                                                event: "slot_shown".to_string(),
                                                target: widget_id.clone(),
                                                value: host_p,
                                            });
                                        } else {
                                            let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                                widget_id: widget_id.clone(),
                                                event: "slot_shown".to_string(),
                                                target: "main".to_string(),
                                                value: None,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        SkinUiCommand::OpenWidgetFloatNew(widget_id) => {
                            let w_manifest_opt = widget_manifests
                                .lock()
                                .ok()
                                .and_then(|m| m.get(&widget_id).cloned());
                            if let Some(w_manifest) = w_manifest_opt.as_ref() {
                                if let Some(slot_num) = (1u32..=4).find(|n| {
                                    !floating_renderers
                                        .contains_key(&format!("widget_{widget_id}_{n}"))
                                }) {
                                    let (win_key, win_def) = build_widget_floating_window(
                                        w_manifest,
                                        &renderer.manifest().floating_frame,
                                        Some(slot_num),
                                    );
                                    if let Some(vs) = win_def.video_source.clone() {
                                        floating_video_sources.insert(win_key.clone(), vs);
                                    }
                                    open_floating_def(
                                        &win_key,
                                        &win_def,
                                        &renderer,
                                        &mut backend,
                                        &mut floating_renderers,
                                        &store,
                                    );
                                    let _ = ui_cmd_tx.send(SkinUiCommand::WidgetEvent {
                                        widget_id: widget_id.clone(),
                                        event: "slot_opened".to_string(),
                                        target: format!("slot_{slot_num}"),
                                        value: None,
                                    });
                                }
                            }
                        }
                        SkinUiCommand::ThemeChanged(ref theme) => {
                            // The button may sit in a floating window: the main panel and
                            // every other window follow, whichever panel it was pressed on.
                            renderer.set_theme(theme);
                            for fr in floating_renderers.values_mut() {
                                fr.set_theme(theme);
                            }
                            let _ = ui_cmd_tx.send(cmd);
                        }
                        other => {
                            let _ = ui_cmd_tx.send(other);
                        }
                    }
                }

                // Built-in core providers: update `time.*` and `vr.*` in the shared State Store.
                if now.duration_since(last_telemetry_push) >= Duration::from_secs(1) {
                    last_telemetry_push = now;
                    let local_now = Local::now();
                    let mut time_map = Map::new();
                    time_map.insert("hhmm".into(), Value::String(local_now.format("%H:%M").to_string()));
                    time_map.insert("seconds".into(), Value::String(local_now.format(":%S").to_string()));
                    // Separate parts, for stacked or split clock layouts.
                    time_map.insert("hh".into(), Value::String(local_now.format("%H").to_string()));
                    time_map.insert("mm".into(), Value::String(local_now.format("%M").to_string()));
                    time_map.insert("ss".into(), Value::String(local_now.format("%S").to_string()));
                    time_map.insert("h12".into(), Value::String(local_now.format("%-I").to_string()));
                    time_map.insert("ampm".into(), Value::String(local_now.format("%p").to_string()));
                    // `time.date`: the user's format, unless the theme fixes one and is allowed to.
                    let user_format = store
                        .get_value("settings.date_format")
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_else(|| "en".to_string());
                    let theme_allowed = store
                        .get_value("settings.theme_date_format")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    let today = local_now.date_naive();
                    let date_format = match renderer.theme_date_format() {
                        Some(fixed) if theme_allowed => fixed.to_string(),
                        _ => user_format.clone(),
                    };
                    time_map.insert(
                        "date".into(),
                        Value::String(crate::datefmt::format_date(&date_format, today)),
                    );
                    // Always available, whatever the theme says.
                    time_map.insert(
                        "date_user".into(),
                        Value::String(crate::datefmt::format_date(&user_format, today)),
                    );
                    store.set_many("time", time_map);

                    let elapsed = session_start.elapsed().as_secs();
                    let eh = elapsed / 3600;
                    let em = (elapsed % 3600) / 60;
                    let es = elapsed % 60;

                    let fmt_bat = |opt: Option<u8>, chg: bool| match opt {
                        Some(p) if chg => format!("{p}%+"),
                        Some(p) => format!("{p}%"),
                        None => "--".to_string(),
                    };

                    let mut vr_map = Map::new();
                    vr_map.insert("elapsed".into(), Value::String(format!("{eh:02}:{em:02}:{es:02}")));
                    vr_map.insert(
                        "hmd_battery".into(),
                        Value::String(fmt_bat(tick.hmd_battery.percent, tick.hmd_battery.charging)),
                    );
                    vr_map.insert(
                        "hmd_battery_num".into(),
                        Value::from(tick.hmd_battery.percent.unwrap_or(0)),
                    );
                    vr_map.insert(
                        "left_battery".into(),
                        Value::String(fmt_bat(tick.left_battery.percent, tick.left_battery.charging)),
                    );
                    vr_map.insert(
                        "left_battery_num".into(),
                        Value::from(tick.left_battery.percent.unwrap_or(0)),
                    );
                    vr_map.insert(
                        "right_battery".into(),
                        Value::String(fmt_bat(tick.right_battery.percent, tick.right_battery.charging)),
                    );
                    vr_map.insert(
                        "right_battery_num".into(),
                        Value::from(tick.right_battery.percent.unwrap_or(0)),
                    );
                    store.set_many("vr", vr_map);
                }

                // Advance 90Hz fade-in, height easing, and hover animations for wrist + floating windows.
                let backdrop_opacity = backend.backdrop_opacity();
                renderer.set_backdrop_opacity(backdrop_opacity);
                if !tick.gaze.low_power {
                    renderer.tick_animations(dt);
                }
                for (win_id, fr) in floating_renderers.iter_mut() {
                    fr.set_backdrop_opacity(backdrop_opacity);
                    if !floating_hidden.contains(win_id) {
                        fr.tick_animations(dt);
                    }
                }

                // Re-render and upload wrist overlay & floating windows only when changed.
                // Under heavy VR GPU load (e.g. VRChat at 97%+ GPU), SetOverlayTexture can block for 10-25ms;
                // pace non-urgent hover repaints to 20-30Hz while keeping clicks/state changes immediate so
                // pointer raycast and interaction stay 60-90 FPS responsive.
                let t_rend = Instant::now();
                let use_gpu_ui = backend.supports_gpu_ui();
                let ui_min_interval_ms = if ui_upload_ema_ms >= 12.0 {
                    50
                } else if ui_upload_ema_ms >= 4.0 {
                    33
                } else {
                    0
                };
                let allow_ui_upload = !uploaded_first_frame
                    || had_urgent_ui_event
                    || ui_min_interval_ms == 0
                    || now.duration_since(last_ui_upload) >= Duration::from_millis(ui_min_interval_ms);
                let mut did_ui_upload = false;
                if allow_ui_upload
                    && renderer.needs_render(&store)
                    && (!tick.gaze.low_power || !uploaded_first_frame)
                {
                    did_ui_upload = true;
                    let (w, h, content_h, res) = if use_gpu_ui {
                        let (w, h, cmds, content_h) = renderer.render_gpu_commands(&store);
                        backend.set_content_height(content_h);
                        let res = backend.submit_gpu_ui_commands(w, h, cmds);
                        (w, h, content_h, res)
                    } else {
                        let (w, h, pixels, content_h) = renderer.render(&store);
                        backend.set_content_height(content_h);
                        let res = backend.submit_rgba_frame(w, h, pixels);
                        (w, h, content_h, res)
                    };
                    match res {
                        Ok(()) => {
                            if !uploaded_first_frame {
                                uploaded_first_frame = true;
                                info!(
                                    width = w,
                                    height = h,
                                    content_height = content_h,
                                    gpu_ui = use_gpu_ui,
                                    "uploaded initial declarative skin frame to SteamVR overlay"
                                );
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, "failed to upload skin frame to SteamVR");
                        }
                    }
                }

                // Re-render and upload any visible 3D floating windows (hidden windows do zero work).
                if allow_ui_upload {
                    for (win_id, fr) in floating_renderers.iter_mut() {
                        if floating_hidden.contains(win_id) {
                            continue;
                        }
                        if fr.needs_render(&store) {
                            did_ui_upload = true;
                            let res = if use_gpu_ui {
                                let (w, h, cmds, content_h) = fr.render_gpu_commands(&store);
                                backend.set_floating_content_height(win_id, content_h);
                                backend.submit_floating_gpu_ui_commands(win_id, w, h, cmds)
                            } else {
                                let (w, h, pixels, content_h) = fr.render(&store);
                                backend.set_floating_content_height(win_id, content_h);
                                backend.submit_floating_rgba(win_id, w, h, pixels)
                            };
                            if let Err(err) = res {
                                warn!(window = %win_id, error = %err, "failed to upload floating window frame");
                            }
                        }
                    }
                }

                let rend_ms = t_rend.elapsed().as_secs_f32() * 1000.0;
                acc_render_ms += rend_ms;
                if did_ui_upload {
                    last_ui_upload = now;
                    ui_upload_ema_ms = ui_upload_ema_ms * 0.6 + rend_ms * 0.4;
                }

                // Refresh zero-copy GPU shared-texture video overlays with adaptive GPU-load pacing
                // (60Hz normally; 30Hz/20Hz when GPU is saturated so pointer tracking never stalls).
                let t_vid = Instant::now();
                let video_min_interval_ms = if video_sync_ema_ms >= 12.0 {
                    50
                } else if video_sync_ema_ms >= 4.0 {
                    33
                } else {
                    16
                };
                let mut did_video_sync = false;
                if !floating_video_sources.is_empty()
                    && now.duration_since(last_video_sync) >= Duration::from_millis(video_min_interval_ms)
                {
                    for (win_id, vs) in &floating_video_sources {
                        if floating_hidden.contains(win_id) {
                            continue;
                        }
                        let handle = store
                            .get_value(&vs.handle_key)
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let w = store
                            .get_value(&vs.width_key)
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as u32;
                        let h = store
                            .get_value(&vs.height_key)
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as u32;
                        if handle != 0 && w > 0 && h > 0 {
                            did_video_sync = true;
                            backend.sync_floating_gpu_video(win_id, handle, w, h, &vs.widget_id, &vs.target);
                        } else {
                            backend.clear_floating_gpu_video(win_id);
                        }
                    }
                }
                let vid_ms = t_vid.elapsed().as_secs_f32() * 1000.0;
                acc_video_ms += vid_ms;
                if did_video_sync {
                    last_video_sync = now;
                    video_sync_ema_ms = video_sync_ema_ms * 0.6 + vid_ms * 0.4;
                }

                // Sync directly to SteamVR's 90/120Hz frame cadence (11ms cap avoids 33ms/30fps stalls).
                // Update HUD notification settings live when toggled from CORE settings.
                if notif_cfg_rx.has_changed().unwrap_or(false) {
                    notif_cfg = notif_cfg_rx.borrow_and_update().clone();
                    backend.set_hud_notification_position(&notif_cfg.position);
                    if !notif_cfg.enabled {
                        active_toasts.clear();
                        pending_toasts.clear();
                        backend.set_hud_notification_alpha(0.0);
                    } else if !active_toasts.is_empty() {
                        hud_toasts_dirty = true;
                    }
                }

                // Drain newly arrived notifications into the HUD toast queue.
                while let Ok(n) = hud_notif_rx.try_recv() {
                    if notif_cfg.enabled {
                        if pending_toasts.len() >= 12 {
                            pending_toasts.pop_front();
                        }
                        pending_toasts.push_back(n);
                    }
                }

                // Expire finished HUD toasts and promote queued ones (up to 3 simultaneous cards).
                let before_len = active_toasts.len();
                active_toasts.retain(|t| now < t.expires_at);
                if active_toasts.len() != before_len {
                    hud_toasts_dirty = true;
                }
                while active_toasts.len() < 3 {
                    let Some(next) = pending_toasts.pop_front() else {
                        break;
                    };
                    let dur_ms = if next.timeout_ms >= 500 {
                        next.timeout_ms
                    } else {
                        (notif_cfg.duration_sec.clamp(1.5, 15.0) * 1000.0) as u64
                    };
                    active_toasts.insert(
                        0,
                        ActiveHudToast {
                            title: next.title,
                            content: next.content,
                            source: next.source,
                            created_at: now,
                            expires_at: now + Duration::from_millis(dur_ms),
                        },
                    );
                    hud_toasts_dirty = true;
                }

                // The pop-up is drawn only when it changes. SteamVR copies the texture when it is
                // handed over, which can be before the GPU has finished drawing into it, and then
                // keeps showing the previous pop-up's picture. Hand the finished picture over
                // again on the next few frames so the new one always arrives.
                let resubmit = !hud_toasts_dirty && hud_toast_resubmit > 0;
                if resubmit {
                    hud_toast_resubmit -= 1;
                }
                if hud_toasts_dirty || resubmit {
                    if hud_toasts_dirty {
                        hud_toast_resubmit = 3;
                    }
                    hud_toasts_dirty = false;
                    if !active_toasts.is_empty() {
                        let cmds = build_hud_toast_commands(&active_toasts, &notif_cfg.position);
                        if let Err(err) = backend.submit_hud_notification_frame(
                            HUD_TOAST_CANVAS_W,
                            HUD_TOAST_CANVAS_H,
                            &cmds,
                            &notif_cfg.position,
                        ) {
                            warn!(error = %err, "failed to upload HUD notification toast frame");
                        }
                    }
                }

                if active_toasts.is_empty() {
                    backend.set_hud_notification_alpha(0.0);
                } else {
                    // Smooth fade-in (180ms) and fade-out (320ms) via cheap SetOverlayAlpha.
                    let mut max_alpha = 0.0f32;
                    for t in &active_toasts {
                        let age = now.duration_since(t.created_at).as_secs_f32();
                        let rem = t.expires_at.saturating_duration_since(now).as_secs_f32();
                        let fade_in = (age / 0.18).clamp(0.0, 1.0);
                        let fade_out = (rem / 0.32).clamp(0.0, 1.0);
                        max_alpha = max_alpha.max(fade_in.min(fade_out));
                    }
                    backend.set_hud_notification_alpha(max_alpha * 0.96);
                }

                let t_wait = Instant::now();
                if tick.gaze.low_power && !backend.has_floating_windows() && active_toasts.is_empty() {
                    std::thread::sleep(Duration::from_millis(50));
                } else {
                    backend.wait_frame_sync(11);
                }
                acc_wait_ms += t_wait.elapsed().as_secs_f32() * 1000.0;

                fps_frame_count += 1;
                if fps_window_start.elapsed() >= Duration::from_secs(5) {
                    let secs = fps_window_start.elapsed().as_secs_f32().max(0.001);
                    let n = fps_frame_count.max(1) as f32;
                    let measured_fps = n / secs;
                    info!(
                        fps = format!("{measured_fps:.1}"),
                        tick_ms = format!("{:.2}", acc_tick_ms / n),
                        render_ms = format!("{:.2}", acc_render_ms / n),
                        video_ms = format!("{:.2}", acc_video_ms / n),
                        wait_ms = format!("{:.2}", acc_wait_ms / n),
                        floats = floating_renderers.len(),
                        "VR loop cadence"
                    );
                    fps_frame_count = 0;
                    acc_tick_ms = 0.0;
                    acc_render_ms = 0.0;
                    acc_video_ms = 0.0;
                    acc_wait_ms = 0.0;
                    fps_window_start = Instant::now();
                }
            }

            info!("SteamVR runtime thread exited");
        })
        .expect("failed to spawn wristrig-vr thread");

    VrRuntimeHandle {
        stop_flag,
        join_handle: Some(join_handle),
    }
}

/// The event that tells an app one of its windows was closed: to the host app of a
/// zero-process window (a PWA), or to the app a `widget_<id>[_<n>]` window belongs to.
/// Theme windows such as the settings have no app to tell.
fn slot_closed_event(
    win_id: &str,
    host_meta: Option<(String, String, Option<serde_json::Value>)>,
) -> Option<SkinUiCommand> {
    let (widget_id, target, value) = match host_meta {
        Some(meta) => meta,
        None => {
            let rest = win_id.strip_prefix("widget_")?;
            match rest.rsplit_once('_') {
                Some((wid, inst)) if inst.chars().all(|c| c.is_ascii_digit()) => {
                    (wid.to_string(), format!("slot_{inst}"), None)
                }
                _ => (rest.to_string(), "main".to_string(), None),
            }
        }
    };
    Some(SkinUiCommand::WidgetEvent { widget_id, event: "slot_closed".to_string(), target, value })
}

#[cfg(test)]
mod slot_closed_tests {
    use super::*;

    fn parts(cmd: Option<SkinUiCommand>) -> Option<(String, String)> {
        match cmd? {
            SkinUiCommand::WidgetEvent { widget_id, event, target, .. } => {
                assert_eq!(event, "slot_closed");
                Some((widget_id, target))
            }
            _ => None,
        }
    }

    #[test]
    fn every_app_window_names_its_app_and_slot() {
        assert_eq!(parts(slot_closed_event("widget_desktop_2", None)), Some(("desktop".into(), "slot_2".into())));
        assert_eq!(parts(slot_closed_event("widget_keyboard", None)), Some(("keyboard".into(), "main".into())));
        assert_eq!(parts(slot_closed_event("widget_my_app", None)), Some(("my_app".into(), "main".into())));
        let host = Some(("desktop".to_string(), "pwa-x".to_string(), None));
        assert_eq!(parts(slot_closed_event("widget_pwa-x", host)), Some(("desktop".into(), "pwa-x".into())));
        assert_eq!(parts(slot_closed_event("settings", None)), None);
    }
}

fn open_floating(
    win_id: &str,
    main_renderer: &NativeSkinRenderer,
    backend: &mut OpenVrOverlayBackend,
    floating_renderers: &mut HashMap<String, NativeSkinRenderer>,
    store: &WidgetStateStore,
) {
    let manifest = main_renderer.manifest();
    let Some(win_def) = manifest.windows.get(win_id) else {
        warn!(window = %win_id, "floating window ID not defined in skin.json");
        return;
    };
    open_floating_def(win_id, win_def, main_renderer, backend, floating_renderers, store);
}

fn open_floating_def(
    win_id: &str,
    win_def: &FloatingWindowDef,
    main_renderer: &NativeSkinRenderer,
    backend: &mut OpenVrOverlayBackend,
    floating_renderers: &mut HashMap<String, NativeSkinRenderer>,
    store: &WidgetStateStore,
) {
    let manifest = main_renderer.manifest();
    match NativeSkinRenderer::for_floating_window(manifest, win_def, main_renderer.active_theme()) {
        Ok(mut fr) => {
            fr.set_widget_embeds(main_renderer.widget_embeds().clone());
            if let Some(dir) = main_renderer.theme_dir() {
                fr.set_theme_dir(dir.clone());
            }
            let anim = &manifest.animation;
            if let Err(err) = backend.open_floating_window(
                win_id,
                win_def.width_meters,
                win_def.distance_meters,
                win_def.curvature,
                win_def.canvas.width,
                win_def.canvas.height,
                &anim.window_open,
                anim.window_open_ms,
                anim.window_open_scale,
            ) {
                warn!(window = %win_id, error = %err, "failed to open 3D floating overlay");
                return;
            }
            backend.set_floating_close_anim(win_id, &anim.window_close, anim.window_close_ms);
            let pct = (win_def.curvature * 100.0).round() as i32;
            store.set(
                "_win",
                &format!("{win_id}.curve_label"),
                serde_json::Value::String(format!("⌒ {pct}%")),
            );
            store.set(
                "_win",
                &format!("{win_id}.curved"),
                serde_json::Value::Bool(win_def.curvature > 0.01),
            );
            store.set(
                "_win",
                &format!("{win_id}.locked"),
                serde_json::Value::Bool(false),
            );
            floating_renderers.insert(win_id.to_string(), fr);
        }
        Err(err) => warn!(window = %win_id, error = %err, "failed to build floating window renderer"),
    }
}

/// Minimum time between two accepted launcher taps on the same app.
const FLOAT_TOGGLE_MIN_INTERVAL: Duration = Duration::from_millis(350);

const HUD_TOAST_CANVAS_W: u32 = 560;
const HUD_TOAST_CANVAS_H: u32 = 264;

struct ActiveHudToast {
    title: String,
    content: String,
    source: String,
    created_at: Instant,
    expires_at: Instant,
}

fn truncate_hud_str(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

fn build_hud_toast_commands(toasts: &[ActiveHudToast], position: &str) -> Vec<UiDrawCmd> {
    let mut cmds = Vec::with_capacity(toasts.len() * 6);
    let card_w = (HUD_TOAST_CANVAS_W as f32) - 24.0;
    let card_h = 74.0;
    let gap = 10.0;
    let x = 12.0;
    let align_bottom = !position.eq_ignore_ascii_case("top");

    for (idx, t) in toasts.iter().take(3).enumerate() {
        let y = if align_bottom {
            (HUD_TOAST_CANVAS_H as f32) - 12.0 - card_h - (idx as f32) * (card_h + gap)
        } else {
            12.0 + (idx as f32) * (card_h + gap)
        };

        cmds.push(UiDrawCmd::SoftShadow {
            x,
            y,
            w: card_w,
            h: card_h,
            radius: 16.0,
            opacity: 0.45,
        });
        cmds.push(UiDrawCmd::RoundedCard {
            x,
            y,
            w: card_w,
            h: card_h,
            radius: 16.0,
            fill_rgba: [14, 20, 32, 232],
            stroke_rgba: [96, 165, 250, 155],
            stroke_width: 1.5,
            sheen: true,
        });
        // Left accent bar
        cmds.push(UiDrawCmd::RoundedCard {
            x: x + 10.0,
            y: y + 14.0,
            w: 4.0,
            h: card_h - 28.0,
            radius: 2.0,
            fill_rgba: [56, 189, 248, 255],
            stroke_rgba: [0, 0, 0, 0],
            stroke_width: 0.0,
            sheen: false,
        });
        // Bell icon
        cmds.push(UiDrawCmd::Icon {
            name: "bell".to_string(),
            x: x + 22.0,
            y: y + 23.0,
            size: 22.0,
            rgba: [56, 189, 248, 255],
        });
        // Title
        cmds.push(UiDrawCmd::Text {
            layout: None,
            text: truncate_hud_str(&t.title, 28),
            x: x + 54.0,
            y: y + 13.0,
            size: 16.0,
            mono: false,
            rgba: [248, 250, 252, 255],
        });
        // Source badge (top-right)
        let src = truncate_hud_str(&t.source, 14);
        let src_w = (src.chars().count() as f32) * 7.5;
        cmds.push(UiDrawCmd::Text {
            layout: None,
            text: src,
            x: (x + card_w - 16.0 - src_w).max(x + 320.0),
            y: y + 15.0,
            size: 11.5,
            mono: true,
            rgba: [125, 211, 252, 240],
        });
        // Body
        cmds.push(UiDrawCmd::Text {
            layout: None,
            text: truncate_hud_str(&t.content, 44),
            x: x + 54.0,
            y: y + 39.0,
            size: 13.5,
            mono: false,
            rgba: [203, 213, 225, 245],
        });
    }
    cmds
}

fn file_mtime(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}
