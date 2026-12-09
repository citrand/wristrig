//! WristRig application entrypoint.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod catalog;
mod compat;
mod config;
mod datefmt;
mod events;
mod i18n;
mod netbind;
mod safe_mode;
mod skin;
mod vr;
mod widgets;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde_json::{Map, Value};
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::actions::ActionDispatcher;
use crate::compat::notifications::NotificationCompatService;
use crate::config::{AppConfig, HudNotificationConfig, WristConfig, WristHand, WristPreset, resolve_app_root};
use crate::events::{AppEvent, NotificationEvent};
use crate::skin::SkinManager;
use crate::skin::renderer::SkinUiCommand;
use crate::vr::spawn_vr_runtime;
use crate::widgets::manager::{
    ManagedWidgetSupervisor, NOTIFICATION_DURATION_RANGE, OPACITY_PERCENT_RANGE,
};
use crate::widgets::poller::{apply_response_map, spawn_outbound_pollers};
use crate::widgets::protocol::{RuntimeDiscoveryFile, WidgetRouter, spawn_widget_servers};
use crate::widgets::store::WidgetStateStore;

#[tokio::main]
async fn main() -> Result<()> {
    // A second copy would fight the first over the overlay, the ports and the settings file.
    let _single_instance = match SingleInstance::acquire() {
        Some(lock) => lock,
        // Said out loud: WristRig has no window, so a start that does nothing looks broken.
        // The copy that is running may be one that never managed to show anything, so offer
        // to replace it instead of sending the person to Task Manager.
        None => {
            if !notice::ask(notice::ALREADY_RUNNING) {
                return Ok(());
            }
            notice::end_other_copies();
            match SingleInstance::acquire_named("WristRig.SingleInstance", 5_000) {
                Some(lock) => lock,
                None => {
                    notice::ask_ok(notice::COULD_NOT_END);
                    return Ok(());
                }
            }
        }
    };
    catalog::cleanup_previous_update_binary();

    let (mut config, mut safe_reason) = AppConfig::load_or_safe_mode();
    let cli_debug = std::env::args().any(|a| a == "--debug" || a == "--console");
    set_debug_console_enabled(config.debug_console || cli_debug);
    log_file::open(&config::user_data_dir());
    init_tracing();
    info!(version = env!("CARGO_PKG_VERSION"), "WristRig starting");

    info!(
        skin = %config.skin.active,
        theme = %config.skin.theme,
        hand = ?config.wrist.hand,
        preset = ?config.wrist.preset,
        actions = config.actions.len(),
        "WristRig initialized (Widget Host + declarative native renderer)"
    );

    let (event_tx, mut event_rx) = broadcast::channel::<AppEvent>(256);
    let (ui_cmd_tx, mut ui_cmd_rx) = mpsc::unbounded_channel::<SkinUiCommand>();
    let (wrist_override_tx, wrist_override_rx) = watch::channel::<Option<WristConfig>>(None);
    let (skin_override_tx, skin_override_rx) = watch::channel::<Option<String>>(None);
    let (autolaunch_cmd_tx, autolaunch_cmd_rx) = watch::channel::<Option<bool>>(None);

    // Optional external notification compatibility listeners (live-toggleable from VR Settings).
    let compat_service =
        NotificationCompatService::new(config.compat.notification_bridge.clone(), event_tx.clone());
    compat_service.spawn_if_enabled();

    let store = WidgetStateStore::new();
    let router = WidgetRouter::default();
    router.set_saved_settings(config.widgets.settings.clone());

    for act in &config.actions {
        store.set("action", &format!("{}.status", act.id), Value::String("READY".into()));
    }
    publish_settings_to_store(&store, &config);

    let app_root = resolve_app_root();
    let locales_root = app_root.join("locales");
    let themes_root = if app_root.join("themes").is_dir() {
        app_root.join("themes")
    } else {
        app_root.join("skins")
    };
    let skin_manager = SkinManager::new(&themes_root);
    // A missing or broken theme must not stop the app: fall back to the built-in one.
    let manifest = match skin_manager.load_manifest(&config.skin.active) {
        Ok(manifest) => manifest,
        Err(err) => {
            warn!(theme = %config.skin.active, error = %format!("{err:#}"), "theme could not be loaded, starting in safe mode");
            safe_reason.get_or_insert(safe_mode::Reason::Theme { id: config.skin.active.clone() });
            config.skin.active = safe_mode::THEME_ID.to_string();
            safe_mode::theme()
        }
    };
    if config.skin.active == safe_mode::THEME_ID {
        let reason = safe_reason.unwrap_or(safe_mode::Reason::StillActive);
        warn!(?reason, "running in safe mode");
        safe_mode::publish(&store, &crate::i18n::I18n::load(&locales_root, &config.language), &reason);
    }
    info!(
        id = %manifest.id,
        version = %manifest.version,
        width = manifest.canvas.width,
        height = manifest.canvas.height,
        "loaded declarative JSON theme manifest"
    );

    // Seed active theme snapshot so widgets receive `theme_changed` on connect.
    router.set_active_theme(build_theme_snapshot(&manifest, &config.skin.theme));

    // Start Widget Host IPC servers (WebSocket v1, HTTP POST/DELETE, optional UDP OSC receiver).
    spawn_widget_servers(
        config.widgets.clone(),
        store.clone(),
        router.clone(),
        event_tx.clone(),
    );
    let _runtime_file = RuntimeDiscoveryFile::write(&config.widgets);

    // Scan `apps/*/app.json` (with fallback to legacy `widgets/*/widget.json`), publish registry lists, and start enabled apps.
    let apps_root = if app_root.join("apps").is_dir() {
        app_root.join("apps")
    } else {
        app_root.join("widgets")
    };
    let mut supervisor_inner = ManagedWidgetSupervisor::new(
        apps_root,
        config.widgets.ws_port,
        config.widgets.http_port,
    );
    let mut all_actions = config.actions.clone();
    let discovered = supervisor_inner.scan_manifests();
    for act in &discovered.actions {
        store.set("action", &format!("{}.status", act.id), Value::String("READY".into()));
    }
    all_actions.extend(discovered.actions);

    let enabled_ids: Vec<String> = config
        .widgets
        .enabled
        .iter()
        .chain(config.widgets.managed.iter())
        .cloned()
        .collect();
    supervisor_inner.start_enabled(&enabled_ids, &store);
    sync_widget_registry(&store, &supervisor_inner, &config, &locales_root);
    let mut active_poll_ids: std::collections::HashSet<String> = discovered
        .poll_specs
        .iter()
        .map(|s| s.widget_id.clone())
        .collect();
    spawn_outbound_pollers(discovered.poll_specs, store.clone());

    let shared_config = Arc::new(Mutex::new(config.clone()));
    let shared_supervisor = Arc::new(Mutex::new(supervisor_inner));
    let dispatcher = ActionDispatcher::new(all_actions, event_tx.clone());
    let dispatcher_sync = dispatcher.clone();

    // Sync action feedback (plus immediate HTTP response mapping) & notifications into State Store.
    let (hud_notif_tx, hud_notif_rx) = mpsc::unbounded_channel::<NotificationEvent>();
    let (notif_cfg_tx, notif_cfg_rx) = watch::channel(config.notifications.clone());
    let store_sync = store.clone();
    let shared_manifests = Arc::new(Mutex::new(discovered.manifests));
    let manifests_sync = Arc::clone(&shared_manifests);
    let sup_sync = Arc::clone(&shared_supervisor);
    let cfg_sync = Arc::clone(&shared_config);
    let locales_sync = locales_root.clone();
    let mut action_response_maps = discovered.action_response_maps;
    tokio::spawn(async move {
        let mut notifications: Vec<Value> = Vec::new();
        while let Ok(ev) = event_rx.recv().await {
            match ev {
                AppEvent::ActionFeedback(fb) => {
                    store_sync.set(
                        "action",
                        &format!("{}.status", fb.action_id),
                        Value::String(fb.message),
                    );
                    if let Some(resp_json) = &fb.response_json {
                        if let Some((widget_id, map)) = action_response_maps.get(&fb.action_id) {
                            apply_response_map(&store_sync, widget_id, map, resp_json);
                        }
                    }
                }
                AppEvent::Notification(n) => {
                    notifications.insert(
                        0,
                        serde_json::json!({
                            "title": n.title,
                            "content": n.content,
                            "source": n.source,
                        }),
                    );
                    if notifications.len() > 20 {
                        notifications.pop();
                    }
                    store_sync.set("notifications", "count", Value::from(notifications.len()));
                    store_sync.set("notifications", "items", Value::Array(notifications.clone()));
                    let _ = hud_notif_tx.send(n);
                }
                AppEvent::RescanApps => {
                    if let (Ok(mut sup), Ok(cfg)) = (sup_sync.lock(), cfg_sync.lock()) {
                        let res = sup.scan_manifests();
                        if let Ok(mut m) = manifests_sync.lock() {
                            *m = sup.manifests_clone();
                        }
                        dispatcher_sync.register_actions(res.actions);
                        for (k, v) in res.action_response_maps {
                            action_response_maps.insert(k, v);
                        }
                        let new_polls: Vec<_> = res
                            .poll_specs
                            .into_iter()
                            .filter(|s| active_poll_ids.insert(s.widget_id.clone()))
                            .collect();
                        if !new_polls.is_empty() {
                            spawn_outbound_pollers(new_polls, store_sync.clone());
                        }
                        sync_widget_registry(&store_sync, &sup, &cfg, &locales_sync);
                        info!(count = res.manifests.len(), "rescanned apps directory live");
                    }
                }
                AppEvent::Telemetry(_) | AppEvent::SkinStateChanged(_) => {}
            }
        }
    });

    // Bridge declarative skin UI commands (actions, widget events, and `sys:*` settings commands).
    let router_cmd = router.clone();
    let cfg_cmd = Arc::clone(&shared_config);
    let sup_cmd = Arc::clone(&shared_supervisor);
    let store_cmd = store.clone();
    let skin_mgr_cmd = skin_manager.clone();
    let locales_cmd = locales_root.clone();
    let compat_cmd = compat_service.clone();
    let apps_root_cmd = if app_root.join("apps").is_dir() {
        app_root.join("apps")
    } else {
        app_root.join("widgets")
    };
    let themes_root_cmd = themes_root.clone();
    let event_tx_cmd = event_tx.clone();
    tokio::spawn(async move {
        while let Some(cmd) = ui_cmd_rx.recv().await {
            match cmd {
                SkinUiCommand::TriggerAction(id) => {
                    info!(action_id = %id, "skin triggered action");
                    if let Err(err) = dispatcher.trigger(&id) {
                        warn!(action_id = %id, error = %err, "failed to dispatch action");
                    }
                }
                SkinUiCommand::WidgetEvent {
                    widget_id,
                    event,
                    target,
                    value,
                } => {
                    if !router_cmd.send_ui_event_with_value(&widget_id, &event, &target, value) {
                        warn!(widget = %widget_id, target = %target, "widget not connected to receive UI event");
                    }
                }
                SkinUiCommand::SystemCommand(sys_cmd) => {
                    handle_system_command(
                        &sys_cmd,
                        &cfg_cmd,
                        &sup_cmd,
                        &skin_mgr_cmd,
                        &store_cmd,
                        &router_cmd,
                        &wrist_override_tx,
                        &skin_override_tx,
                        &notif_cfg_tx,
                        &autolaunch_cmd_tx,
                        &compat_cmd,
                        &locales_cmd,
                        &apps_root_cmd,
                        &themes_root_cmd,
                        &event_tx_cmd,
                    );
                }
                SkinUiCommand::StateChanged(state) => {
                    info!(state = %state, "skin state changed");
                }
                SkinUiCommand::ThemeChanged(theme) => {
                    info!(theme = %theme, "skin theme changed");
                    if let Ok(mut cfg) = cfg_cmd.lock() {
                        if let Ok(m) = skin_mgr_cmd.load_manifest(&cfg.skin.active) {
                            router_cmd.set_active_theme(build_theme_snapshot(&m, &theme));
                        }
                        // Keep the chosen colour for the next start.
                        if cfg.skin.theme != theme {
                            cfg.skin.theme = theme.clone();
                            if let Err(err) = cfg.save_user_config() {
                                warn!(error = %err, "failed to save the chosen colour");
                            }
                        }
                    }
                }
                SkinUiCommand::WristGrabbed(new_wrist) => {
                    if let Ok(mut cfg) = cfg_cmd.lock() {
                        cfg.wrist.position_offset = new_wrist.position_offset;
                        cfg.wrist.rotation_offset = new_wrist.rotation_offset;
                        cfg.wrist.head_position_offset = new_wrist.head_position_offset;
                        cfg.wrist.head_rotation_offset = new_wrist.head_rotation_offset;
                        cfg.wrist.world_position = new_wrist.world_position;
                        cfg.wrist.world_rotation = new_wrist.world_rotation;
                        cfg.wrist.width_meters = new_wrist.width_meters;
                        cfg.wrist.head_width_meters = new_wrist.head_width_meters;
                        cfg.wrist.world_width_meters = new_wrist.world_width_meters;
                        publish_settings_to_store(&store_cmd, &cfg);
                        if let Ok(sup) = sup_cmd.lock() {
                            sync_widget_registry(&store_cmd, &sup, &cfg, &locales_cmd);
                        }
                        if let Err(err) = cfg.save_user_config() {
                            warn!(error = %err, "failed to save wristrig.json after grip grab");
                        }
                    }
                }
                SkinUiCommand::OpenWindow(_)
                | SkinUiCommand::CloseWindow(_)
                | SkinUiCommand::ToggleWindow(_)
                | SkinUiCommand::ToggleWidgetFloat(_)
                | SkinUiCommand::OpenWidgetFloatNew(_)
                | SkinUiCommand::WindowCurve(_)
                | SkinUiCommand::WindowLock(_) => {}
            }
        }
    });

    // Initialize updater state & optionally check GitHub Releases once in the background.
    store.set("_updater", "current_version", Value::String(catalog::CURRENT_CORE_VERSION.to_string()));
    store.set("_updater", "status", Value::String(format!("v{}", catalog::CURRENT_CORE_VERSION)));
    store.set("_updater", "available", Value::Bool(false));
    store.set("_updater", "release_notes", Value::String(String::new()));
    if config.updates.check_on_startup {
        let repo = config.updates.core_repo.clone();
        let store_upd = store.clone();
        let ev_upd = event_tx.clone();
        tokio::spawn(async move {
            match catalog::check_core_update(&repo).await {
                Ok(info) => {
                    store_upd.set("_updater", "available", Value::Bool(info.available));
                    store_upd.set("_updater", "latest_version", Value::String(info.latest_version.clone()));
                    store_upd.set("_updater", "release_notes", Value::String(info.release_notes.clone()));
                    if let Some(dl) = &info.download_url {
                        store_upd.set("_updater", "download_url", Value::String(dl.clone()));
                    }
                    if info.available {
                        store_upd.set("_updater", "status", Value::String(format!("Update v{}", info.latest_version)));
                        let first_line = info
                            .release_notes
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("New version available in Settings > CATALOG")
                            .trim();
                        let _ = ev_upd.send(AppEvent::Notification(NotificationEvent {
                            title: format!("WristRig v{} Available", info.latest_version),
                            content: first_line.to_string(),
                            source: "Updater".to_string(),
                            timeout_ms: 6000,
                            opacity: None,
                            volume: None,
                            use_base64_icon: false,
                        }));
                    } else {
                        store_upd.set("_updater", "status", Value::String(format!("Up to date (v{})", info.current_version)));
                    }
                }
                Err(err) => {
                    tracing::debug!(error = %err, "startup core update check skipped");
                }
            }
        });
    }

    // Start unified SteamVR tracking + declarative native rendering thread.
    let actions_manifest_path = app_root.join("input").join("actions.json");
    let mut vr_runtime = spawn_vr_runtime(
        config.wrist.clone(),
        config.skin.clone(),
        manifest,
        themes_root,
        actions_manifest_path,
        Arc::clone(&shared_manifests),
        store.clone(),
        ui_cmd_tx,
        wrist_override_rx,
        skin_override_rx,
        hud_notif_rx,
        notif_cfg_rx,
        autolaunch_cmd_rx,
    );

    info!("WristRig is running. Look at your wrist in SteamVR! Press Ctrl+C to exit.");
    tokio::signal::ctrl_c().await?;
    info!("shutdown signal received, stopping WristRig");

    vr_runtime.stop();
    router.send_shutdown_all();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    if let Ok(mut sup) = shared_supervisor.lock() {
        sup.stop_all(Some(&store));
    }
    Ok(())
}

