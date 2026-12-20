use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::config::{Harness, ShieldConfig};
use crate::error::{Result, ShieldError};

pub const MANAGED_HOOK_PREFIX: &str = "ananas-shield hook ";
const ANTIGRAVITY_KEY: &str = "ananas-shield";
const GOVERNANCE_SERVER_KEY: &str = "governance";
const GEMINI_CONTEXT_FILES: &[&str] = &["AGENTS.md", "GEMINI.md"];

pub fn merge_claude_settings(
    existing: Option<&str>,
    cfg: &ShieldConfig,
    gov_enabled: bool,
) -> Result<Option<String>> {
    let mut root = parse_root_object(existing, ".claude/settings.json")?;
    let desired = if cfg.harnesses.contains(&Harness::Claude) {
        build_claude_hooks(cfg, gov_enabled)
    } else {
        BTreeMap::new()
    };
    prune_and_append_hooks(&mut root, desired, ".claude/settings.json")?;
    canonicalize_and_format(root)
}

pub fn merge_gemini_settings(
    existing: Option<&str>,
    cfg: &ShieldConfig,
    gov_enabled: bool,
) -> Result<Option<String>> {
    let mut root = parse_root_object(existing, ".gemini/settings.json")?;
    let enabled = cfg.harnesses.contains(&Harness::Gemini);

    if enabled {
        ensure_gemini_context_files(&mut root)?;
    } else {
        prune_gemini_context_files(&mut root)?;
    }

    let desired = if enabled {
        build_gemini_hooks(cfg, gov_enabled)
    } else {
        BTreeMap::new()
    };
    prune_and_append_hooks(&mut root, desired, ".gemini/settings.json")?;

    let include_mcp =
        enabled && gov_enabled && cfg.governance.effective_emit_mcp_config(gov_enabled);
    merge_mcp_servers(&mut root, include_mcp, ".gemini/settings.json")?;

    canonicalize_and_format(root)
}

pub fn merge_antigravity_hooks(
    existing: Option<&str>,
    cfg: &ShieldConfig,
    gov_enabled: bool,
) -> Result<Option<String>> {
    let mut root = parse_root_object(existing, ".agents/hooks.json")?;
    let desired = if cfg.harnesses.contains(&Harness::Antigravity) {
        build_antigravity_hooks(cfg, gov_enabled)
    } else {
        BTreeMap::new()
    };

    if desired.is_empty() {
        root.remove(ANTIGRAVITY_KEY);
    } else {
        let map: Map<String, Value> = desired.into_iter().collect();
        root.insert(ANTIGRAVITY_KEY.to_owned(), Value::Object(map));
    }

    canonicalize_and_format(root)
}

pub fn merge_mcp_config(
    existing: Option<&str>,
    include_governance: bool,
) -> Result<Option<String>> {
    let mut root = parse_root_object(existing, "mcp config")?;
    merge_mcp_servers(&mut root, include_governance, "mcp config")?;
    canonicalize_and_format(root)
}

pub(crate) fn has_managed_claude_hooks(raw: &str) -> Result<bool> {
    let root = parse_root_object(Some(raw), ".claude/settings.json")?;
    Ok(hooks_has_managed(&root))
}

pub(crate) fn has_managed_gemini_entries(raw: &str) -> Result<bool> {
    let root = parse_root_object(Some(raw), ".gemini/settings.json")?;
    Ok(hooks_has_managed(&root) || mcp_has_governance(&root) || gemini_has_managed_context(&root))
}

pub(crate) fn has_managed_antigravity_hooks(raw: &str) -> Result<bool> {
    let root = parse_root_object(Some(raw), ".agents/hooks.json")?;
    Ok(root.contains_key(ANTIGRAVITY_KEY))
}

pub(crate) fn has_managed_mcp_entry(raw: &str) -> Result<bool> {
    let root = parse_root_object(Some(raw), "mcp config")?;
    Ok(mcp_has_governance(&root))
}

