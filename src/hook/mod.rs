mod guards;

use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::cli::{HarnessArg, HookGuard};
use crate::config::Harness;
use crate::error::Result;

const MAX_HOOK_STDIN_BYTES: u64 = 16 * 1024 * 1024;

const READ_ONLY_ERROR_MARKERS: &[&str] = &[
    "Read-only file system",
    "Permission denied",
    "EROFS",
    "EACCES",
];

#[derive(Debug, Clone)]
pub(crate) struct HookInput {
    pub harness: Harness,
    pub cwd: PathBuf,
    pub tool_cwd: Option<PathBuf>,
    pub shell_command: Option<String>,
    pub file_path: Option<String>,
    pub mcp_target: Option<(String, String)>,
    pub mcp_bundle_path: Option<String>,
    pub stop_hook_active: bool,
    pub termination_reason: Option<String>,
    pub tool_failed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GuardOutcome {
    Allow,
    Deny(String),
    Context(String),
}

pub fn run_hook(guard: HookGuard, harness_override: Option<HarnessArg>) -> Result<()> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MAX_HOOK_STDIN_BYTES)
        .read_to_end(&mut bytes)?;
    let Ok(stdin_json) = String::from_utf8(bytes) else {
        return Ok(());
    };
    let process_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let output = handle_hook_str(guard, harness_override, &stdin_json, &process_cwd);
    if !output.is_empty() {
        println!("{output}");
    }
    Ok(())
}

pub fn handle_hook_str(
    guard: HookGuard,
    harness_override: Option<HarnessArg>,
    stdin_json: &str,
    process_cwd: &Path,
) -> String {
    if stdin_json.trim().is_empty() {
        return String::new();
    }
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(stdin_json) else {
        return String::new();
    };

    let input = normalize_input(harness_override, &obj, process_cwd);
    let outcome = guards::evaluate(guard, &input);
    format_outcome(input.harness, guard, outcome)
}

fn detect_harness(override_arg: Option<HarnessArg>, obj: &Map<String, Value>) -> Harness {
    if let Some(arg) = override_arg {
        return match arg {
            HarnessArg::Claude => Harness::Claude,
            HarnessArg::Gemini => Harness::Gemini,
            HarnessArg::Antigravity => Harness::Antigravity,
        };
    }

    if obj.contains_key("hookEventName")
        || obj.contains_key("toolCall")
        || obj.contains_key("conversationId")
    {
        return Harness::Antigravity;
    }

    if let Some(event) = obj.get("hook_event_name").and_then(Value::as_str)
        && matches!(event, "BeforeTool" | "AfterTool" | "AfterAgent")
    {
        return Harness::Gemini;
    }

    if let Some(tool) = obj.get("tool_name").and_then(Value::as_str)
        && (matches!(tool, "run_shell_command" | "write_file" | "replace")
            || (tool.starts_with("mcp_") && !tool.starts_with("mcp__")))
    {
        return Harness::Gemini;
    }

    Harness::Claude
}

