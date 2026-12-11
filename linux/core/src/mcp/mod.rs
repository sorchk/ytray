//! MCP protocol layer for the Linux instance endpoint.
//!
//! This module is pure protocol plumbing: constants, JSON-RPC envelopes, tool
//! definitions and request validation. It has no HTTP server, no axum router
//! and no browser business logic; those live in `mcp::instance_server`.

use base64::Engine;
use serde_json::{json, Map, Value};

pub mod instance_server;
pub mod page_server;

/// TCP port of the local MCP instance endpoint.
pub const PORT: u16 = 19_222;
/// Fully qualified endpoint URL of the local MCP instance endpoint.
pub const ENDPOINT: &str = "http://127.0.0.1:19222/mcp";
/// The modern MCP protocol version understood by this server.
pub const MODERN_VERSION: &str = "2026-07-28";
/// Legacy protocol versions, newest first.
pub const LEGACY_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
/// Server name reported in `serverInfo`.
pub const SERVER_NAME: &str = "ytray";
/// Server version reported in `serverInfo`; the Tauri shell supplies the real one.
pub const SERVER_VERSION: &str = "development";
/// Instructions reported by `initialize` and `server/discover`.
pub const INSTRUCTIONS: &str =
    "Use YTray tools to open and manage local isolated browser instances.";

/// A modern-protocol validation failure.
#[derive(Debug, Clone, PartialEq)]
pub struct ModernError {
    /// JSON-RPC error code.
    pub code: i64,
    /// Human readable error message.
    pub message: String,
    /// Optional structured error payload.
    pub data: Option<Value>,
}

/// `serverInfo` object for the given server version.
pub fn server_info(version: &str) -> Value {
    json!({
        "name": SERVER_NAME,
        "version": version,
    })
}

/// `_meta` object carrying the server info.
pub fn server_meta(version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/serverInfo": server_info(version),
    })
}

/// The five MCP tools exposed by this server, in contract order.
pub fn tools() -> Value {
    json!([
        {
            "name": "list_browser_runtimes",
            "description": "List browser runtimes available to YTray. Use a runtime id with open_browser_instance.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
            },
            "annotations": {
                "readOnlyHint": true,
                "idempotentHint": true,
            },
        },
        {
            "name": "list_browser_instances",
            "description": "List YTray browser instances. Running instances are returned by default.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "include_history": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include stopped historical instances.",
                    },
                },
            },
            "annotations": {
                "readOnlyHint": true,
                "idempotentHint": true,
            },
        },
        {
            "name": "open_browser_instance",
            "description": "Open a new browser instance, or restore a stopped history instance by id.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "instance_id": {
                        "type": "string",
                        "description": "Optional stopped history instance id to restore.",
                    },
                    "url": {
                        "type": "string",
                        "description": "Optional http, https, chrome, or about URL to open.",
                    },
                    "runtime_id": {
                        "type": "string",
                        "description": "Optional runtime id from list_browser_runtimes.",
                    },
                    "use_proxy": {
                        "type": "boolean",
                        "default": false,
                        "description": "Use the proxy preset currently configured in YTray.",
                    },
                },
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
            },
        },
        {
            "name": "focus_browser_instance",
            "description": "Bring a running YTray browser instance to the foreground.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "instance_id": {"type": "string"},
                },
                "required": ["instance_id"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
            },
        },
        {
            "name": "stop_browser_instance",
            "description": "Stop a running YTray browser instance while preserving it in history.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "instance_id": {"type": "string"},
                },
                "required": ["instance_id"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": true,
            },
        },
    ])
}

/// Success envelope for a `tools/call` result.
pub fn tool_result(value: Value) -> Value {
    let text = serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string());
    json!({
        "resultType": "complete",
        "content": [
            {"type": "text", "text": text},
        ],
        "structuredContent": value,
        "isError": false,
    })
}

/// Failure envelope for a `tools/call` result.
pub fn tool_error(message: impl Into<String>) -> Value {
    json!({
        "resultType": "complete",
        "content": [
            {"type": "text", "text": message.into()},
        ],
        "isError": true,
    })
}

