use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::config::{GovernanceConfig, ShieldConfig};
use crate::error::{Result, ShieldError};
use crate::git::GitRepo;
use crate::governance::gate::GovernanceGate;

const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];
const MAX_MCP_LINE_BYTES: usize = 16 * 1024 * 1024;
const SHRINK_LINE_THRESHOLD: usize = 64 * 1024;
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

pub fn run_governance_mcp(root_override: Option<&Path>) -> Result<()> {
    let root = resolve_root(root_override)?;
    let gov_path = resolve_governance_config_path(&root)?;
    let config = GovernanceConfig::load(&gov_path)?;
    let rotation_override = parse_rotation_override()?;
    let gate = GovernanceGate::new(root, config, rotation_override)?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_stdio(&gate, stdin.lock(), stdout.lock())
}

pub fn serve_stdio<R: BufRead, W: Write>(
    gate: &GovernanceGate,
    mut reader: R,
    mut writer: W,
) -> Result<()> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if buf.capacity() > SHRINK_LINE_THRESHOLD {
            buf.shrink_to(SHRINK_LINE_THRESHOLD);
        }
        let Some(oversized) = read_bounded_line(&mut reader, &mut buf, MAX_MCP_LINE_BYTES)? else {
            break;
        };
        if oversized {
            write_response(
                &mut writer,
                &jsonrpc_error(
                    Value::Null,
                    PARSE_ERROR,
                    format!("Parse error: request exceeds {MAX_MCP_LINE_BYTES} bytes"),
                ),
            )?;
            continue;
        }
        let line = match std::str::from_utf8(&buf) {
            Ok(text) => text,
            Err(err) => {
                write_response(
                    &mut writer,
                    &jsonrpc_error(
                        Value::Null,
                        PARSE_ERROR,
                        format!("Parse error: invalid UTF-8: {err}"),
                    ),
                )?;
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }

        if let Some(response) = handle_line(gate, line) {
            write_response(&mut writer, &response)?;
        }
    }
    Ok(())
}

/// Reads up to `limit` bytes until `'\n'` or EOF.
/// Returns `Ok(None)` at clean EOF, `Ok(Some(false))` for a complete line within `limit`,
/// or `Ok(Some(true))` after draining an oversized line through its newline/EOF.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> io::Result<Option<bool>> {
    let mut oversized = false;
    let mut read_any = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if read_any { Some(oversized) } else { None });
        }
        read_any = true;
        let (chunk, done) = match available.iter().position(|&b| b == b'\n') {
            Some(idx) => (&available[..=idx], true),
            None => (available, false),
        };
        let consumed = chunk.len();
        if !oversized {
            if buf.len().saturating_add(consumed) > limit {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(chunk);
            }
        }
        reader.consume(consumed);
        if done {
            return Ok(Some(oversized));
        }
    }
}

fn resolve_root(root_override: Option<&Path>) -> Result<PathBuf> {
    if let Some(root) = root_override {
        return Ok(root.to_path_buf());
    }
    if let Some(env_root) = std::env::var_os("GOVERNANCE_ROOT").filter(|val| !val.is_empty()) {
        return Ok(PathBuf::from(env_root));
    }
    let cwd = std::env::current_dir()?;
    Ok(GitRepo::discover(&cwd)
        .ok()
        .map_or(cwd, |repo| repo.toplevel))
}

fn resolve_governance_config_path(root: &Path) -> Result<PathBuf> {
    if let Some(shield) = ShieldConfig::load_optional(root)? {
        return shield.governance.resolve_config_path(root);
    }
    Ok(root.join(".agents").join("governance.toml"))
}

fn parse_rotation_override() -> Result<Option<u64>> {
    let raw = match std::env::var("GOVERNANCE_ROTATION_SECONDS") {
        Ok(val) => val,
        Err(std::env::VarError::NotPresent) => return Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(ShieldError::Config(
                "GOVERNANCE_ROTATION_SECONDS must be valid UTF-8".to_owned(),
            ));
        }
    };
    let secs = raw.trim().parse::<u64>().map_err(|err| {
        ShieldError::Config(format!(
            "invalid GOVERNANCE_ROTATION_SECONDS value {raw:?}: {err}"
        ))
    })?;
    if secs == 0 {
        return Err(ShieldError::Config(
            "GOVERNANCE_ROTATION_SECONDS must be greater than 0".to_owned(),
        ));
    }
    Ok(Some(secs))
}