fn normalize_input(
    harness_override: Option<HarnessArg>,
    obj: &Map<String, Value>,
    process_cwd: &Path,
) -> HookInput {
    let harness = detect_harness(harness_override, obj);
    let cwd = extract_cwd(obj, process_cwd);
    let hook_event_name = obj
        .get("hook_event_name")
        .and_then(non_empty_str)
        .map(ToOwned::to_owned);

    let tool_call = obj.get("toolCall").and_then(Value::as_object);
    let tool_call_args = tool_call
        .and_then(|tc| tc.get("args"))
        .and_then(Value::as_object);
    let tool_input = obj.get("tool_input").and_then(Value::as_object);

    let tool_name = match harness {
        Harness::Antigravity => tool_call
            .and_then(|tc| tc.get("name"))
            .and_then(non_empty_str)
            .or_else(|| obj.get("tool_name").and_then(non_empty_str)),
        Harness::Claude | Harness::Gemini => obj.get("tool_name").and_then(non_empty_str),
    }
    .map(ToOwned::to_owned);

    let shell_command = match harness {
        Harness::Antigravity => tool_call_args
            .and_then(|a| a.get("CommandLine"))
            .and_then(Value::as_str)
            .or_else(|| {
                tool_input
                    .and_then(|a| a.get("command"))
                    .and_then(Value::as_str)
            }),
        Harness::Claude | Harness::Gemini => tool_input
            .and_then(|a| a.get("command"))
            .and_then(Value::as_str),
    }
    .map(ToOwned::to_owned);

    let file_path = match harness {
        Harness::Antigravity => {
            first_non_empty_key(tool_call_args, &["Path", "TargetFile", "file_path", "path"])
                .or_else(|| {
                    first_non_empty_key(tool_input, &["file_path", "notebook_path", "path"])
                })
        }
        Harness::Claude | Harness::Gemini => {
            first_non_empty_key(tool_input, &["file_path", "notebook_path", "path"])
        }
    };

    let tool_cwd = match harness {
        Harness::Antigravity => first_non_empty_key(tool_call_args, &["Cwd", "cwd"])
            .or_else(|| first_non_empty_key(tool_input, &["dir_path", "cwd"]))
            .map(PathBuf::from),
        Harness::Gemini => first_non_empty_key(tool_input, &["dir_path", "cwd"]).map(PathBuf::from),
        Harness::Claude => first_non_empty_key(tool_input, &["cwd"]).map(PathBuf::from),
    };

    let mcp_target = extract_mcp_target(harness, tool_name.as_deref(), tool_call_args);
    let mcp_bundle_path = extract_mcp_bundle_path(harness, tool_call_args, tool_input);

    let stop_hook_active = match harness {
        Harness::Antigravity => obj
            .get("continuationActive")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        Harness::Claude | Harness::Gemini => obj
            .get("stop_hook_active")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };

    let termination_reason = obj
        .get("terminationReason")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let tool_failed = detect_tool_failed(harness, hook_event_name.as_deref(), obj);

    HookInput {
        harness,
        cwd,
        tool_cwd,
        shell_command,
        file_path,
        mcp_target,
        mcp_bundle_path,
        stop_hook_active,
        termination_reason,
        tool_failed,
    }
}

fn extract_cwd(obj: &Map<String, Value>, process_cwd: &Path) -> PathBuf {
    if let Some(s) = obj.get("cwd").and_then(non_empty_str) {
        return PathBuf::from(s);
    }
    if let Some(s) = obj
        .get("workspacePaths")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(non_empty_str)
    {
        return PathBuf::from(s);
    }
    process_cwd.to_path_buf()
}

fn extract_mcp_target(
    harness: Harness,
    tool_name: Option<&str>,
    tool_call_args: Option<&Map<String, Value>>,
) -> Option<(String, String)> {
    let name = tool_name?;
    match harness {
        Harness::Antigravity => {
            if name == "call_mcp_tool" {
                let args = tool_call_args?;
                let server = args.get("ServerName").and_then(non_empty_str)?;
                let tool = args.get("ToolName").and_then(non_empty_str)?;
                return Some((server.to_owned(), tool.to_owned()));
            }
            None
        }
        Harness::Claude => parse_claude_mcp(name),
        Harness::Gemini => parse_gemini_mcp(name),
    }
}

fn parse_claude_mcp(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server.to_owned(), tool.to_owned()))
}

fn extract_mcp_bundle_path(
    harness: Harness,
    tool_call_args: Option<&Map<String, Value>>,
    tool_input: Option<&Map<String, Value>>,
) -> Option<String> {
    match harness {
        Harness::Antigravity => tool_call_args
            .and_then(|a| a.get("Arguments"))
            .and_then(Value::as_object)
            .and_then(|args| args.get("bundle"))
            .and_then(non_empty_str)
            .map(ToOwned::to_owned),
        Harness::Claude | Harness::Gemini => tool_input
            .and_then(|a| a.get("bundle"))
            .and_then(non_empty_str)
            .map(ToOwned::to_owned),
    }
}

fn parse_gemini_mcp(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("mcp_")?;
    for known in ["git-gate", "governance"] {
        if let Some(tool) = rest.strip_prefix(known).and_then(|r| r.strip_prefix('_'))
            && !tool.is_empty()
        {
            return Some((known.to_owned(), tool.to_owned()));
        }
    }
    let (server, tool) = rest.rsplit_once('_')?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server.to_owned(), tool.to_owned()))
}

