//! UDP OSC action transport with typed argument encoding.

use rosc::{OscMessage, OscPacket, OscType};
use tokio::net::UdpSocket;

use crate::actions::ActionError;
use crate::config::OscArgValue;

/// Encode and send a single OSC message over UDP to `target` (e.g., `127.0.0.1:9000`).
#[allow(dead_code)]
pub async fn send_osc(
    target: &str,
    address: &str,
    args: &[OscArgValue],
) -> Result<String, ActionError> {
    let osc_args = args
        .iter()
        .map(|arg| match arg {
            OscArgValue::Bool(v) => OscType::Bool(*v),
            OscArgValue::Int(v) => OscType::Int(*v),
            OscArgValue::Float(v) => OscType::Float(*v),
            OscArgValue::String(v) => OscType::String(v.clone()),
        })
        .collect();

    let packet = OscPacket::Message(OscMessage {
        addr: address.to_string(),
        args: osc_args,
    });

    let encoded = rosc::encoder::encode(&packet)
        .map_err(|e| ActionError::Transport(format!("failed to encode OSC packet: {e}")))?;

    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| ActionError::Transport(format!("failed to bind UDP socket: {e}")))?;

    socket
        .send_to(&encoded, target)
        .await
        .map_err(|e| ActionError::Transport(format!("failed to send OSC packet to {target}: {e}")))?;

    Ok(format!("OSC sent to {target} ({address})"))
}