fn handle_line(gate: &GovernanceGate, line: &str) -> Option<Value> {
    let value: Value = match serde_json::from_str(line) {
        Ok(parsed) => parsed,
        Err(err) => {
            return Some(jsonrpc_error(
                Value::Null,
                PARSE_ERROR,
                format!("Parse error: {err}"),
            ));
        }
    };

    let Some(obj) = value.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request: expected JSON object".to_owned(),
        ));
    };
    let id = obj.get("id").cloned();

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return id.map(|req_id| {
            jsonrpc_error(
                req_id,
                INVALID_REQUEST,
                "Invalid Request: missing string method".to_owned(),
            )
        });
    };

    // Ignore all JSON-RPC notifications (messages without an "id" field).
    let req_id = id?;

    let response = match method {
        "initialize" => {
            let requested = obj
                .get("params")
                .and_then(Value::as_object)
                .and_then(|params| params.get("protocolVersion"))
                .and_then(Value::as_str);
            let protocol_version = requested
                .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            jsonrpc_ok(
                req_id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "governance",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
        }
        "ping" => jsonrpc_ok(req_id, json!({})),
        "tools/list" => jsonrpc_ok(req_id, json!({ "tools": tool_definitions(gate) })),
        "tools/call" => handle_tool_call(gate, req_id, obj.get("params")),
        _ => jsonrpc_error(
            req_id,
            METHOD_NOT_FOUND,
            format!("Method not found: {method}"),
        ),
    };
    Some(response)
}

fn handle_tool_call(gate: &GovernanceGate, id: Value, params: Option<&Value>) -> Value {
    let Some(params_obj) = params.and_then(Value::as_object) else {
        return jsonrpc_error(
            id,
            INVALID_PARAMS,
            "Invalid params: expected params object".to_owned(),
        );
    };
    let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(
            id,
            INVALID_PARAMS,
            "Invalid params: missing string 'name'".to_owned(),
        );
    };

    let empty = Map::new();
    let args = match params_obj.get("arguments") {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(map)) => map,
        Some(_) => {
            return jsonrpc_error(
                id,
                INVALID_PARAMS,
                "Invalid params: 'arguments' must be an object".to_owned(),
            );
        }
    };

    let result = match name {
        "get_docs" => {
            let Some(tier) = required_str(args, "tier") else {
                return invalid_param(id, "tier");
            };
            gate.get_docs(tier, None)
        }
        "get_file" => {
            let Some(path) = required_str(args, "path") else {
                return invalid_param(id, "path");
            };
            let receipt_key = match optional_str(args, "ReceiptKey") {
                Ok(val) => val,
                Err(msg) => return jsonrpc_error(id, INVALID_PARAMS, msg),
            };
            gate.get_file(path, receipt_key, None)
        }
        "patch_file" => {
            let Some(path) = required_str(args, "path") else {
                return invalid_param(id, "path");
            };
            let Some(old_string) = required_str(args, "old_string") else {
                return invalid_param(id, "old_string");
            };
            let Some(new_string) = required_str(args, "new_string") else {
                return invalid_param(id, "new_string");
            };
            let edit_key = match optional_str(args, "EditKey") {
                Ok(val) => val,
                Err(msg) => return jsonrpc_error(id, INVALID_PARAMS, msg),
            };
            gate.patch_file(path, old_string, new_string, edit_key, None)
        }
        "locate" => {
            let Some(pattern) = required_str(args, "pattern") else {
                return invalid_param(id, "pattern");
            };
            let under = match optional_str(args, "under") {
                Ok(val) => val,
                Err(msg) => return jsonrpc_error(id, INVALID_PARAMS, msg),
            };
            gate.locate(pattern, under.unwrap_or("")).map(|hits| {
                if hits.is_empty() {
                    "no file matches; that is not evidence of anything".to_owned()
                } else {
                    hits.join("\n")
                }
            })
        }
        "find_files" => {
            let Some(glob) = required_str(args, "glob") else {
                return invalid_param(id, "glob");
            };
            gate.find_files(glob).map(|paths| {
                if paths.is_empty() {
                    "no file matches".to_owned()
                } else {
                    paths.join("\n")
                }
            })
        }
        other => {
            return jsonrpc_error(id, INVALID_PARAMS, format!("Unknown tool: {other}"));
        }
    };

    match result {
        Ok(text) => jsonrpc_ok(
            id,
            json!({
                "content": [{ "type": "text", "text": text }]
            }),
        ),
        Err(ShieldError::Gate(msg)) => jsonrpc_ok(
            id,
            json!({
                "content": [{ "type": "text", "text": format!("REFUSED: {msg}") }],
                "isError": true
            }),
        ),
        Err(err) => jsonrpc_ok(
            id,
            json!({
                "content": [{ "type": "text", "text": format!("REFUSED: {err}") }],
                "isError": true
            }),
        ),
    }
}