fn build_claude_hooks(cfg: &ShieldConfig, gov_enabled: bool) -> BTreeMap<String, Vec<Value>> {
    let mut hooks = BTreeMap::new();
    let harness = "claude";

    let mut pre_tool_use = Vec::new();
    let bash_handlers = shell_guard_handlers(cfg, harness, true);
    if !bash_handlers.is_empty() {
        pre_tool_use.push(matcher_group("Bash", bash_handlers));
    }
    if cfg.hooks.verify_gate {
        pre_tool_use.push(matcher_group(
            "mcp__git-gate__push",
            vec![hook_handler("verify_gate", harness)],
        ));
    }
    if cfg.hooks.effective_governed_write(gov_enabled) {
        pre_tool_use.push(matcher_group(
            "Edit|Write|MultiEdit|NotebookEdit",
            vec![hook_handler("governed_write", harness)],
        ));
    }
    if !pre_tool_use.is_empty() {
        hooks.insert("PreToolUse".to_owned(), pre_tool_use);
    }

    if cfg.hooks.effective_governed_err(gov_enabled) {
        hooks.insert(
            "PostToolUseFailure".to_owned(),
            vec![matcher_group(
                "Edit|Write|MultiEdit|NotebookEdit",
                vec![hook_handler("governed_err", harness)],
            )],
        );
    }

    if cfg.hooks.stop_verify {
        hooks.insert(
            "Stop".to_owned(),
            vec![matcherless_group(vec![hook_handler(
                "stop_verify",
                harness,
            )])],
        );
    }

    if has_session_start(cfg) {
        hooks.insert(
            "SessionStart".to_owned(),
            vec![matcher_group(
                "compact",
                vec![hook_handler("session_start", harness)],
            )],
        );
    }

    hooks
}

fn build_gemini_hooks(cfg: &ShieldConfig, gov_enabled: bool) -> BTreeMap<String, Vec<Value>> {
    let mut hooks = BTreeMap::new();
    let harness = "gemini";

    let mut before_tool = Vec::new();
    let shell_handlers = shell_guard_handlers(cfg, harness, true);
    if !shell_handlers.is_empty() {
        before_tool.push(matcher_group("run_shell_command", shell_handlers));
    }
    if cfg.hooks.verify_gate {
        before_tool.push(matcher_group(
            "mcp_git-gate_push",
            vec![hook_handler("verify_gate", harness)],
        ));
    }
    if cfg.hooks.effective_governed_write(gov_enabled) {
        before_tool.push(matcher_group(
            "write_file|replace",
            vec![hook_handler("governed_write", harness)],
        ));
    }
    if !before_tool.is_empty() {
        hooks.insert("BeforeTool".to_owned(), before_tool);
    }

    if cfg.hooks.effective_governed_err(gov_enabled) {
        hooks.insert(
            "AfterTool".to_owned(),
            vec![matcher_group(
                "write_file|replace",
                vec![hook_handler("governed_err", harness)],
            )],
        );
    }

    if cfg.hooks.stop_verify {
        hooks.insert(
            "AfterAgent".to_owned(),
            vec![matcherless_group(vec![hook_handler(
                "stop_verify",
                harness,
            )])],
        );
    }

    if has_session_start(cfg) {
        hooks.insert(
            "SessionStart".to_owned(),
            vec![matcherless_group(vec![hook_handler(
                "session_start",
                harness,
            )])],
        );
    }

    hooks
}

fn build_antigravity_hooks(cfg: &ShieldConfig, gov_enabled: bool) -> BTreeMap<String, Value> {
    let mut hooks = BTreeMap::new();
    let harness = "antigravity";

    let mut pre_tool_use = Vec::new();
    let cmd_handlers = shell_guard_handlers(cfg, harness, false);
    if !cmd_handlers.is_empty() {
        pre_tool_use.push(matcher_group("run_command", cmd_handlers));
    }
    if cfg.hooks.verify_gate {
        pre_tool_use.push(matcher_group(
            "run_command|call_mcp_tool",
            vec![hook_handler("verify_gate", harness)],
        ));
    }
    if cfg.hooks.effective_governed_write(gov_enabled) {
        pre_tool_use.push(matcher_group(
            "edit_file|write_file|write_to_file|replace_file_content|multi_replace_file_content",
            vec![hook_handler("governed_write", harness)],
        ));
    }
    if !pre_tool_use.is_empty() {
        hooks.insert("PreToolUse".to_owned(), Value::Array(pre_tool_use));
    }

    if cfg.hooks.stop_verify {
        hooks.insert(
            "Stop".to_owned(),
            Value::Array(vec![hook_handler("stop_verify", harness)]),
        );
    }

    if has_session_start(cfg) {
        hooks.insert(
            "SessionStart".to_owned(),
            Value::Array(vec![hook_handler("session_start", harness)]),
        );
    }

    hooks
}