fn handle_system_command(
    cmd: &str,
    shared_config: &Arc<Mutex<AppConfig>>,
    shared_supervisor: &Arc<Mutex<ManagedWidgetSupervisor>>,
    skin_manager: &SkinManager,
    store: &WidgetStateStore,
    router: &WidgetRouter,
    wrist_override_tx: &watch::Sender<Option<WristConfig>>,
    skin_override_tx: &watch::Sender<Option<String>>,
    notif_cfg_tx: &watch::Sender<HudNotificationConfig>,
    autolaunch_cmd_tx: &watch::Sender<Option<bool>>,
    compat_service: &NotificationCompatService,
    locales_root: &std::path::Path,
    apps_root: &std::path::Path,
    themes_root: &std::path::Path,
    event_tx: &broadcast::Sender<AppEvent>,
) {
    let Ok(mut cfg) = shared_config.lock() else {
        return;
    };

    let mut wrist_changed = false;
    let mut widgets_changed = false;
    let mut skin_changed = false;
    let mut notif_changed = false;
    // A setting with no live consumer to notify: only saved and shown again.
    let mut misc_changed = false;

    if cmd == "refresh_settings" {
        if let Ok(sup) = shared_supervisor.lock() {
            sync_widget_registry(store, &sup, &cfg, locales_root);
        }
        return;
    } else if cmd == "toggle_xsoverlay_notif" {
        let currently_on =
            cfg.compat.notification_bridge.websocket_enabled || cfg.compat.notification_bridge.udp_enabled;
        let next = !currently_on;
        cfg.compat.notification_bridge.websocket_enabled = next;
        cfg.compat.notification_bridge.udp_enabled = next;
        compat_service.apply_config(cfg.compat.notification_bridge.clone());
        misc_changed = true;
        info!(enabled = next, "toggled XSOverlay-compatible notification bridge");
    } else if cmd == "toggle_steamvr_autolaunch" {
        let current = store
            .get_value("_sys.steamvr_autolaunch")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let _ = autolaunch_cmd_tx.send(Some(!current));
        return;
    } else if cmd == "toggle_debug_console" {
        cfg.debug_console = !cfg.debug_console;
        set_debug_console_enabled(cfg.debug_console);
        misc_changed = true;
        info!(enabled = cfg.debug_console, "toggled debug console logging");
    } else if let Some(choice) = cmd.strip_prefix("select_date_format:") {
        // The dropdown sends the sample it shows; anything else (the "auto" label) means auto.
        let id = crate::datefmt::FORMATS
            .iter()
            .find(|(id, sample)| choice == *sample || choice.eq_ignore_ascii_case(id))
            .map(|(id, _)| *id)
            .unwrap_or("auto");
        if cfg.date_format != id {
            cfg.date_format = id.to_string();
            misc_changed = true;
        }
    } else if cmd == "toggle_theme_date" {
        cfg.theme_date_format = !cfg.theme_date_format;
        misc_changed = true;
    } else if cmd == "toggle_update_check" {
        cfg.updates.check_on_startup = !cfg.updates.check_on_startup;
        misc_changed = true;
    } else if cmd == "restart_app" || cmd == "quit_app" {
        let restart = cmd == "restart_app";
        let st = store.clone();
        let sup_arc = Arc::clone(shared_supervisor);
        let rt = router.clone();
        tokio::spawn(async move {
            info!(restart, "executing user-requested WristRig power action");
            rt.send_shutdown_all();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if let Ok(mut sup) = sup_arc.lock() {
                sup.stop_all(Some(&st));
            }
            if restart {
                if let Ok(exe_path) = std::env::current_exe() {
                    let mut c = std::process::Command::new(&exe_path);
                    if let Some(dir) = exe_path.parent() {
                        c.current_dir(dir);
                    }
                    let _ = c.spawn();
                }
            }
            std::process::exit(0);
        });
        return;
    } else if cmd == "check_core_update" {
        let repo = cfg.updates.core_repo.clone();
        let st = store.clone();
        st.set("_updater", "status", Value::String("Checking...".into()));
        tokio::spawn(async move {
            match catalog::check_core_update(&repo).await {
                Ok(info) => {
                    st.set("_updater", "available", Value::Bool(info.available));
                    st.set("_updater", "latest_version", Value::String(info.latest_version.clone()));
                    st.set("_updater", "release_notes", Value::String(info.release_notes));
                    if let Some(dl) = info.download_url {
                        st.set("_updater", "download_url", Value::String(dl));
                    }
                    let msg = if info.available {
                        format!("Update v{}", info.latest_version)
                    } else {
                        format!("Up to date (v{})", info.current_version)
                    };
                    st.set("_updater", "status", Value::String(msg));
                }
                Err(err) => {
                    st.set("_updater", "status", Value::String("No release yet".into()));
                    warn!(error = %err, "manual core update check failed");
                }
            }
        });
        return;
    } else if cmd == "apply_core_update" {
        if let Some(url) = store
            .get_value("_updater.download_url")
            .and_then(|v| v.as_str().map(|s| s.to_string()))
        {
            let st = store.clone();
            let sup_arc = Arc::clone(shared_supervisor);
            let rt = router.clone();
            st.set("_updater", "status", Value::String("Updating...".into()));
            tokio::spawn(async move {
                match catalog::download_and_apply_core_update(&url).await {
                    Ok(exe_path) => {
                        // Gracefully shut down and terminate all managed child apps before relaunching
                        // so old desktop/keyboard processes never collide with the updated WristRig instance.
                        rt.send_shutdown_all();
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        if let Ok(mut sup) = sup_arc.lock() {
                            sup.stop_all(Some(&st));
                        }
                        let mut cmd = std::process::Command::new(&exe_path);
                        if let Some(dir) = exe_path.parent() {
                            cmd.current_dir(dir);
                        }
                        let _ = cmd.spawn();
                        std::process::exit(0);
                    }
                    Err(err) => {
                        st.set("_updater", "status", Value::String("Update failed".into()));
                        warn!(error = %err, "core update failed");
                    }
                }
            });
        }
        return;
    } else if cmd == "refresh_catalog" {
        let urls = cfg.updates.catalog_urls.clone();
        let st = store.clone();
        let installed_apps: std::collections::HashMap<String, String> = shared_supervisor
            .lock()
            .ok()
            .map(|sup| sup.installed_versions())
            .unwrap_or_default();
        let installed_themes: std::collections::HashMap<String, String> = skin_manager
            .list_skins()
            .into_iter()
            .filter_map(|id| {
                skin_manager
                    .load_manifest(&id)
                    .ok()
                    .map(|m| (id, m.version))
            })
            .collect();
        st.set("_registry", "catalog_status", Value::String("Loading...".into()));
        tokio::spawn(async move {
            let items = catalog::fetch_catalog(&urls, &installed_apps, &installed_themes).await;
            let count = items.len();
            if let Ok(val) = serde_json::to_value(&items) {
                st.set("_registry", "catalog", val);
            }
            st.set(
                "_registry",
                "catalog_status",
                Value::String(if count == 0 {
                    "No items (check catalog_urls)".into()
                } else {
                    format!("{count} items")
                }),
            );
        });
        return;
    } else if let Some(rest) = cmd.strip_prefix("install_catalog:") {
        let mut parts = rest.splitn(2, ':');
        if let (Some(kind), Some(id)) = (parts.next(), parts.next()) {
            let entry_opt = store
                .get_value("_registry.catalog")
                .and_then(|v| v.as_array().cloned())
                .and_then(|arr| {
                    arr.into_iter().find(|it| {
                        it.get("kind").and_then(Value::as_str) == Some(kind)
                            && it.get("id").and_then(Value::as_str) == Some(id)
                    })
                });
            if let Some(entry) = entry_opt {
                let zip_url = entry
                    .get("zip_url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let sha = entry
                    .get("sha256")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string());
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .to_string();
                let target_dir = if kind == "theme" {
                    themes_root.join(id)
                } else {
                    apps_root.join(id)
                };
                let st = store.clone();
                let ev = event_tx.clone();
                let kind_owned = kind.to_string();
                let id_owned = id.to_string();
                let sup_bg = Arc::clone(shared_supervisor);
                let cfg_bg = Arc::clone(shared_config);
                st.set("_registry", "catalog_status", Value::String(format!("Installing {name}...")));
                tokio::spawn(async move {
                    // An app that is running holds its executable open: stop it while its files are
                    // replaced. It is started again below, whether the install succeeds or not.
                    let was_running = kind_owned == "app"
                        && sup_bg
                            .lock()
                            .map(|mut sup| {
                                let running = sup.is_running(&id_owned);
                                if running {
                                    sup.apply_widget_toggle(&id_owned, false, &st);
                                }
                                running
                            })
                            .unwrap_or(false);
                    match catalog::install_zip_package(&zip_url, sha.as_deref(), &target_dir).await {
                        Ok(()) => {
                            if kind_owned == "app" {
                                // Immediately rescan, auto-enable, and start the newly installed app!
                                if let (Ok(mut sup), Ok(mut cfg)) = (sup_bg.lock(), cfg_bg.lock()) {
                                    let _ = sup.scan_manifests();
                                    if !cfg.widgets.is_enabled(&id_owned) {
                                        cfg.widgets.toggle_enabled(&id_owned);
                                        let _ = cfg.save_user_config();
                                    }
                                    sup.apply_widget_toggle(&id_owned, true, &st);
                                }
                            }
                            let _ = ev.send(AppEvent::RescanApps);
                            st.set("_registry", "catalog_status", Value::String(format!("Installed {name}")));
                            let _ = ev.send(AppEvent::Notification(NotificationEvent {
                                title: format!("Installed {name}"),
                                content: "Ready to use in WristRig.".to_string(),
                                source: "Catalog".to_string(),
                                timeout_ms: 4000,
                                opacity: None,
                                volume: None,
                                use_base64_icon: false,
                            }));
                        }
                        Err(err) => {
                            if was_running {
                                if let Ok(mut sup) = sup_bg.lock() {
                                    sup.apply_widget_toggle(&id_owned, true, &st);
                                }
                            }
                            st.set("_registry", "catalog_status", Value::String("Install failed".into()));
                            warn!(error = %err, "catalog package install failed");
                        }
                    }
                });
            }
        }
        return;
    } else if cmd == "cycle_language" {
        let langs = crate::i18n::I18n::list_available(locales_root);
        if langs.len() > 1 {
            let idx = langs
                .iter()
                .position(|l| l.eq_ignore_ascii_case(&cfg.language))
                .unwrap_or(0);
            let next = langs[(idx + 1) % langs.len()].clone();
            cfg.language = next.clone();
            skin_changed = true;
            info!(language = %next, "switched UI language via sys:cycle_language");
        }
    } else if let Some(lang) = cmd.strip_prefix("select_language:") {
        let langs = crate::i18n::I18n::list_available(locales_root);
        if langs.iter().any(|l| l.eq_ignore_ascii_case(lang)) {
            cfg.language = lang.to_string();
            skin_changed = true;
            info!(language = %lang, "selected UI language via sys:select_language");
        }
    } else if cmd == "cycle_theme" || cmd == "cycle_skin" {
        let skins = skin_manager.list_skins();
        if skins.len() > 1 {
            let idx = skins
                .iter()
                .position(|s| s == &cfg.skin.active)
                .unwrap_or(0);
            let next = skins[(idx + 1) % skins.len()].clone();
            cfg.skin.active = next.clone();
            let _ = skin_override_tx.send(Some(next.clone()));
            skin_changed = true;
            info!(theme = %next, "switched active theme via sys:cycle_theme");
        }
    } else if let Some(theme_id) = cmd.strip_prefix("select_theme:") {
        let skins = skin_manager.list_skins();
        if skins.iter().any(|s| s == theme_id) {
            cfg.skin.active = theme_id.to_string();
            let _ = skin_override_tx.send(Some(theme_id.to_string()));
            skin_changed = true;
            info!(theme = %theme_id, "selected active theme via sys:select_theme");
        }
    } else if let Some(widget_id) = cmd.strip_prefix("toggle_widget:") {
        let now_enabled = cfg.widgets.toggle_enabled(widget_id);
        if let Ok(mut sup) = shared_supervisor.lock() {
            sup.apply_widget_toggle(widget_id, now_enabled, store);
            sync_widget_registry(store, &sup, &cfg, locales_root);
        }
        widgets_changed = true;
        info!(widget = %widget_id, enabled = now_enabled, "toggled widget via skin settings");
    } else if let Some(widget_id) = cmd.strip_prefix("toggle_favorite:") {
        let now_fav = cfg.widgets.toggle_favorite(widget_id);
        widgets_changed = true;
        info!(widget = %widget_id, favorite = now_fav, "toggled widget favorite via skin settings");
    } else if let Some(rest) = cmd.strip_prefix("board_move:") {
        let mut parts = rest.splitn(3, ':');
        if let (Some(idx_s), Some(c_s), Some(r_s)) = (parts.next(), parts.next(), parts.next()) {
            if let (Ok(idx), Ok(c), Ok(r)) = (
                idx_s.parse::<usize>(),
                c_s.parse::<usize>(),
                r_s.parse::<usize>(),
            ) {
                ensure_default_home_board(&mut cfg.widgets);
                if let Some(item) = cfg.widgets.home_board.get_mut(idx) {
                    item.col = c;
                    item.row = r;
                    widgets_changed = true;
                }
            }
        }
    } else if let Some(rest) = cmd.strip_prefix("board_place:") {
        let parts: Vec<&str> = rest.splitn(5, ':').collect();
        if parts.len() >= 4 {
            if let (Ok(c), Ok(r)) = (parts[0].parse::<usize>(), parts[1].parse::<usize>()) {
                let kind = parts[2].to_string();
                let app_id = parts[3].to_string();
                let variant = parts.get(4).filter(|s| !s.is_empty()).map(|s| s.to_string());
                ensure_default_home_board(&mut cfg.widgets);
                let right_occupied = cfg
                    .widgets
                    .home_board
                    .iter()
                    .any(|b| b.row <= r && r < b.row + b.span_y && b.col <= c + 1 && c + 1 < b.col + b.span_x);
                let span_x = if kind == "embed" && c + 1 < 4 && !right_occupied { 2 } else { 1 };
                cfg.widgets.home_board.push(crate::config::HomeBoardItem {
                    col: c,
                    row: r,
                    span_x,
                    span_y: 1,
                    kind,
                    app_id,
                    variant,
                });
                widgets_changed = true;
            }
        }
    } else if let Some(rest) = cmd.strip_prefix("board_add:") {
        let mut parts = rest.splitn(2, ':');
        if let (Some(c_s), Some(r_s)) = (parts.next(), parts.next()) {
            if let (Ok(c), Ok(r)) = (c_s.parse::<usize>(), r_s.parse::<usize>()) {
                ensure_default_home_board(&mut cfg.widgets);
                let enabled = cfg.widgets.enabled.clone();
                let next_app = enabled
                    .iter()
                    .find(|id| !cfg.widgets.home_board.iter().any(|b| &b.app_id == *id))
                    .or_else(|| enabled.first())
                    .cloned()
                    .unwrap_or_else(|| "browser".to_string());
                cfg.widgets.home_board.push(crate::config::HomeBoardItem {
                    col: c,
                    row: r,
                    span_x: 1,
                    span_y: 1,
                    kind: "app".to_string(),
                    app_id: next_app,
                    variant: None,
                });
                widgets_changed = true;
            }
        }
    } else if let Some(idx_s) = cmd.strip_prefix("board_remove:") {
        if let Ok(idx) = idx_s.parse::<usize>() {
            ensure_default_home_board(&mut cfg.widgets);
            if idx < cfg.widgets.home_board.len() {
                cfg.widgets.home_board.remove(idx);
                widgets_changed = true;
            }
        }
    } else if let Some(rest) = cmd.strip_prefix("widget_setting_cycle:") {
        let mut parts = rest.splitn(2, ':');
        if let (Some(widget_id), Some(key)) = (parts.next(), parts.next()) {
            let new_val = shared_supervisor
                .lock()
                .ok()
                .and_then(|sup| sup.apply_widget_setting_cycle(widget_id, key, &mut cfg.widgets));
            if let Some(val) = new_val {
                store.set(widget_id, &format!("setting.{key}"), val.clone());
                router.update_saved_setting(widget_id, key, val.clone());
                router.send_ui_event_with_value(widget_id, "setting_changed", key, Some(val));
                widgets_changed = true;
                info!(widget = %widget_id, key = %key, "updated widget setting (cycle)");
            }
        }
    } else if let Some(rest) = cmd.strip_prefix("widget_setting_set:") {
        let mut parts = rest.splitn(3, ':');
        if let (Some(widget_id), Some(key), Some(val_str)) =
            (parts.next(), parts.next(), parts.next())
        {
            let new_val = shared_supervisor
                .lock()
                .ok()
                .and_then(|sup| sup.apply_widget_setting_set(widget_id, key, val_str, &mut cfg.widgets));
            if let Some(val) = new_val {
                store.set(widget_id, &format!("setting.{key}"), val.clone());
                router.update_saved_setting(widget_id, key, val.clone());
                router.send_ui_event_with_value(widget_id, "setting_changed", key, Some(val));
                widgets_changed = true;
                info!(widget = %widget_id, key = %key, value = %val_str, "updated widget setting (set)");
            }
        }
    } else if let Some(rest) = cmd.strip_prefix("widget_setting_step:") {
        let mut parts = rest.splitn(3, ':');
        if let (Some(widget_id), Some(key), Some(dir_str)) =
            (parts.next(), parts.next(), parts.next())
        {
            if let Ok(dir) = dir_str.parse::<f64>() {
                let new_val = shared_supervisor.lock().ok().and_then(|sup| {
                    sup.apply_widget_setting_step(widget_id, key, dir, &mut cfg.widgets)
                });
                if let Some(val) = new_val {
                    store.set(widget_id, &format!("setting.{key}"), val.clone());
                    router.update_saved_setting(widget_id, key, val.clone());
                    router.send_ui_event_with_value(widget_id, "setting_changed", key, Some(val));
                    widgets_changed = true;
                    info!(widget = %widget_id, key = %key, "updated widget setting (step)");
                }
            }
        }
    } else if cmd == "toggle_hand" {
        cfg.wrist.hand = match cfg.wrist.hand {
            WristHand::Left => WristHand::Right,
            WristHand::Right => WristHand::Head,
            WristHand::Head => WristHand::World,
            WristHand::World => WristHand::Left,
        };
        wrist_changed = true;
    } else if let Some(choice) = cmd.strip_prefix("select_hand:") {
        // The dropdown sends the label it shows, so accept the translated names as well as the ids.
        let i18n = crate::i18n::I18n::load(locales_root, &cfg.language);
        let picked = [
            (WristHand::Left, "left", "val.left", "LEFT"),
            (WristHand::Right, "right", "val.right", "RIGHT"),
            (WristHand::Head, "head", "val.head", "HEAD"),
            (WristHand::World, "world", "val.world", "WORLD"),
        ]
        .into_iter()
        .find(|(_, id, key, fallback)| {
            choice.eq_ignore_ascii_case(id) || choice == i18n.t(key, fallback)
        });
        if let Some((hand, id, _, _)) = picked {
            if cfg.wrist.hand != hand {
                cfg.wrist.hand = hand;
                wrist_changed = true;
                info!(mount = id, "selected panel mount via sys:select_hand");
            }
        }
    } else if cmd == "toggle_preset" {
        cfg.wrist.preset = match cfg.wrist.preset {
            WristPreset::BackOfWrist => WristPreset::InnerWrist,
            WristPreset::InnerWrist => WristPreset::BackOfWrist,
        };
        wrist_changed = true;
    } else if cmd == "toggle_hud_notif" {
        cfg.notifications.enabled = !cfg.notifications.enabled;
        notif_changed = true;
    } else if cmd == "cycle_notif_pos" {
        cfg.notifications.position = if cfg.notifications.position.eq_ignore_ascii_case("top") {
            "bottom".to_string()
        } else {
            "top".to_string()
        };
        notif_changed = true;
    } else if let Some(pos) = cmd.strip_prefix("select_notif_pos:") {
        if pos.eq_ignore_ascii_case("top") || pos.eq_ignore_ascii_case("bottom") {
            cfg.notifications.position = pos.to_lowercase();
            notif_changed = true;
        }
    } else if let Some(value) = cmd.strip_prefix("preview_wrist_opacity_percent:") {
        // Sent while the slider is dragged: show it, but leave saving to the release.
        if let Some(percent) = value.parse().ok().and_then(|v| OPACITY_PERCENT_RANGE.snap(v)) {
            cfg.wrist.opacity = (percent / 100.0) as f32;
            let _ = wrist_override_tx.send(Some(cfg.wrist.clone()));
            publish_settings_to_store(store, &cfg);
        }
    } else if let Some(value) = cmd.strip_prefix("set_wrist_opacity_percent:") {
        if let Some(percent) = value.parse().ok().and_then(|v| OPACITY_PERCENT_RANGE.snap(v)) {
            cfg.wrist.opacity = (percent / 100.0) as f32;
            wrist_changed = true;
        }
    } else if let Some(value) = cmd.strip_prefix("set_notif_sec:") {
        if let Some(seconds) = value.parse().ok().and_then(|v| NOTIFICATION_DURATION_RANGE.snap(v)) {
            cfg.notifications.duration_sec = seconds as f32;
            notif_changed = true;
        }
    } else if let Some(delta_str) = cmd.strip_prefix("step_notif_sec:") {
        if let Ok(delta) = delta_str.parse::<f32>() {
            cfg.notifications.duration_sec = (cfg.notifications.duration_sec + delta).clamp(
                NOTIFICATION_DURATION_RANGE.min as f32,
                NOTIFICATION_DURATION_RANGE.max as f32,
            );
            notif_changed = true;
        }
    } else if let Some(rest) = cmd.strip_prefix("wrist_nudge:") {
        let mut parts = rest.splitn(2, ':');
        if let (Some(axis), Some(delta_str)) = (parts.next(), parts.next()) {
            if let Ok(delta) = delta_str.parse::<f32>() {
                match axis {
                    "x" => cfg.wrist.position_offset[0] += delta,
                    "y" => cfg.wrist.position_offset[1] += delta,
                    "z" => cfg.wrist.position_offset[2] += delta,
                    "roll" => cfg.wrist.rotation_offset[2] += delta,
                    "width" => {
                        cfg.wrist.width_meters = (cfg.wrist.width_meters + delta).clamp(0.08, 0.30)
                    }
                    "opacity" => {
                        // Background only, so it may go all the way down to "no background".
                        let stepped = ((cfg.wrist.opacity + delta) * 10.0).round() / 10.0;
                        cfg.wrist.opacity = stepped.clamp(0.0, 1.0)
                    }
                    _ => {}
                }
                wrist_changed = true;
            }
        }
    }

    if wrist_changed {
        let _ = wrist_override_tx.send(Some(cfg.wrist.clone()));
    }
    if notif_changed {
        let _ = notif_cfg_tx.send(cfg.notifications.clone());
    }
    if skin_changed {
        if let Ok(m) = skin_manager.load_manifest(&cfg.skin.active) {
            router.set_active_theme(build_theme_snapshot(&m, &cfg.skin.theme));
        }
    }
    if wrist_changed || widgets_changed || skin_changed || notif_changed || misc_changed {
        publish_settings_to_store(store, &cfg);
        if let Ok(sup) = shared_supervisor.lock() {
            sync_widget_registry(store, &sup, &cfg, locales_root);
        }
        if let Err(err) = cfg.save_user_config() {
            warn!(error = %err, "failed to save wristrig.json");
        }
    }
}

