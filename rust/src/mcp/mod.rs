//! Thin stdio JSON-RPC 2.0 MCP server for `SixtyOps` Manager.
//!
//! The server talks to Manager only through its public HTTP API. It never
//! opens the Manager database and never contacts a radio directly. Every
//! tool is read-only or planning-only: previewing a change and saving a
//! draft standard definition. Radio writes always require Hardware
//! `YubiKey` Arming by a named human operator and respect Global Stop.
//!
//! Credentials come from environment variables only. Tool arguments never
//! carry credentials, and secret values are scrubbed from every response.

mod client;
pub mod prompts;
mod readouts;
mod tools;

#[cfg(test)]
mod tests;

use std::io::{BufRead, Write, stdin, stdout};

use serde_json::{Value, json};

pub use client::{ManagerClient, McpError};

use client::{scrub_text, scrub_value};
use tools::{
    SAFETY, ToolResult, dispatch_tool, has_credential_argument, tool_definitions, tool_names,
};

const SERVER_NAME: &str = "sixtyops-manager";
const DEFAULT_PROTOCOL: &str = "2024-11-05";

fn success(id: &Value, result: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.clone(), "result": result })
}

fn failure(id: &Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.clone(),
        "error": { "code": code, "message": message }
    })
}

fn tool_result(client: &ManagerClient, outcome: ToolResult<Value>) -> Value {
    match outcome {
        Ok(mut value) => {
            scrub_value(&mut value, &client.secrets());
            let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into());
            json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": value,
                "isError": false
            })
        }
        Err(message) => {
            let message = scrub_text(&message, &client.secrets());
            json!({
                "content": [{ "type": "text", "text": message }],
                "isError": true
            })
        }
    }
}

/// Handle one JSON-RPC request. Notifications return `None`.
async fn handle_request(client: &ManagerClient, request: &Value) -> Option<Value> {
    let id = request.get("id")?.clone();
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => Some(success(
            &id,
            &json!({
                "protocolVersion": DEFAULT_PROTOCOL,
                "capabilities": { "tools": {}, "prompts": {} },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": format!(
                    "Read-only and planning tools for SixtyOps Manager. {SAFETY}"
                )
            }),
        )),
        "ping" => Some(success(&id, &json!({}))),
        "tools/list" => Some(success(&id, &json!({ "tools": tool_definitions() }))),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if !tool_names().contains(&name.as_str()) {
                return Some(failure(
                    &id,
                    -32602,
                    &format!(
                        "Unknown tool: {name}. Refused: write-execution tools do not exist on this server."
                    ),
                ));
            }
            if params
                .get("arguments")
                .is_some_and(|args| !args.is_object())
            {
                return Some(failure(&id, -32602, "Tool arguments must be an object."));
            }
            let args = params
                .get("arguments")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if has_credential_argument(&args) {
                return Some(failure(
                    &id,
                    -32602,
                    "Credentials belong in server environment variables, never in tool arguments.",
                ));
            }
            let outcome = dispatch_tool(client, &name, &args).await;
            Some(success(&id, &tool_result(client, outcome)))
        }
        "prompts/list" => Some(success(
            &id,
            &json!({ "prompts": prompts::prompt_definitions() }),
        )),
        "prompts/get" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            match prompts::get_prompt(name) {
                Some(prompt) => Some(success(&id, &prompt)),
                None => Some(failure(&id, -32602, &format!("Unknown prompt: {name}"))),
            }
        }
        other => Some(failure(&id, -32601, &format!("Method not found: {other}"))),
    }
}

fn is_notification(request: &Value) -> bool {
    !request
        .as_object()
        .is_some_and(|obj| obj.contains_key("id"))
}

/// Serve MCP over stdio until stdin closes. Logs go nowhere on stdout:
/// stdout carries only JSON-RPC messages.
///
/// # Errors
///
/// Returns an error when `MANAGER_URL` is missing or invalid, or when
/// reading stdin or writing stdout fails.
pub async fn run() -> Result<(), McpError> {
    let client = ManagerClient::from_env()?;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(64);
    std::thread::spawn(move || {
        let input = stdin().lock();
        for line in input.lines() {
            match line {
                Ok(line) if !line.trim().is_empty() => {
                    if tx.blocking_send(line).is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
    let mut out = stdout().lock();
    while let Some(line) = rx.recv().await {
        let request: Value = if let Ok(value) = serde_json::from_str(&line) {
            value
        } else {
            let reply = failure(&Value::Null, -32700, "Parse error.");
            writeln!(out, "{reply}")?;
            out.flush()?;
            continue;
        };
        if is_notification(&request) {
            continue;
        }
        if let Some(reply) = handle_request(&client, &request).await {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}
