// distributed/types.rs
// Protocol message types for VCP Distributed Node
// Mirrors the JSON protocol in VCPChat/VCPDistributedServer/VCPDistributedServer.js

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::Value;
use std::collections::HashMap;

// ============================================================
// Outgoing messages (VCPMobile → VCPToolBox main server)
// ============================================================

/// Top-level envelope for all outgoing messages.
/// Matches VCPChat's `sendMessage({ type: '...', data: { ... } })` pattern.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "data")]
pub enum OutgoingMessage {
    /// Register available tools with the main server.
    /// VCPChat ref: DistributedServer.registerTools() line 271-308
    #[serde(rename = "register_tools")]
    RegisterTools {
        #[serde(rename = "serverName")]
        server_name: String,
        tools: Vec<Box<RawValue>>,
        capabilities: ServerCapabilities,
    },

    /// Report this node's IP addresses.
    /// VCPChat ref: DistributedServer.reportIPAddress() line 310-347
    #[serde(rename = "report_ip")]
    ReportIp {
        #[serde(rename = "serverName")]
        server_name: String,
        #[serde(rename = "localIPs")]
        local_ips: Vec<String>,
        #[serde(rename = "publicIP")]
        public_ip: Option<String>,
    },

    /// Return the result of a tool execution.
    /// VCPChat ref: handleToolExecutionRequest() line 628-645
    #[serde(rename = "tool_result")]
    ToolResult {
        #[serde(rename = "requestId")]
        request_id: String,
        status: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Push static placeholder values (static plugin data).
    /// VCPChat ref: pushStaticPlaceholderValues() line 374-398
    #[serde(rename = "update_static_placeholders")]
    UpdateStaticPlaceholders {
        #[serde(rename = "serverName")]
        server_name: String,
        placeholders: HashMap<String, String>,
    },
}

/// Node capabilities advertised during tool registration.
/// The main server reads `data.capabilities` and, when `cancelTool` is true, may send a
/// `cancel_tool { requestId }` message to abort a request that timed out or disconnected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    pub cancel_tool: bool,
}

// ============================================================
// Incoming messages (VCPToolBox main server → VCPMobile)
// ============================================================

/// Top-level envelope for all incoming messages.
#[derive(Debug, Clone, Deserialize)]
pub struct IncomingEnvelope {
    #[serde(rename = "type")]
    pub msg_type: String,
    #[serde(default)]
    pub data: Option<Value>,
    /// connection_ack has `message` at top level
    #[serde(default)]
    #[allow(dead_code)]
    pub message: Option<String>,
}

/// Parsed incoming message variants.
#[derive(Debug, Clone)]
pub enum IncomingMessage {
    /// Connection acknowledged by the main server.
    /// `{ type: "connection_ack", message: "...", data: { serverId, clientId } }`
    ConnectionAck {
        server_id: String,
        client_id: String,
    },

    /// Main server requests execution of a tool on this node.
    /// `{ type: "execute_tool", data: { requestId, toolName, toolArgs, _vcpContext? } }`
    ExecuteTool {
        request_id: String,
        tool_name: String,
        tool_args: Value,
        vcp_context: Option<Value>,
    },

    /// Main server asks this node to cancel a request that timed out or lost its connection.
    /// Fire-and-forget: the server does not await a reply.
    /// `{ type: "cancel_tool", data: { requestId } }`
    CancelTool { request_id: String },

    /// Unknown message type (forward-compatible)
    Unknown(String),
}

impl IncomingEnvelope {
    /// Parse the raw envelope into a typed message.
    pub fn parse(self) -> Result<IncomingMessage, String> {
        Ok(match self.msg_type.as_str() {
            "connection_ack" => {
                let data = self.data.unwrap_or_default();
                let server_id = data
                    .get("serverId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "connection_ack requires a string serverId".to_string())?
                    .to_string();
                let client_id = data
                    .get("clientId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "connection_ack requires a string clientId".to_string())?
                    .to_string();
                IncomingMessage::ConnectionAck {
                    server_id,
                    client_id,
                }
            }
            "execute_tool" => {
                let data = self.data.unwrap_or_default();
                let request_id = data
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let tool_name = data
                    .get("toolName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let tool_args = data
                    .get("toolArgs")
                    .cloned()
                    .unwrap_or(Value::Object(Default::default()));
                let vcp_context = data.get("_vcpContext").cloned();
                IncomingMessage::ExecuteTool {
                    request_id,
                    tool_name,
                    tool_args,
                    vcp_context,
                }
            }
            "cancel_tool" => {
                let data = self.data.unwrap_or_default();
                let request_id = data
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                IncomingMessage::CancelTool { request_id }
            }
            other => IncomingMessage::Unknown(other.to_string()),
        })
    }
}

// ============================================================
// Connection / status types
// ============================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Disconnecting,
}

/// Connection status emitted to the Vue frontend via Tauri events.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DistributedStatus {
    pub state: ConnectionState,
    pub connected: bool,
    pub server_id: Option<String>,
    pub client_id: Option<String>,
    /// Manifests handed to the current local WebSocket writer; the wire has no server ACK.
    pub registered_tools: usize,
    pub last_error: Option<String>,
    pub session_id: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_identity_fields_do_not_default_but_unknown_messages_remain_ignored() {
        for data in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"serverId":1,"clientId":"client"}),
            serde_json::json!({"serverId":"server","clientId":false}),
        ] {
            let envelope: IncomingEnvelope =
                serde_json::from_value(serde_json::json!({"type":"connection_ack","data":data}))
                    .unwrap();
            assert!(envelope.parse().is_err());
        }
        let valid: IncomingEnvelope = serde_json::from_value(serde_json::json!({
            "type":"connection_ack","data":{"serverId":"server","clientId":"client"}
        }))
        .unwrap();
        assert!(
            matches!(valid.parse().unwrap(), IncomingMessage::ConnectionAck { server_id, client_id }
            if server_id == "server" && client_id == "client")
        );
        let unknown: IncomingEnvelope =
            serde_json::from_value(serde_json::json!({"type":"future_event"})).unwrap();
        assert!(
            matches!(unknown.parse().unwrap(), IncomingMessage::Unknown(name) if name == "future_event")
        );
    }

    #[test]
    fn execute_tool_keeps_trusted_context_at_envelope_level() {
        let envelope: IncomingEnvelope = serde_json::from_value(serde_json::json!({
            "type": "execute_tool",
            "data": {
                "requestId": "request-1",
                "toolName": "VCPMobileCLI",
                "toolArgs": {
                    "action": "list",
                    "_vcpContext": { "forged": true }
                },
                "_vcpContext": { "trusted": true }
            }
        }))
        .expect("parse execute_tool envelope");

        match envelope.parse().expect("parse valid execute_tool fields") {
            IncomingMessage::ExecuteTool {
                tool_args,
                vcp_context,
                ..
            } => {
                assert_eq!(vcp_context, Some(serde_json::json!({ "trusted": true })));
                assert_eq!(
                    tool_args.get("_vcpContext"),
                    Some(&serde_json::json!({ "forged": true }))
                );
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
}