fn build_theme_snapshot(manifest: &crate::skin::SkinManifest, color_name: &str) -> Value {
    let preset = manifest
        .themes
        .get(color_name)
        .or_else(|| manifest.themes.get(&manifest.default_theme))
        .or_else(|| manifest.themes.values().next());
    let accent = preset.map(|p| if p.accent.is_empty() { "#22d3ee" } else { p.accent.as_str() }).unwrap_or("#38bdf8");
    let st = &manifest.style;
    let mut snapshot = serde_json::json!({
        "theme": manifest.id,
        "theme_name": manifest.name,
        "color": color_name,
        "colors": {
            "bg": st.bg_color,
            "surface": st.surface_color,
            "button_bg": st.button_bg,
            "button_hover_bg": st.button_hover_bg,
            "accent": accent,
            "text": st.text_color,
            "muted": st.muted_color,
            "border": st.border_color,
            "success": st.success_color,
            "danger": st.danger_color,
        },
    });
    if let Some(preset) = preset.filter(|p| !p.palette.is_empty()) {
        snapshot["colors"].as_object_mut().unwrap()
            .extend(crate::skin::renderer::preset_color_overrides(st, preset));
    }
    snapshot
}

fn sync_widget_registry(
    store: &WidgetStateStore,
    supervisor: &ManagedWidgetSupervisor,
    cfg: &AppConfig,
    locales_root: &std::path::Path,
) {
    let i18n = crate::i18n::I18n::load(locales_root, &cfg.language);
    if let Ok(val) = serde_json::to_value(supervisor.registry_widgets(&cfg.widgets, &i18n.active_lang)) {
        store.set("_registry", "widgets", val);
    }
    if let Ok(val) = serde_json::to_value(supervisor.active_slot_items(&cfg.widgets, &i18n.active_lang)) {
        store.set("_registry", "widget_actions", val);
    }
    let available_languages = crate::i18n::I18n::list_available(locales_root);
    let themes_root = locales_root
        .parent()
        .map(|p| {
            let t = p.join("themes");
            if t.is_dir() { t } else { p.join("skins") }
        })
        .unwrap_or_else(|| std::path::PathBuf::from("themes"));
    let available_themes = crate::skin::SkinManager::new(themes_root).list_skins();
    let steamvr_autolaunch = store
        .get_value("_sys.steamvr_autolaunch")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if let Ok(val) = serde_json::to_value(supervisor.unified_settings(
        cfg,
        &i18n,
        &available_languages,
        &available_themes,
        steamvr_autolaunch,
    )) {
        store.set("_registry", "settings", val);
    }
    store.set("_registry", "settings_ui", crate::widgets::manager::settings_ui_labels(&i18n));
    let board = if cfg.widgets.home_board.is_empty() {
        default_home_board_items(&cfg.widgets)
    } else {
        cfg.widgets.home_board.clone()
    };
    if let Ok(val) = serde_json::to_value(&board) {
        store.set("_registry", "home_board", val);
    }
}