/// JSON-RPC error response body.
pub fn json_error(id: Option<Value>, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = Map::new();
    error.insert("code".to_string(), json!(code));
    error.insert("message".to_string(), json!(message));
    if let Some(data) = data {
        error.insert("data".to_string(), data);
    }
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "error": Value::Object(error),
    })
}

/// JSON-RPC success response body.
///
/// When `modern` is set, an object `result` gains `resultType` and `_meta`
/// unless it already carries them. A non-object result is left untouched.
pub fn result(id: Value, value: Value, modern: bool, version: &str) -> Value {
    let payload = match (modern, value) {
        (true, Value::Object(mut object)) => {
            if !object.contains_key("resultType") {
                object.insert("resultType".to_string(), json!("complete"));
            }
            if !object.contains_key("_meta") {
                object.insert("_meta".to_string(), server_meta(version));
            }
            Value::Object(object)
        }
        (_, other) => other,
    };
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": payload,
    })
}

/// Reject arguments outside of the tool whitelist.
///
/// Returns the first offending key in `serde_json::Map` iteration order.
pub fn validate_arguments(arguments: &Map<String, Value>, allowed: &[&str]) -> Option<String> {
    arguments
        .keys()
        .find(|key| !allowed.contains(&key.as_str()))
        .map(|key| format!("unexpected argument: {key}"))
}

/// Read an optional boolean argument.
pub fn optional_bool(arguments: &Map<String, Value>, name: &str) -> Result<Option<bool>, String> {
    match arguments.get(name) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(format!("{name} must be a boolean")),
    }
}

/// Read an optional non-empty string argument.
///
/// The value must be a string that is non-empty after trimming. The original
/// string is returned unchanged; callers that compare against a trimmed value
/// (such as `url`, contract §3.5) trim it themselves.
pub fn optional_string(
    arguments: &Map<String, Value>,
    name: &str,
) -> Result<Option<String>, String> {
    match arguments.get(name) {
        None => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value.clone())),
        Some(_) => Err(format!("{name} must be a non-empty string")),
    }
}

/// Whether a start URL is allowed by `open_browser_instance`.
///
/// The URL must be at most 2048 bytes long, use the `http`, `https`, `chrome`
/// or `about` scheme, and carry a non-empty host for `http`/`https`. Callers
/// trim the URL first (contract §3.5), so the value is inspected as given.
pub fn is_allowed_start_url(value: &str) -> bool {
    if value.len() > 2048 {
        return false;
    }
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    let scheme = scheme.to_ascii_lowercase();
    match scheme.as_str() {
        "http" | "https" => !url_host(rest).is_empty(),
        "chrome" | "about" => true,
        _ => false,
    }
}

/// The host part of a URL remainder, without the optional `//` prefix.
fn url_host(rest: &str) -> &str {
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    rest.split(['/', '?', '#']).next().unwrap_or("")
}

/// Decode an `=?base64?…?=` encoded header value.
///
/// Values without the base64 wrapper are returned unchanged; a wrapper whose
/// payload is not valid base64 (or not valid UTF-8) yields `None`.
pub fn decode_header(value: Option<&str>) -> Option<String> {
    let raw = value?;
    const PREFIX: &str = "=?base64?";
    const SUFFIX: &str = "?=";
    let Some(encoded) = raw.strip_prefix(PREFIX) else {
        return Some(raw.to_string());
    };
    let Some(encoded) = encoded.strip_suffix(SUFFIX) else {
        return Some(raw.to_string());
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    String::from_utf8(decoded).ok()
}

/// The protocol version carried in the request body `_meta`, if any.
fn body_protocol_version(params: Option<&Value>) -> Option<&str> {
    params?
        .get("_meta")?
        .get("io.modelcontextprotocol/protocolVersion")?
        .as_str()
}

/// The `clientCapabilities` metadata object, if any.
fn client_capabilities(params: Option<&Value>) -> Option<&Value> {
    params?
        .get("_meta")?
        .get("io.modelcontextprotocol/clientCapabilities")
}

/// Whether the request uses the modern protocol.
pub fn is_modern(params: Option<&Value>, header_version: Option<&str>) -> bool {
    body_protocol_version(params).is_some() || header_version == Some(MODERN_VERSION)
}

/// Validate a modern protocol request.
///
/// The five checks run in the fixed contract order; the first failure is
/// returned.
pub fn validate_modern(
    params: Option<&Value>,
    header_version: Option<&str>,
    header_method: Option<&str>,
    header_name: Option<&str>,
    method: &str,
) -> Option<ModernError> {
    let body_version = body_protocol_version(params);
    if body_version != header_version {
        return Some(ModernError {
            code: -32020,
            message: "MCP request headers do not match the body".to_string(),
            data: None,
        });
    }
    if body_version != Some(MODERN_VERSION) {
        let requested = body_version
            .or(header_version)
            .unwrap_or("missing")
            .to_string();
        return Some(ModernError {
            code: -32022,
            message: "Unsupported protocol version".to_string(),
            data: Some(json!({
                "supported": supported_versions(),
                "requested": requested,
            })),
        });
    }
    if !client_capabilities(params).is_some_and(Value::is_object) {
        return Some(ModernError {
            code: -32602,
            message: "Modern MCP requests require clientCapabilities metadata".to_string(),
            data: None,
        });
    }
    if header_method != Some(method) {
        return Some(ModernError {
            code: -32020,
            message: "Mcp-Method header does not match the body".to_string(),
            data: None,
        });
    }
    if method == "tools/call" {
        let name = params
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str);
        if decode_header(header_name).as_deref() != name {
            return Some(ModernError {
                code: -32020,
                message: "Mcp-Name header does not match the tool name".to_string(),
                data: None,
            });
        }
    }
    None
}