fn shell_guard_handlers(cfg: &ShieldConfig, harness: &str, include_verify: bool) -> Vec<Value> {
    let mut handlers = Vec::new();
    if cfg.hooks.no_stash {
        handlers.push(hook_handler("no_stash", harness));
    }
    if cfg.hooks.no_noverify {
        handlers.push(hook_handler("no_noverify", harness));
    }
    if cfg.hooks.effective_spec_gate(cfg.spec.enabled) {
        handlers.push(hook_handler("spec_gate", harness));
    }
    if include_verify && cfg.hooks.verify_gate {
        handlers.push(hook_handler("verify_gate", harness));
    }
    handlers
}

fn has_session_start(cfg: &ShieldConfig) -> bool {
    cfg.hooks
        .session_start_compact
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
}

fn hook_handler(guard: &str, harness: &str) -> Value {
    let mut map = Map::new();
    map.insert(
        "command".to_owned(),
        Value::String(format!("{MANAGED_HOOK_PREFIX}{guard} --harness {harness}")),
    );
    map.insert("type".to_owned(), Value::String("command".to_owned()));
    Value::Object(map)
}

fn matcher_group(matcher: &str, handlers: Vec<Value>) -> Value {
    let mut map = Map::new();
    map.insert("hooks".to_owned(), Value::Array(handlers));
    map.insert("matcher".to_owned(), Value::String(matcher.to_owned()));
    Value::Object(map)
}

fn matcherless_group(handlers: Vec<Value>) -> Value {
    let mut map = Map::new();
    map.insert("hooks".to_owned(), Value::Array(handlers));
    Value::Object(map)
}

fn is_managed_handler(value: &Value) -> bool {
    value
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|cmd| cmd.starts_with(MANAGED_HOOK_PREFIX))
}

fn hooks_has_managed(root: &Map<String, Value>) -> bool {
    let Some(Value::Object(hooks)) = root.get("hooks") else {
        return false;
    };
    hooks.values().any(|event_val| {
        let Some(entries) = event_val.as_array() else {
            return false;
        };
        entries.iter().any(|entry| {
            if let Some(handlers) = entry.get("hooks").and_then(Value::as_array) {
                handlers.iter().any(is_managed_handler)
            } else {
                is_managed_handler(entry)
            }
        })
    })
}

fn is_managed_governance_server(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    let cmd_ok = obj.get("command").and_then(Value::as_str) == Some("ananas-shield");
    let args_ok = obj
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|args| {
            args.len() == 1 && args.first().and_then(Value::as_str) == Some("governance-mcp")
        });
    cmd_ok && args_ok
}

fn mcp_has_governance(root: &Map<String, Value>) -> bool {
    root.get("mcpServers")
        .and_then(Value::as_object)
        .and_then(|servers| servers.get(GOVERNANCE_SERVER_KEY))
        .is_some_and(is_managed_governance_server)
}