fn tool_definitions(gate: &GovernanceGate) -> Value {
    let tiers = gate.tier_names();
    let mut tier_schema = Map::new();
    tier_schema.insert("type".to_owned(), Value::String("string".to_owned()));
    let tier_desc = if tiers.is_empty() {
        "Governance tier name.".to_owned()
    } else {
        format!("Governance tier name (configured: {}).", tiers.join(", "))
    };
    tier_schema.insert("description".to_owned(), Value::String(tier_desc));
    if !tiers.is_empty() {
        tier_schema.insert(
            "enum".to_owned(),
            Value::Array(
                tiers
                    .iter()
                    .map(|name| Value::String((*name).to_owned()))
                    .collect(),
            ),
        );
    }

    let get_file_desc = if gate.has_source_rules() {
        "Read a governed file using a ReceiptKey (returning an EditKey for writable tiers), or read a source_rules reference file without a ReceiptKey to mark it read for patch_file."
    } else {
        "Read a governed file using a ReceiptKey and receive an EditKey for writable tiers."
    };

    let patch_file_desc = if gate.has_source_rules() {
        "Apply a unique exact-string replacement to a writable governed file using an EditKey. Enforces source_rules unread-source checks before writing."
    } else {
        "Apply a unique exact-string replacement to a writable governed file using an EditKey."
    };

    json!([
        {
            "name": "get_docs",
            "description": "Read the governing documents for a governance tier and receive a ReceiptKey.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tier": Value::Object(tier_schema)
                },
                "required": ["tier"]
            }
        },
        {
            "name": "get_file",
            "description": get_file_desc,
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Repository-relative path to the governed or source_rules file."
                    },
                    "ReceiptKey": {
                        "type": "string",
                        "description": "Read-receipt key returned by get_docs for the file's tier (optional for source_rules read-only sources or when gate is OPEN)."
                    }
                },
                "required": ["path"]
            }
        },
        {
            "name": "patch_file",
            "description": patch_file_desc,
            "annotations": { "readOnlyHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Repository-relative path to the governed file."
                    },
                    "old_string": {
                        "type": "string",
                        "description": "Exact existing text to replace (empty only when creating a new file)."
                    },
                    "new_string": {
                        "type": "string",
                        "description": "Replacement text."
                    },
                    "EditKey": {
                        "type": "string",
                        "description": "Edit key returned by get_file or the previous patch_file call (optional only when gate is OPEN)."
                    }
                },
                "required": ["path", "old_string", "new_string"]
            }
        },
        {
            "name": "locate",
            "description": "Search repository files by regular expression and return matching paths only.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Regular expression pattern to match."
                    },
                    "under": {
                        "type": "string",
                        "description": "Optional repository-relative path prefix to scope the search (empty or '.' searches from repo root)."
                    }
                },
                "required": ["pattern"]
            }
        },
        {
            "name": "find_files",
            "description": "List repository files matching a repository-relative glob pattern.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "glob": {
                        "type": "string",
                        "description": "Repository-relative glob pattern."
                    }
                },
                "required": ["glob"]
            }
        }
    ])
}

fn required_str<'a>(args: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str)
}

fn optional_str<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> std::result::Result<Option<&'a str>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("Invalid params: '{name}' must be a string")),
    }
}

fn invalid_param(id: Value, name: &str) -> Value {
    jsonrpc_error(
        id,
        INVALID_PARAMS,
        format!("Invalid params: missing or non-string '{name}'"),
    )
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn write_response<W: Write>(writer: &mut W, response: &Value) -> Result<()> {
    let encoded = serde_json::to_string(response)?;
    writer.write_all(encoded.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}
