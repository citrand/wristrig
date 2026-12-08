//! Thread-safe Widget State Store with shallow merge, replace, null-deletion,
//! `_connected` tracking, and optional per-widget TTL expiration.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Validate widget IDs against `^[a-z0-9][a-z0-9_-]{0,31}$`.
pub fn is_valid_widget_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Lock-light shared key-value store addressed as `<widget_id>.<key>`.
/// The first `.` separates `widget_id` from `key`.
#[derive(Debug, Clone, Default)]
pub struct WidgetStateStore {
    inner: Arc<RwLock<HashMap<String, Value>>>,
    expirations: Arc<RwLock<HashMap<String, Instant>>>,
    ns_versions: Arc<RwLock<HashMap<String, u64>>>,
    version: Arc<AtomicU64>,
}

impl WidgetStateStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Monotonically increasing revision counter for O(1) dirty checking on the 90Hz VR thread.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// Combined revision sum across only the specified namespaces (empty falls back to global).
    pub fn version_for_namespaces(&self, namespaces: &[String]) -> u64 {
        if namespaces.is_empty() {
            return self.version();
        }
        let Ok(map) = self.ns_versions.read() else {
            return self.version();
        };
        let mut sum = 0u64;
        for ns in namespaces {
            if let Some(&v) = map.get(ns) {
                sum = sum.wrapping_add(v);
            }
        }
        sum
    }

    fn bump_version(&self, widget_id: &str) {
        self.version.fetch_add(1, Ordering::Release);
        if let Ok(mut map) = self.ns_versions.write() {
            let entry = map.entry(widget_id.to_string()).or_insert(0);
            *entry = entry.wrapping_add(1);
        }
    }

    /// Set a single key under `<widget_id>.<key>`. Setting `Value::Null` removes the key.
    pub fn set(&self, widget_id: &str, key: &str, value: Value) {
        let full_key = format!("{widget_id}.{key}");
        if let Ok(mut map) = self.inner.write() {
            let changed = if value.is_null() {
                map.remove(&full_key).is_some()
            } else if map.get(&full_key) != Some(&value) {
                map.insert(full_key, value);
                true
            } else {
                false
            };
            if changed {
                self.bump_version(widget_id);
            }
        }
    }

    /// Set multiple keys under `<widget_id>.<key>` (shallow merge).
    pub fn set_many(&self, widget_id: &str, entries: serde_json::Map<String, Value>) {
        self.set_many_with_options(widget_id, entries, false, None);
    }

    /// Apply a Widget Protocol v1 state update:
    /// - `replace`: when true, removes all prior keys for `widget_id` (except `_connected`).
    /// - `Value::Null` entries delete the corresponding key.
    /// - `ttl_ms`: when present, marks `_connected = false` if no new update arrives before expiry.
    pub fn set_many_with_options(
        &self,
        widget_id: &str,
        entries: serde_json::Map<String, Value>,
        replace: bool,
        ttl_ms: Option<u64>,
    ) {
        let prefix = format!("{widget_id}.");
        let conn_key = format!("{widget_id}._connected");

        if let Ok(mut map) = self.inner.write() {
            let mut changed = false;

            if replace {
                let before = map.len();
                map.retain(|k, _| !k.starts_with(&prefix) || k == &conn_key);
                if map.len() != before {
                    changed = true;
                }
            }

            for (k, v) in entries {
                if k == "_connected" {
                    continue;
                }
                let full_key = format!("{prefix}{k}");
                if v.is_null() {
                    if map.remove(&full_key).is_some() {
                        changed = true;
                    }
                } else if map.get(&full_key) != Some(&v) {
                    map.insert(full_key, v);
                    changed = true;
                }
            }

            if map.get(&conn_key) != Some(&Value::Bool(true)) {
                map.insert(conn_key, Value::Bool(true));
                changed = true;
            }

            if changed {
                self.bump_version(widget_id);
            }
        }

        if let Ok(mut exp) = self.expirations.write() {
            match ttl_ms {
                Some(ms) if ms > 0 => {
                    exp.insert(widget_id.to_string(), Instant::now() + Duration::from_millis(ms));
                }
                _ => {
                    exp.remove(widget_id);
                }
            }
        }
    }

    /// Clear all keys for `widget_id` and mark `<widget_id>._connected = false`.
    pub fn clear_widget(&self, widget_id: &str) {
        let prefix = format!("{widget_id}.");
        let conn_key = format!("{widget_id}._connected");
        if let Ok(mut map) = self.inner.write() {
            map.retain(|k, _| !k.starts_with(&prefix));
            map.insert(conn_key, Value::Bool(false));
            self.version.fetch_add(1, Ordering::Release);
        }
        if let Ok(mut exp) = self.expirations.write() {
            exp.remove(widget_id);
        }
    }

    /// Expire any HTTP-pushed widgets whose TTL has elapsed by marking `_connected = false`.
    pub fn sweep_expired(&self) {
        let now = Instant::now();
        let expired_ids: Vec<String> = if let Ok(mut exp) = self.expirations.write() {
            let mut due = Vec::new();
            exp.retain(|id, deadline| {
                if *deadline <= now {
                    due.push(id.clone());
                    false
                } else {
                    true
                }
            });
            due
        } else {
            return;
        };

        for id in expired_ids {
            self.set(&id, "_connected", Value::Bool(false));
        }
    }

    pub fn get_value(&self, full_key: &str) -> Option<Value> {
        self.inner.read().ok()?.get(full_key).cloned()
    }

    pub fn get_string(&self, full_key: &str) -> Option<String> {
        let val = self.get_value(full_key)?;
        Some(value_to_display_string(&val))
    }

    pub fn get_f32(&self, full_key: &str) -> Option<f32> {
        let val = self.get_value(full_key)?;
        match val {
            Value::Number(n) => n.as_f64().map(|f| f as f32),
            Value::Bool(b) => Some(if b { 100.0 } else { 0.0 }),
            Value::String(s) => s.trim().trim_end_matches('%').parse::<f32>().ok(),
            _ => None,
        }
    }

    /// Expand `{widget_id.key}` placeholders inside a skin template string.
    pub fn render_template(&self, template: &str) -> String {
        if !template.contains('{') {
            return template.to_string();
        }
        let Ok(map) = self.inner.read() else {
            return template.to_string();
        };

        let mut out = String::with_capacity(template.len() + 16);
        let mut rest = template;
        while let Some(start) = rest.find('{') {
            out.push_str(&rest[..start]);
            let after_open = &rest[start + 1..];
            if let Some(end) = after_open.find('}') {
                let key = &after_open[..end];
                if let Some(val) = map.get(key) {
                    out.push_str(&value_to_display_string(val));
                } else {
                    out.push_str("--");
                }
                rest = &after_open[end + 1..];
            } else {
                out.push('{');
                rest = after_open;
            }
        }
        out.push_str(rest);
        out
    }
}

fn value_to_display_string(val: &Value) -> String {
    match val {
        Value::Null => "--".to_string(),
        Value::Bool(b) => if *b { "ON" } else { "OFF" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