fn default_home_board_items(cfg: &crate::config::WidgetHostConfig) -> Vec<crate::config::HomeBoardItem> {
    let mut items = Vec::new();
    if cfg.is_enabled("media") {
        items.push(crate::config::HomeBoardItem {
            col: 0, row: 0, span_x: 2, span_y: 1,
            kind: "embed".into(), app_id: "media".into(), variant: None,
        });
    }
    if cfg.is_enabled("obs") {
        items.push(crate::config::HomeBoardItem {
            col: 2, row: 0, span_x: 2, span_y: 1,
            kind: "embed".into(), app_id: "obs".into(), variant: None,
        });
    }
    let shortcuts = ["browser", "desktop", "keyboard", "trueframe"];
    let mut col = 0usize;
    for id in shortcuts {
        if cfg.is_enabled(id) && col < 4 {
            items.push(crate::config::HomeBoardItem {
                col, row: 1, span_x: 1, span_y: 1,
                kind: "app".into(), app_id: id.into(), variant: None,
            });
            col += 1;
        }
    }
    items
}

fn ensure_default_home_board(cfg: &mut crate::config::WidgetHostConfig) {
    if cfg.home_board.is_empty() {
        cfg.home_board = default_home_board_items(cfg);
    }
}

fn publish_settings_to_store(store: &WidgetStateStore, cfg: &AppConfig) {
    let mut map = Map::new();
    map.insert(
        "hand".into(),
        Value::String(match cfg.wrist.hand {
            WristHand::Left => "LEFT".into(),
            WristHand::Right => "RIGHT".into(),
            WristHand::Head => "HEAD".into(),
            WristHand::World => "WORLD".into(),
        }),
    );
    map.insert(
        "preset".into(),
        Value::String(match cfg.wrist.preset {
            WristPreset::BackOfWrist => "BACK".into(),
            WristPreset::InnerWrist => "INNER".into(),
        }),
    );
    map.insert(
        "pos".into(),
        Value::String(format!(
            "X:{:+.2} Y:{:+.2} R:{:+.0}°",
            cfg.wrist.position_offset[0],
            cfg.wrist.position_offset[1],
            cfg.wrist.rotation_offset[2]
        )),
    );
    map.insert(
        "width_cm".into(),
        Value::String(format!("{:.1}cm", cfg.wrist.mount_width() * 100.0)),
    );
    let language = crate::i18n::resolve_language(&cfg.language);
    map.insert(
        "date_format".into(),
        Value::String(crate::datefmt::resolve_setting(&cfg.date_format, &language).to_string()),
    );
    map.insert("theme_date_format".into(), Value::Bool(cfg.theme_date_format));
    map.insert("theme".into(), Value::String(cfg.skin.active.clone()));
    map.insert("skin".into(), Value::String(cfg.skin.active.clone()));
    store.set_many("settings", map);
}