/// Every protocol version this server understands, modern first.
pub fn supported_versions() -> Vec<&'static str> {
    let mut versions = Vec::with_capacity(LEGACY_VERSIONS.len() + 1);
    versions.push(MODERN_VERSION);
    versions.extend(LEGACY_VERSIONS);
    versions
}

/// The legacy version echoed back by `initialize`.
pub fn selected_initialize_version(requested: Option<&str>) -> &'static str {
    LEGACY_VERSIONS
        .iter()
        .copied()
        .find(|version| Some(*version) == requested)
        .unwrap_or(LEGACY_VERSIONS[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn expected_tools() -> Value {
        json!([
            {
                "name": "list_browser_runtimes",
                "description": "List browser runtimes available to YTray. Use a runtime id with open_browser_instance.",
                "inputSchema": {"type": "object", "additionalProperties": false},
                "annotations": {"readOnlyHint": true, "idempotentHint": true}
            },
            {
                "name": "list_browser_instances",
                "description": "List YTray browser instances. Running instances are returned by default.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "include_history": {
                            "type": "boolean",
                            "default": false,
                            "description": "Include stopped historical instances."
                        }
                    }
                },
                "annotations": {"readOnlyHint": true, "idempotentHint": true}
            },
            {
                "name": "open_browser_instance",
                "description": "Open a new browser instance, or restore a stopped history instance by id.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "instance_id": {
                            "type": "string",
                            "description": "Optional stopped history instance id to restore."
                        },
                        "url": {
                            "type": "string",
                            "description": "Optional http, https, chrome, or about URL to open."
                        },
                        "runtime_id": {
                            "type": "string",
                            "description": "Optional runtime id from list_browser_runtimes."
                        },
                        "use_proxy": {
                            "type": "boolean",
                            "default": false,
                            "description": "Use the proxy preset currently configured in YTray."
                        }
                    }
                },
                "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false}
            },
            {
                "name": "focus_browser_instance",
                "description": "Bring a running YTray browser instance to the foreground.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {"instance_id": {"type": "string"}},
                    "required": ["instance_id"]
                },
                "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true}
            },
            {
                "name": "stop_browser_instance",
                "description": "Stop a running YTray browser instance while preserving it in history.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {"instance_id": {"type": "string"}},
                    "required": ["instance_id"]
                },
                "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": true}
            }
        ])
    }

    fn argument_map(pairs: &[(&str, Value)]) -> Map<String, Value> {
        let mut map = Map::new();
        for (key, value) in pairs {
            map.insert((*key).to_string(), value.clone());
        }
        map
    }

    #[test]
    fn constants_match_the_contract() {
        assert_eq!(PORT, 19_222);
        assert_eq!(ENDPOINT, "http://127.0.0.1:19222/mcp");
        assert_eq!(MODERN_VERSION, "2026-07-28");
        assert_eq!(LEGACY_VERSIONS, ["2025-11-25", "2025-06-18", "2025-03-26"]);
        assert_eq!(SERVER_NAME, "ytray");
        assert_eq!(SERVER_VERSION, "development");
        assert_eq!(
            INSTRUCTIONS,
            "Use YTray tools to open and manage local isolated browser instances."
        );
    }

    #[test]
    fn tools_match_the_contract_verbatim() {
        assert_eq!(tools(), expected_tools());
    }

    #[test]
    fn tools_expose_five_tools_in_contract_order() {
        let list = tools();
        let array = list.as_array().expect("tools must be an array");
        assert_eq!(array.len(), 5);
        let names: Vec<String> = array
            .iter()
            .map(|tool| tool["name"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "list_browser_runtimes",
                "list_browser_instances",
                "open_browser_instance",
                "focus_browser_instance",
                "stop_browser_instance"
            ]
        );
    }

    #[test]
    fn tool_descriptions_match_the_contract() {
        let list = tools();
        assert_eq!(
            list[0]["description"],
            json!("List browser runtimes available to YTray. Use a runtime id with open_browser_instance.")
        );
        assert_eq!(
            list[1]["description"],
            json!("List YTray browser instances. Running instances are returned by default.")
        );
        assert_eq!(
            list[2]["description"],
            json!("Open a new browser instance, or restore a stopped history instance by id.")
        );
        assert_eq!(
            list[3]["description"],
            json!("Bring a running YTray browser instance to the foreground.")
        );
        assert_eq!(
            list[4]["description"],
            json!("Stop a running YTray browser instance while preserving it in history.")
        );
    }

    #[test]
    fn read_only_tools_carry_exactly_two_annotations() {
        let list = tools();
        assert_eq!(
            list[0]["annotations"],
            json!({"readOnlyHint": true, "idempotentHint": true})
        );
        assert_eq!(
            list[1]["annotations"],
            json!({"readOnlyHint": true, "idempotentHint": true})
        );
        assert_eq!(list[0]["annotations"].as_object().map(|o| o.len()), Some(2));
        assert_eq!(list[1]["annotations"].as_object().map(|o| o.len()), Some(2));
        assert!(list[0]["annotations"].get("destructiveHint").is_none());
        assert!(list[1]["annotations"].get("openWorldHint").is_none());
    }

    #[test]
    fn mutating_tool_annotations_match_the_contract() {
        let list = tools();
        assert_eq!(
            list[2]["annotations"],
            json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false})
        );
        assert_eq!(
            list[3]["annotations"],
            json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true})
        );
        assert_eq!(
            list[4]["annotations"],
            json!({"readOnlyHint": false, "destructiveHint": true, "idempotentHint": true})
        );
        assert_eq!(list[4]["annotations"]["destructiveHint"], json!(true));
        assert!(list[3]["annotations"].get("openWorldHint").is_none());
    }

    #[test]
    fn every_input_schema_forbids_additional_properties() {
        for tool in tools().as_array().expect("tools must be an array") {
            assert_eq!(tool["inputSchema"]["type"], json!("object"));
            assert_eq!(tool["inputSchema"]["additionalProperties"], json!(false));
        }
    }

    #[test]
    fn only_focus_and_stop_require_an_instance_id() {
        let list = tools();
        assert!(list[0]["inputSchema"].get("required").is_none());
        assert!(list[1]["inputSchema"].get("required").is_none());
        assert!(list[2]["inputSchema"].get("required").is_none());
        assert_eq!(list[3]["inputSchema"]["required"], json!(["instance_id"]));
        assert_eq!(list[4]["inputSchema"]["required"], json!(["instance_id"]));
        assert_eq!(
            list[1]["inputSchema"]["properties"]["include_history"]["type"],
            json!("boolean")
        );
        assert_eq!(
            list[1]["inputSchema"]["properties"]["include_history"]["default"],
            json!(false)
        );
    }

    #[test]
    fn tool_result_is_the_success_envelope() {
        let payload = json!({"instances": []});
        let envelope = tool_result(payload.clone());
        assert_eq!(
            envelope.as_object().map(|o| o.len()),
            Some(4),
            "success envelope must have exactly four keys"
        );
        assert_eq!(envelope["resultType"], json!("complete"));
        assert_eq!(envelope["isError"], json!(false));
        assert_eq!(envelope["content"][0]["type"], json!("text"));
        assert_eq!(
            envelope["content"][0]["text"],
            json!(serde_json::to_string(&payload).expect("payload serializes"))
        );
        assert_eq!(envelope["structuredContent"], payload);
    }

    #[test]
    fn tool_error_is_the_failure_envelope() {
        let envelope = tool_error("boom");
        assert_eq!(
            envelope.as_object().map(|o| o.len()),
            Some(3),
            "failure envelope must have exactly three keys"
        );
        assert_eq!(envelope["resultType"], json!("complete"));
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(envelope["content"][0]["type"], json!("text"));
        assert_eq!(envelope["content"][0]["text"], json!("boom"));
        assert!(envelope.get("structuredContent").is_none());
    }

    #[test]
    fn json_error_without_id_uses_null_and_omits_data() {
        let body = json_error(None, -32601, "Method not found", None);
        assert_eq!(body["jsonrpc"], json!("2.0"));
        assert_eq!(body["id"], Value::Null);
        assert_eq!(body["error"]["code"], json!(-32601));
        assert_eq!(body["error"]["message"], json!("Method not found"));
        assert!(body["error"].get("data").is_none());
    }

    #[test]
    fn json_error_keeps_the_id_and_appends_data() {
        let body = json_error(
            Some(json!(7)),
            -32022,
            "Unsupported protocol version",
            Some(json!({"requested": "x"})),
        );
        assert_eq!(body["id"], json!(7));
        assert_eq!(body["error"]["code"], json!(-32022));
        assert_eq!(body["error"]["data"]["requested"], json!("x"));
    }

    #[test]
    fn server_info_and_meta_carry_the_version() {
        assert_eq!(
            server_info("development"),
            json!({"name": "ytray", "version": "development"})
        );
        assert_eq!(
            server_meta("1.2.3"),
            json!({"io.modelcontextprotocol/serverInfo": {"name": "ytray", "version": "1.2.3"}})
        );
    }

    #[test]
    fn result_without_modern_flag_keeps_the_result_untouched() {
        let body = result(json!(1), json!({"ok": true}), false, "development");
        assert_eq!(body["jsonrpc"], json!("2.0"));
        assert_eq!(body["id"], json!(1));
        assert_eq!(body["result"], json!({"ok": true}));
        assert!(body["result"].get("resultType").is_none());
        assert!(body["result"].get("_meta").is_none());
    }

    #[test]
    fn modern_result_adds_result_type_and_meta() {
        let body = result(json!(2), json!({"ok": true}), true, "development");
        assert_eq!(body["result"]["resultType"], json!("complete"));
        assert_eq!(
            body["result"]["_meta"],
            json!({"io.modelcontextprotocol/serverInfo": {"name": "ytray", "version": "development"}})
        );
    }

    #[test]
    fn modern_result_never_overwrites_existing_fields() {
        let body = result(
            json!(3),
            json!({"resultType": "partial", "_meta": {"custom": true}}),
            true,
            "development",
        );
        assert_eq!(body["result"]["resultType"], json!("partial"));
        assert_eq!(body["result"]["_meta"], json!({"custom": true}));
    }

    #[test]
    fn modern_result_leaves_a_non_object_result_untouched() {
        let body = result(json!(4), json!([]), true, "development");
        assert_eq!(body["result"], json!([]));
    }

    #[test]
    fn validate_arguments_accepts_whitelisted_keys() {
        let arguments = argument_map(&[("include_history", json!(true))]);
        assert_eq!(validate_arguments(&arguments, &["include_history"]), None);
    }

    #[test]
    fn validate_arguments_rejects_unknown_keys() {
        let arguments = argument_map(&[("foo", json!(1))]);
        assert_eq!(
            validate_arguments(&arguments, &["include_history"]),
            Some("unexpected argument: foo".to_string())
        );
    }

    #[test]
    fn validate_arguments_reports_a_deterministic_unknown_key() {
        let arguments = argument_map(&[("zebra", json!(1)), ("foo", json!(2)), ("bar", json!(3))]);
        assert_eq!(
            validate_arguments(&arguments, &[]),
            Some("unexpected argument: bar".to_string())
        );
    }

    #[test]
    fn optional_bool_reads_booleans() {
        let arguments = argument_map(&[
            ("include_history", json!(true)),
            ("use_proxy", json!(false)),
        ]);
        assert_eq!(optional_bool(&arguments, "include_history"), Ok(Some(true)));
        assert_eq!(optional_bool(&arguments, "use_proxy"), Ok(Some(false)));
    }

    #[test]
    fn optional_bool_rejects_non_booleans() {
        let arguments = argument_map(&[("include_history", json!("yes"))]);
        assert_eq!(
            optional_bool(&arguments, "include_history"),
            Err("include_history must be a boolean".to_string())
        );
    }

    #[test]
    fn optional_bool_rejects_numbers() {
        let arguments = argument_map(&[("use_proxy", json!(1))]);
        assert_eq!(
            optional_bool(&arguments, "use_proxy"),
            Err("use_proxy must be a boolean".to_string())
        );
    }

    #[test]
    fn optional_bool_returns_none_for_missing_arguments() {
        let arguments = argument_map(&[]);
        assert_eq!(optional_bool(&arguments, "include_history"), Ok(None));
    }

    #[test]
    fn optional_string_reads_non_empty_strings() {
        let arguments = argument_map(&[("instance_id", json!("abc"))]);
        assert_eq!(
            optional_string(&arguments, "instance_id"),
            Ok(Some("abc".to_string()))
        );
    }

    #[test]
    fn optional_string_rejects_empty_and_blank_strings() {
        let empty = argument_map(&[("url", json!(""))]);
        assert_eq!(
            optional_string(&empty, "url"),
            Err("url must be a non-empty string".to_string())
        );
        let blank = argument_map(&[("instance_id", json!("   "))]);
        assert_eq!(
            optional_string(&blank, "instance_id"),
            Err("instance_id must be a non-empty string".to_string())
        );
    }

    #[test]
    fn optional_string_rejects_non_strings() {
        let arguments = argument_map(&[("runtime_id", json!(42))]);
        assert_eq!(
            optional_string(&arguments, "runtime_id"),
            Err("runtime_id must be a non-empty string".to_string())
        );
    }

    #[test]
    fn optional_string_returns_none_for_missing_arguments() {
        let arguments = argument_map(&[]);
        assert_eq!(optional_string(&arguments, "instance_id"), Ok(None));
    }

    #[test]
    fn allowed_start_urls_are_accepted() {
        assert!(is_allowed_start_url("http://x"));
        assert!(is_allowed_start_url("https://x"));
        assert!(is_allowed_start_url("chrome://settings"));
        assert!(is_allowed_start_url("about:blank"));
        assert!(is_allowed_start_url("HTTP://X"));
    }

    #[test]
    fn forbidden_start_urls_are_rejected() {
        assert!(!is_allowed_start_url("ftp://x"));
        assert!(!is_allowed_start_url("http://"));
        assert!(!is_allowed_start_url("file:///x"));
        assert!(!is_allowed_start_url(""));
        assert!(!is_allowed_start_url("javascript:alert(1)"));
    }

    #[test]
    fn overlong_start_urls_are_rejected() {
        let long = format!("http://{}", "a".repeat(2048));
        assert!(!is_allowed_start_url(&long));
        let ok = format!("http://{}", "a".repeat(2040));
        assert!(is_allowed_start_url(&ok));
    }

    #[test]
    fn decode_header_passes_plain_values_through() {
        assert_eq!(decode_header(None), None);
        assert_eq!(
            decode_header(Some("tools/call")),
            Some("tools/call".to_string())
        );
    }

    #[test]
    fn decode_header_decodes_base64_values() {
        assert_eq!(
            decode_header(Some("=?base64?aGk=?=")),
            Some("hi".to_string())
        );
        assert_eq!(
            decode_header(Some("=?base64?dG9vbHMvY2FsbA==?=")),
            Some("tools/call".to_string())
        );
    }

    #[test]
    fn decode_header_rejects_invalid_base64() {
        assert_eq!(decode_header(Some("=?base64?zz?=")), None);
    }

    #[test]
    fn modern_requests_are_detected_by_body_or_header() {
        let params = json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}});
        assert!(is_modern(Some(&params), None));
        assert!(is_modern(None, Some("2026-07-28")));
        assert!(!is_modern(None, Some("2025-11-25")));
        assert!(!is_modern(None, None));
        assert!(!is_modern(Some(&json!({})), None));
    }

    #[test]
    fn modern_validation_rejects_mismatched_versions() {
        let params = json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}});
        let error = validate_modern(
            Some(&params),
            Some("2025-11-25"),
            Some("tools/list"),
            None,
            "tools/list",
        )
        .expect("version mismatch must fail");
        assert_eq!(error.code, -32020);
        assert_eq!(error.message, "MCP request headers do not match the body");
        assert_eq!(error.data, None);
    }

    #[test]
    fn modern_validation_rejects_unsupported_versions() {
        let params = json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2025-11-25"}});
        let error = validate_modern(
            Some(&params),
            Some("2025-11-25"),
            Some("tools/list"),
            None,
            "tools/list",
        )
        .expect("legacy version must fail");
        assert_eq!(error.code, -32022);
        assert_eq!(error.message, "Unsupported protocol version");
        let data = error.data.expect("data must be present");
        assert_eq!(
            data["supported"],
            json!(["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"])
        );
        assert_eq!(data["requested"], json!("2025-11-25"));
    }

    #[test]
    fn modern_validation_requires_client_capabilities() {
        let params = json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}});
        let error = validate_modern(
            Some(&params),
            Some("2026-07-28"),
            Some("tools/list"),
            None,
            "tools/list",
        )
        .expect("missing clientCapabilities must fail");
        assert_eq!(error.code, -32602);
        assert_eq!(
            error.message,
            "Modern MCP requests require clientCapabilities metadata"
        );
    }

    #[test]
    fn modern_validation_requires_a_matching_method_header() {
        let params = json!({
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        });
        let error = validate_modern(
            Some(&params),
            Some("2026-07-28"),
            Some("tools/call"),
            None,
            "tools/list",
        )
        .expect("method mismatch must fail");
        assert_eq!(error.code, -32020);
        assert_eq!(error.message, "Mcp-Method header does not match the body");
    }

    #[test]
    fn modern_validation_requires_a_matching_tool_name_header() {
        let params = json!({
            "name": "focus_browser_instance",
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        });
        let error = validate_modern(
            Some(&params),
            Some("2026-07-28"),
            Some("tools/call"),
            Some("=?base64?c3RvcB9jaGVjaw==?="),
            "tools/call",
        )
        .expect("tool name mismatch must fail");
        assert_eq!(error.code, -32020);
        assert_eq!(
            error.message,
            "Mcp-Name header does not match the tool name"
        );
    }

    #[test]
    fn modern_validation_accepts_a_matching_base64_tool_name_header() {
        let params = json!({
            "name": "tools/call",
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        });
        assert_eq!(
            validate_modern(
                Some(&params),
                Some("2026-07-28"),
                Some("tools/call"),
                Some("=?base64?dG9vbHMvY2FsbA==?="),
                "tools/call",
            ),
            None
        );
    }

    #[test]
    fn modern_validation_accepts_a_well_formed_request() {
        let params = json!({
            "name": "list_browser_runtimes",
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {"roots": {}}
            }
        });
        assert_eq!(
            validate_modern(
                Some(&params),
                Some("2026-07-28"),
                Some("tools/call"),
                Some("list_browser_runtimes"),
                "tools/call",
            ),
            None
        );
    }

    #[test]
    fn supported_versions_lists_modern_first() {
        assert_eq!(
            supported_versions(),
            vec!["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"]
        );
    }

    #[test]
    fn initialize_version_selection_follows_the_contract() {
        assert_eq!(
            selected_initialize_version(Some("2025-06-18")),
            "2025-06-18"
        );
        assert_eq!(
            selected_initialize_version(Some("2025-03-26")),
            "2025-03-26"
        );
        assert_eq!(
            selected_initialize_version(Some("2025-11-25")),
            "2025-11-25"
        );
        assert_eq!(
            selected_initialize_version(Some("1999-01-01")),
            "2025-11-25"
        );
        assert_eq!(
            selected_initialize_version(Some("2026-07-28")),
            "2025-11-25"
        );
        assert_eq!(selected_initialize_version(None), "2025-11-25");
    }
}