fn detect_tool_failed(
    harness: Harness,
    hook_event_name: Option<&str>,
    obj: &Map<String, Value>,
) -> bool {
    match harness {
        Harness::Claude => {
            hook_event_name == Some("PostToolUseFailure") || is_non_empty_value(obj.get("error"))
        }
        Harness::Gemini => {
            if is_non_empty_value(obj.get("error")) {
                return true;
            }
            let Some(resp) = obj.get("tool_response").and_then(Value::as_object) else {
                return false;
            };
            if is_non_empty_value(resp.get("error")) {
                return true;
            }
            if resp.get("success").and_then(Value::as_bool) == Some(false) {
                return true;
            }
            if resp.get("success").and_then(Value::as_bool) == Some(true) {
                return false;
            }
            for key in ["stderr", "output"] {
                if let Some(text) = resp.get(key).and_then(Value::as_str)
                    && READ_ONLY_ERROR_MARKERS
                        .iter()
                        .any(|marker| text.contains(marker))
                {
                    return true;
                }
            }
            false
        }
        Harness::Antigravity => false,
    }
}

fn first_non_empty_key(map: Option<&Map<String, Value>>, keys: &[&str]) -> Option<String> {
    let map = map?;
    for key in keys {
        if let Some(s) = map.get(*key).and_then(non_empty_str) {
            return Some(s.to_owned());
        }
    }
    None
}

fn non_empty_str(val: &Value) -> Option<&str> {
    val.as_str().filter(|s| !s.is_empty())
}

fn is_non_empty_value(opt: Option<&Value>) -> bool {
    match opt {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Number(_)) => true,
    }
}

fn format_outcome(harness: Harness, guard: HookGuard, outcome: GuardOutcome) -> String {
    match harness {
        Harness::Claude => format_claude(guard, outcome),
        Harness::Gemini => format_gemini(guard, outcome),
        Harness::Antigravity => format_antigravity(guard, outcome),
    }
}

fn format_claude(guard: HookGuard, outcome: GuardOutcome) -> String {
    let value = match (guard, outcome) {
        (_, GuardOutcome::Allow) => return String::new(),
        (HookGuard::StopVerify, GuardOutcome::Deny(reason)) => {
            json!({
                "decision": "block",
                "reason": reason
            })
        }
        (_, GuardOutcome::Deny(reason)) => {
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": reason
                }
            })
        }
        (HookGuard::GovernedErr, GuardOutcome::Context(text)) => {
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "PostToolUseFailure",
                    "additionalContext": text
                }
            })
        }
        (HookGuard::SessionStart, GuardOutcome::Context(text)) => {
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "SessionStart",
                    "additionalContext": text
                }
            })
        }
        (_, GuardOutcome::Context(_)) => return String::new(),
    };
    serde_json::to_string(&value).unwrap_or_default()
}

fn format_gemini(guard: HookGuard, outcome: GuardOutcome) -> String {
    let value = match (guard, outcome) {
        (
            HookGuard::NoStash
            | HookGuard::NoNoverify
            | HookGuard::VerifyGate
            | HookGuard::GovernedWrite
            | HookGuard::SpecGate,
            GuardOutcome::Allow,
        ) => json!({ "decision": "allow" }),
        (
            HookGuard::StopVerify | HookGuard::GovernedErr | HookGuard::SessionStart,
            GuardOutcome::Allow,
        ) => json!({}),
        (_, GuardOutcome::Deny(reason)) => {
            json!({
                "decision": "deny",
                "reason": reason
            })
        }
        (_, GuardOutcome::Context(text)) => {
            json!({
                "hookSpecificOutput": {
                    "additionalContext": text
                }
            })
        }
    };
    serde_json::to_string(&value).unwrap_or_default()
}

fn format_antigravity(guard: HookGuard, outcome: GuardOutcome) -> String {
    let value = match (guard, outcome) {
        (
            HookGuard::NoStash
            | HookGuard::NoNoverify
            | HookGuard::VerifyGate
            | HookGuard::GovernedWrite
            | HookGuard::SpecGate
            | HookGuard::StopVerify,
            GuardOutcome::Allow,
        ) => json!({ "decision": "allow" }),
        (HookGuard::SessionStart | HookGuard::GovernedErr, GuardOutcome::Allow) => json!({}),
        (HookGuard::StopVerify, GuardOutcome::Deny(reason)) => {
            json!({
                "decision": "continue",
                "reason": reason
            })
        }
        (_, GuardOutcome::Deny(reason)) => {
            json!({
                "decision": "deny",
                "reason": reason
            })
        }
        (HookGuard::SessionStart, GuardOutcome::Context(text)) => {
            json!({
                "injectSteps": [{
                    "systemMessage": {
                        "systemMessage": text
                    }
                }]
            })
        }
        (_, GuardOutcome::Context(_)) => json!({}),
    };
    serde_json::to_string(&value).unwrap_or_default()
}