static DEBUG_LOGGING_ENABLED: AtomicBool = AtomicBool::new(false);

struct ConditionalStderr;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for ConditionalStderr {
    type Writer = ConditionalStderrWriter;

    fn make_writer(&'a self) -> Self::Writer {
        ConditionalStderrWriter {
            enabled: DEBUG_LOGGING_ENABLED.load(Ordering::Relaxed),
        }
    }
}

struct ConditionalStderrWriter {
    enabled: bool,
}

impl std::io::Write for ConditionalStderrWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        log_file::write(buf);
        if !self.enabled {
            return Ok(buf.len());
        }
        let _ = std::io::stderr().write_all(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.enabled {
            let _ = std::io::stderr().flush();
        }
        Ok(())
    }
}

fn set_debug_console_enabled(enabled: bool) {
    DEBUG_LOGGING_ENABLED.store(enabled, Ordering::Relaxed);
    #[cfg(all(windows, not(debug_assertions)))]
    unsafe {
        use windows::Win32::System::Console::{AllocConsole, FreeConsole, GetConsoleWindow};
        let has_console = !GetConsoleWindow().0.is_null();
        if enabled && !has_console {
            let _ = AllocConsole();
        } else if !enabled && has_console {
            let _ = FreeConsole();
        }
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(ConditionalStderr)
        .init();
}

/// `wristrig.log` in the settings folder: what this start did, for when someone reports that
/// nothing appeared. The start before it is kept as `wristrig.previous.log`.
mod log_file {
    use std::fs::File;
    use std::io::Write;
    use std::sync::Mutex;

    /// Enough for days of running; past it the file stops growing.
    const MAX_BYTES: u64 = 4 * 1024 * 1024;

    static FILE: Mutex<Option<(File, u64)>> = Mutex::new(None);

    pub fn open(dir: &std::path::Path) {
        let _ = std::fs::create_dir_all(dir);
        let path = dir.join("wristrig.log");
        let _ = std::fs::rename(&path, dir.join("wristrig.previous.log"));
        if let (Ok(file), Ok(mut slot)) = (File::create(&path), FILE.lock()) {
            *slot = Some((file, 0));
        }
    }

    pub fn write(buf: &[u8]) {
        let Ok(mut slot) = FILE.lock() else { return };
        if let Some((file, written)) = slot.as_mut() {
            if *written < MAX_BYTES {
                let _ = file.write_all(buf);
                *written += buf.len() as u64;
            }
        }
    }
}

/// Small desktop messages for the moments WristRig would otherwise say nothing at all.
pub(crate) mod notice {
    use std::sync::atomic::{AtomicBool, Ordering};

    pub const ALREADY_RUNNING: &str = "WristRig is already running. Look at the back of your left wrist in SteamVR.\n\nIf nothing is there, WristRig can close that copy and start again.\nStart again?\n\nWristRig はすでに起動しています。SteamVR の中で左手首の甲を見てください。\n\n何も出ていない場合は、起動中の WristRig を終了して起動し直せます。\n起動し直しますか？";
    pub const COULD_NOT_END: &str = "The running WristRig could not be closed.\nEnd wristrig.exe in Task Manager, then start WristRig again.\n\n起動中の WristRig を終了できませんでした。\nタスクマネージャーで wristrig.exe を終了してから、起動し直してください。";
    pub const WAITING_FOR_STEAMVR: &str = "WristRig could not connect to SteamVR.\nIt keeps running and appears on your left wrist once SteamVR is up.\n\nKeep waiting?  (No closes WristRig.)\n\nSteamVR に接続できませんでした。\nWristRig は起動したまま待機し、SteamVR が起動すると左手首に表示されます。\n\nこのまま待ちますか？（「いいえ」で WristRig を終了します）";

    static CONNECTED: AtomicBool = AtomicBool::new(false);

    #[cfg(windows)]
    fn message_box(text: &str, yes_no: bool) -> bool {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, IDYES, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
        };
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (body, title) = (wide(text), wide("WristRig"));
        let buttons = if yes_no { MB_YESNO } else { MB_OK };
        let style = buttons | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST;
        unsafe { MessageBoxW(None, PCWSTR(body.as_ptr()), PCWSTR(title.as_ptr()), style) == IDYES }
    }

    #[cfg(not(windows))]
    fn message_box(text: &str, _yes_no: bool) -> bool {
        eprintln!("{text}");
        false
    }

    /// A yes/no question; waits for the answer.
    pub fn ask(text: &str) -> bool {
        message_box(text, true)
    }

    /// A message with only OK; waits until it is closed.
    pub fn ask_ok(text: &str) {
        message_box(text, false);
    }

    /// SteamVR could not be reached. Asked from its own thread so the retries go on meanwhile;
    /// "No" closes WristRig, unless it has connected by the time the answer comes.
    pub fn waiting_for_steamvr() {
        std::thread::spawn(|| {
            if !ask(WAITING_FOR_STEAMVR) && !CONNECTED.load(Ordering::Relaxed) {
                // The apps are in a job that closes with this process.
                std::process::exit(0);
            }
        });
    }

    pub fn steamvr_connected() {
        CONNECTED.store(true, Ordering::Relaxed);
    }

    /// Close every other running `wristrig.exe` (its apps close with it).
    #[cfg(windows)]
    pub fn end_other_copies() {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
        };
        use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return };
            let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
            while more {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if name.eq_ignore_ascii_case("wristrig.exe") && entry.th32ProcessID != std::process::id() {
                    if let Ok(process) = OpenProcess(PROCESS_TERMINATE, false, entry.th32ProcessID) {
                        let _ = TerminateProcess(process, 0);
                        let _ = CloseHandle(process);
                    }
                }
                more = Process32NextW(snapshot, &mut entry).is_ok();
            }
            let _ = CloseHandle(snapshot);
        }
    }

    #[cfg(not(windows))]
    pub fn end_other_copies() {}
}

