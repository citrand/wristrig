//! Local HTTP and WebSocket action transports.

use futures_util::SinkExt;
use reqwest::Method;
use tokio_tungstenite::tungstenite::Message;

use crate::actions::ActionError;

/// Send a local HTTP request with optional JSON body, returning `(status_summary, optional_json_body)`.
pub async fn send_http(
    method: &str,
    url: &str,
    body: Option<&serde_json::Value>,
) -> Result<(String, Option<serde_json::Value>), ActionError> {
    let parsed_method = Method::from_bytes(method.trim().to_uppercase().as_bytes())
        .map_err(|e| ActionError::Transport(format!("invalid HTTP method '{method}': {e}")))?;

    let client = reqwest::Client::new();
    let mut req = client.request(parsed_method, url);
    if let Some(json_body) = body {
        req = req.json(json_body);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| ActionError::Transport(format!("HTTP request failed ({url}): {e}")))?;

    let status = resp.status();
    if status.is_success() {
        let json_body = resp.json::<serde_json::Value>().await.ok();
        Ok((format!("HTTP {}", status.as_u16()), json_body))
    } else {
        Err(ActionError::Transport(format!(
            "HTTP {} from {url}",
            status.as_u16()
        )))
    }
}

/// Connect to a local WebSocket endpoint and send a single text message.
pub async fn send_ws(url: &str, message: &str) -> Result<String, ActionError> {
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(url)
        .await
        .map_err(|e| ActionError::Transport(format!("WebSocket connect failed ({url}): {e}")))?;

    ws_stream
        .send(Message::Text(message.to_string().into()))
        .await
        .map_err(|e| ActionError::Transport(format!("WebSocket send failed ({url}): {e}")))?;

    let _ = ws_stream.close(None).await;
    Ok(format!("WS sent to {url}"))
}