fn gemini_has_managed_context(root: &Map<String, Value>) -> bool {
    let Some(files) = root
        .get("context")
        .and_then(Value::as_object)
        .and_then(|ctx| ctx.get("fileName"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    !files.is_empty()
        && files.iter().all(|v| {
            v.as_str()
                .is_some_and(|s| GEMINI_CONTEXT_FILES.contains(&s))
        })
}

fn prune_and_append_hooks(
    root: &mut Map<String, Value>,
    desired: BTreeMap<String, Vec<Value>>,
    label: &str,
) -> Result<()> {
    let hooks = match root.remove("hooks") {
        None => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => {
            return Err(ShieldError::Config(format!(
                "{label}: expected \"hooks\" to be a JSON object"
            )));
        }
    };

    let mut pruned = Map::new();
    for (event, val) in hooks {
        match val {
            Value::Array(entries) => {
                let mut kept = Vec::with_capacity(entries.len());
                for entry in entries {
                    if let Value::Object(mut obj) = entry {
                        if let Some(hooks_val) = obj.get("hooks") {
                            if !hooks_val.is_array() {
                                return Err(ShieldError::Config(format!(
                                    "{label}: expected \"hooks.{event}[].hooks\" to be a JSON array"
                                )));
                            }
                            if let Some(Value::Array(handlers)) = obj.remove("hooks") {
                                let kept_handlers: Vec<Value> = handlers
                                    .into_iter()
                                    .filter(|h| !is_managed_handler(h))
                                    .collect();
                                if !kept_handlers.is_empty() {
                                    obj.insert("hooks".to_owned(), Value::Array(kept_handlers));
                                    kept.push(Value::Object(obj));
                                }
                            }
                        } else {
                            let restored = Value::Object(obj);
                            if !is_managed_handler(&restored) {
                                kept.push(restored);
                            }
                        }
                    } else {
                        kept.push(entry);
                    }
                }
                if !kept.is_empty() {
                    pruned.insert(event, Value::Array(kept));
                }
            }
            other => {
                pruned.insert(event, other);
            }
        }
    }

    for (event, mut groups) in desired {
        if groups.is_empty() {
            continue;
        }
        match pruned.get_mut(&event) {
            Some(Value::Array(existing)) => existing.append(&mut groups),
            Some(_) => {
                return Err(ShieldError::Config(format!(
                    "{label}: expected \"hooks.{event}\" to be a JSON array"
                )));
            }
            None => {
                pruned.insert(event, Value::Array(groups));
            }
        }
    }

    if !pruned.is_empty() {
        root.insert("hooks".to_owned(), Value::Object(pruned));
    }

    Ok(())
}

fn ensure_gemini_context_files(root: &mut Map<String, Value>) -> Result<()> {
    let context_val = root
        .entry("context".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(context) = context_val else {
        return Err(ShieldError::Config(
            ".gemini/settings.json: expected \"context\" to be a JSON object".to_owned(),
        ));
    };

    let mut files: Vec<Value> = match context.remove("fileName") {
        None => Vec::new(),
        Some(Value::String(s)) => vec![Value::String(s)],
        Some(Value::Array(arr)) => arr,
        Some(_) => {
            return Err(ShieldError::Config(
                ".gemini/settings.json: expected \"context.fileName\" to be a string or array"
                    .to_owned(),
            ));
        }
    };

    for required in GEMINI_CONTEXT_FILES {
        if !files.iter().any(|v| v.as_str() == Some(*required)) {
            files.push(Value::String((*required).to_owned()));
        }
    }

    context.insert("fileName".to_owned(), Value::Array(files));
    Ok(())
}

fn prune_gemini_context_files(root: &mut Map<String, Value>) -> Result<()> {
    let Some(context_val) = root.get_mut("context") else {
        return Ok(());
    };
    let Value::Object(context) = context_val else {
        return Err(ShieldError::Config(
            ".gemini/settings.json: expected \"context\" to be a JSON object".to_owned(),
        ));
    };
    if let Some(Value::Array(files)) = context.get("fileName")
        && !files.is_empty()
        && files.iter().all(|v| {
            v.as_str()
                .is_some_and(|s| GEMINI_CONTEXT_FILES.contains(&s))
        })
    {
        context.remove("fileName");
    }
    if context.is_empty() {
        root.remove("context");
    }
    Ok(())
}

fn merge_mcp_servers(
    root: &mut Map<String, Value>,
    include_governance: bool,
    label: &str,
) -> Result<()> {
    if include_governance {
        let servers_val = root
            .entry("mcpServers".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(servers) = servers_val else {
            return Err(ShieldError::Config(format!(
                "{label}: expected \"mcpServers\" to be a JSON object"
            )));
        };
        let mut entry = Map::new();
        entry.insert(
            "args".to_owned(),
            Value::Array(vec![Value::String("governance-mcp".to_owned())]),
        );
        entry.insert(
            "command".to_owned(),
            Value::String("ananas-shield".to_owned()),
        );
        servers.insert(GOVERNANCE_SERVER_KEY.to_owned(), Value::Object(entry));
    } else if let Some(val) = root.get_mut("mcpServers") {
        let Value::Object(servers) = val else {
            return Err(ShieldError::Config(format!(
                "{label}: expected \"mcpServers\" to be a JSON object"
            )));
        };
        if servers
            .get(GOVERNANCE_SERVER_KEY)
            .is_some_and(is_managed_governance_server)
        {
            servers.remove(GOVERNANCE_SERVER_KEY);
        }
        if servers.is_empty() {
            root.remove("mcpServers");
        }
    }
    Ok(())
}

fn parse_root_object(existing: Option<&str>, label: &str) -> Result<Map<String, Value>> {
    let Some(raw) = existing else {
        return Ok(Map::new());
    };
    let value: Value = serde_json::from_str(raw)?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(ShieldError::Config(format!(
            "{label}: expected top-level JSON object"
        ))),
    }
}

fn canonicalize_and_format(root: Map<String, Value>) -> Result<Option<String>> {
    if root.is_empty() {
        return Ok(None);
    }
    let sorted = canonicalize_value(Value::Object(root));
    let mut rendered = serde_json::to_string_pretty(&sorted)?;
    rendered.push('\n');
    Ok(Some(rendered))
}

fn canonicalize_value(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut ordered: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                ordered.insert(k, canonicalize_value(v));
            }
            let out: Map<String, Value> = ordered.into_iter().collect();
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize_value).collect()),
        other => other,
    }
}