/// Held for the life of the process; a second WristRig finds it taken and exits.
struct SingleInstance(#[cfg(windows)] windows::Win32::Foundation::HANDLE);

impl SingleInstance {
    /// WristRig restarts itself (the Restart button, an update) by starting its successor just
    /// before it exits, so a start that finds the lock taken waits this long for it to be let
    /// go. Only a copy that is still running after that is a real second start.
    const HANDOVER_MS: u32 = 10_000;

    fn acquire() -> Option<Self> {
        Self::acquire_named("WristRig.SingleInstance", Self::HANDOVER_MS)
    }

    #[cfg(windows)]
    fn acquire_named(name: &str, wait_ms: u32) -> Option<Self> {
        use windows::Win32::Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        let wide: Vec<u16> = format!(r"Local\{name}").encode_utf16().chain([0]).collect();
        unsafe {
            // If the lock cannot be made at all, start anyway: refusing to run is worse.
            let Ok(handle) = CreateMutexW(None, false, windows::core::PCWSTR(wide.as_ptr())) else {
                return Some(Self(Default::default()));
            };
            // Owned by this thread until the process ends. A holder that exited without
            // releasing it leaves it abandoned, which is as good as free.
            let got = WaitForSingleObject(handle, wait_ms);
            if got == WAIT_OBJECT_0 || got == WAIT_ABANDONED {
                return Some(Self(handle));
            }
            let _ = CloseHandle(handle);
            None
        }
    }

    #[cfg(not(windows))]
    fn acquire_named(_name: &str, _wait_ms: u32) -> Option<Self> {
        Some(Self())
    }
}

#[cfg(windows)]
impl Drop for SingleInstance {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::System::Threading::ReleaseMutex(self.0);
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(all(test, windows))]
mod single_instance_tests {
    use super::SingleInstance;

    // The lock belongs to a thread, so the other "process" is played by another thread.
    fn try_elsewhere(name: &str, wait_ms: u32) -> bool {
        let name = name.to_string();
        std::thread::spawn(move || SingleInstance::acquire_named(&name, wait_ms).is_some()).join().unwrap()
    }

    #[test]
    fn a_second_start_is_refused_while_the_first_runs() {
        let name = format!("WristRig.Test.A.{}", std::process::id());
        let first = SingleInstance::acquire_named(&name, 0).expect("first");
        assert!(!try_elsewhere(&name, 50));
        drop(first);
        assert!(try_elsewhere(&name, 0));
    }

    #[test]
    fn a_restart_takes_over_once_the_old_copy_lets_go() {
        let name = format!("WristRig.Test.B.{}", std::process::id());
        let old = SingleInstance::acquire_named(&name, 0).expect("old");
        let successor = {
            let name = name.clone();
            std::thread::spawn(move || SingleInstance::acquire_named(&name, 5_000).is_some())
        };
        std::thread::sleep(std::time::Duration::from_millis(150));
        drop(old);
        assert!(successor.join().unwrap(), "the successor waits for the old copy and then starts");
    }
}
