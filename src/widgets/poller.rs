//! Outbound HTTP state polling (`state.http` + `map`) for zero-code external app integration.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Map, Value};
use tracing::{debug, info};

use crate::widgets::store::WidgetStateStore;

/// Runtime specification for polling an external app's HTTP `/state` endpoint.
#[derive(Debug, Clone)]
pub struct OutboundPollSpec {
    pub widget_id: String,
    pub url: String,
    pub interval_ms: u64,
    pub timeout_ms: u64,
    pub retry_interval_ms: u64,
    pub map: HashMap<String, String>,
}

/// Apply a `map` (`wristrig_key -> json_field_or_dot_path`) to a JSON response object
/// and write matched fields into `WidgetStateStore` (also setting `_connected = true`).
pub fn apply_response_map(
    store: &WidgetStateStore,
    widget_id: &str,
    map: &HashMap<String, String>,
    json: &Value,
) {
    let mut updates = Map::new();
    for (dst_key, src_path) in map {
        if let Some(val) = lookup_dot_path(json, src_path) {
            updates.insert(dst_key.clone(), val.clone());
        }
    }
    store.set_many(widget_id, updates);
}

fn lookup_dot_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = root;
    for segment in path.split('.') {
        cur = cur.get(segment)?;
    }
    Some(cur)
}

/// Spawn background HTTP polling tasks for all widgets declaring `state.http`.
pub fn spawn_outbound_pollers(specs: Vec<OutboundPollSpec>, store: WidgetStateStore) {
    if specs.is_empty() {
        return;
    }

    let client = reqwest::Client::new();
    for spec in specs {
        let client = client.clone();
        let store = store.clone();
        info!(
            widget = %spec.widget_id,
            url = %spec.url,
            interval_ms = spec.interval_ms,
            "starting outbound HTTP state poller"
        );

        tokio::spawn(async move {
            let ok_interval = Duration::from_millis(spec.interval_ms.max(200));
            let retry_interval = Duration::from_millis(spec.retry_interval_ms.max(500));
            let timeout = Duration::from_millis(spec.timeout_ms.max(100));

            loop {
                let res = client.get(&spec.url).timeout(timeout).send().await;
                let succeeded = match res {
                    Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
                        Ok(json) if json.is_object() => {
                            apply_response_map(&store, &spec.widget_id, &spec.map, &json);
                            true
                        }
                        Ok(_) => {
                            debug!(widget = %spec.widget_id, "outbound state response was not a JSON object");
                            false
                        }
                        Err(err) => {
                            debug!(widget = %spec.widget_id, error = %err, "outbound state JSON parse failed");
                            false
                        }
                    },
                    Ok(resp) => {
                        debug!(widget = %spec.widget_id, status = %resp.status(), "outbound state non-2xx");
                        false
                    }
                    Err(_) => false,
                };

                if !succeeded {
                    store.set(&spec.widget_id, "_connected", Value::Bool(false));
                    tokio::time::sleep(retry_interval).await;
                } else {
                    tokio::time::sleep(ok_interval).await;
                }
            }
        });
    }
}
