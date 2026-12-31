//! Minimal zero-dependency stdio MCP server & one-shot CLI for HexaFlow rule authoring (`hexa-flow --mcp` / `hexa-flow cli`).
//! Speaks JSON-RPC 2.0 newline-delimited JSON over stdin/stdout (no async runtime).
use crate::engine::{RegexCache, evaluate_file, evaluate_single_rule};
use crate::protocol::{MAX_LINE_BYTES, read_bounded_line};
use crate::rules::{
    Condition, ConditionKind, FlowConfig, MatchMode, Rule, RuleAction, WatchedFolder, next_id,
    validate_rule_regexes,
};
use crate::template::{DirRoots, expand_dir_template};
use crate::watcher::collect_folder_files;
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_INSTRUCTIONS: &str = "HexaFlow rule authoring MCP. Workflow: 1) Call get_schema and get_config to see valid condition/action shapes, template tokens, and existing watched folders/rules. 2) Ensure a watched folder exists (upsert_folder) if needed. 3) Test candidate rules with dry_run (using sample_paths or real watched folders). 4) Save with upsert_rule. Rules with 'delete' or 'run_script' are saved disabled unless confirm_unsafe=true after user confirmation.";

pub fn resolve_data_dir(cli_override: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = cli_override {
        return dir;
    }
    if let Ok(env_dir) = std::env::var("HEXAFLOW_DATA_DIR")
        && !env_dir.trim().is_empty()
    {
        return PathBuf::from(env_dir);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
        && exe_dir.join("plugin.toml").is_file()
    {
        return exe_dir.join("data");
    }
    #[cfg(target_os = "windows")]
    let base = dirs::data_local_dir();
    #[cfg(not(target_os = "windows"))]
    let base = dirs::config_dir();

    base.unwrap_or_else(|| PathBuf::from("."))
        .join("HexaAgent")
        .join("plugins")
        .join("hexaflow")
        .join("data")
}

pub fn run_stdio(data_dir: PathBuf) -> Result<()> {
    let mut reader = BufReader::new(io::stdin().lock());
    let mut writer = BufWriter::new(io::stdout().lock());
    let roots = DirRoots::system();

    while let Some(line) = read_bounded_line(&mut reader, MAX_LINE_BYTES)? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = handle_line(trimmed, &data_dir, &roots) {
            serde_json::to_writer(&mut writer, &resp)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
    Ok(())
}

/// One-shot CLI entrypoint (`hexa-flow cli <tool> [json_args]`) sharing MCP tool dispatch.
/// Spawns on demand and exits immediately (zero idle process).
pub fn run_cli(data_dir: PathBuf, tool: Option<String>, raw_args: Option<String>) -> Result<()> {
    let Some(name) = tool.filter(|s| !matches!(s.as_str(), "list" | "--list" | "-h" | "--help"))
    else {
        println!("{}", serde_json::to_string_pretty(&tool_definitions())?);
        return Ok(());
    };
    if let Some(msg) = mcp_disabled_error(&data_dir) {
        bail!("{msg}");
    }
    let args: Value = match raw_args.as_deref() {
        None => json!({}),
        Some("-") => {
            let mut buf = String::new();
            io::Read::read_to_string(&mut io::stdin().lock(), &mut buf)
                .context("read JSON args from stdin")?;
            let trimmed = buf.trim();
            if trimmed.is_empty() {
                json!({})
            } else {
                serde_json::from_str(trimmed).context("invalid JSON arguments on stdin")?
            }
        }
        Some(s) => serde_json::from_str(s).context("invalid JSON arguments")?,
    };
    let roots = DirRoots::system();
    let Some(outcome) = dispatch_tool(&name, args, &data_dir, &roots) else {
        bail!("Unknown tool: {name}");
    };
    let payload = outcome?;
    println!("{}", serde_json::to_string_pretty(&payload)?);
    Ok(())
}

fn mcp_disabled_error(data_dir: &Path) -> Option<String> {
    match FlowConfig::load(data_dir) {
        Ok(cfg) if !cfg.mcp_enabled => {
            Some("HexaFlow MCP is disabled in HexaFlow Settings.".into())
        }
        _ => None,
    }
}

// ponytail: synchronous single-request JSON-RPC dispatch; add request concurrency only if long-running tools appear.
fn handle_line(line: &str, data_dir: &Path, roots: &DirRoots) -> Option<Value> {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            return Some(rpc_error(
                Value::Null,
                -32700,
                format!("Parse error: {err}"),
            ));
        }
    };
    let id = req.get("id").cloned();
    let method = match req.get("method").and_then(Value::as_str) {
        Some(m) => m,
        None => {
            return id.map(|i| rpc_error(i, -32600, "Missing method".into()));
        }
    };
    // JSON-RPC notifications omit `id` and must not receive a response.
    let id = id?;
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    let resp = match method {
        "initialize" => {
            if let Some(msg) = mcp_disabled_error(data_dir) {
                return Some(rpc_error(id, -32000, msg));
            }
            let version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            rpc_ok(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "hexa-flowMCP",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": SERVER_INSTRUCTIONS,
                }),
            )
        }
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tool_call(id, &params, data_dir, roots),
        _ => rpc_error(id, -32601, format!("Method not found: {method}")),
    };
    Some(resp)
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "get_schema",
            "description": "Return HexaFlow condition types, action types, operators, template tokens, current OS, and resolved user directories.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "get_config",
            "description": "Read current HexaFlow watched folders, rules, and global settings.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "upsert_folder",
            "description": "Create or update a watched folder. Omit id to create a new folder.",
            "inputSchema": {
                "type": "object",
                "required": ["label", "path"],
                "properties": {
                    "id": { "type": "string", "description": "Existing folder id to update, or custom id. Auto-generated if omitted." },
                    "label": { "type": "string" },
                    "path": { "type": "string", "description": "Directory path or template like {downloads}, {desktop}, ~/Inbox" },
                    "recursive": { "type": "boolean", "default": false },
                    "enabled": { "type": "boolean", "default": true }
                }
            }
        },
        {
            "name": "delete_folder",
            "description": "Remove a watched folder by id and clear folder_id on rules targeting it.",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": { "id": { "type": "string" } }
            }
        },
        {
            "name": "upsert_rule",
            "description": "Create or update a HexaFlow rule. Validates regexes and folder_id. Rules with delete or run_script are saved disabled unless confirm_unsafe=true.",
            "inputSchema": {
                "type": "object",
                "required": ["name", "conditions", "actions"],
                "properties": {
                    "id": { "type": "string", "description": "Existing rule id to update, or custom id. Auto-generated if omitted." },
                    "name": { "type": "string" },
                    "enabled": { "type": "boolean", "default": true },
                    "stop_on_match": { "type": "boolean", "default": true },
                    "notify_on_run": { "type": "boolean", "default": false },
                    "folder_id": { "type": ["string", "null"], "description": "Watched folder id, or null for all folders." },
                    "match_mode": { "type": "string", "enum": ["all", "any"], "default": "all" },
                    "conditions": { "type": "array", "items": { "type": "object" }, "description": "Condition objects (call get_schema for exact shapes)." },
                    "actions": { "type": "array", "items": { "type": "object" }, "description": "Action objects (call get_schema for exact shapes)." },
                    "confirm_unsafe": { "type": "boolean", "default": false, "description": "Set true only after user confirms enabling delete or run_script actions." }
                }
            }
        },
        {
            "name": "delete_rule",
            "description": "Delete a HexaFlow rule by id.",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": { "id": { "type": "string" } }
            }
        },
        {
            "name": "dry_run",
            "description": "Simulate rules read-only against watched folders or synthetic sample_paths without modifying files.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "rule_id": { "type": "string", "description": "Test only this saved rule id (even if disabled)." },
                    "rule": { "type": "object", "description": "Test an unsaved candidate rule object directly." },
                    "folder_id": { "type": "string", "description": "Optional folder id scope (also used as virtual folder for sample_paths)." },
                    "sample_paths": { "type": "array", "items": { "type": "string" }, "description": "Optional filenames or paths to simulate instead of scanning disk." },
                    "limit": { "type": "integer", "default": 50 }
                }
            }
        }
    ])
}

fn handle_tool_call(id: Value, params: &Value, data_dir: &Path, roots: &DirRoots) -> Value {
    if let Some(msg) = mcp_disabled_error(data_dir) {
        return rpc_ok(
            id,
            json!({
                "content": [{ "type": "text", "text": msg }],
                "isError": true,
            }),
        );
    }
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return rpc_error(id, -32602, "Missing tool name".into());
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let Some(outcome) = dispatch_tool(name, args, data_dir, roots) else {
        return rpc_error(id, -32602, format!("Unknown tool: {name}"));
    };

    match outcome {
        Ok(payload) => rpc_ok(
            id,
            json!({
                "content": [{ "type": "text", "text": serde_json::to_string(&payload).unwrap_or_default() }],
                "isError": false,
            }),
        ),
        Err(err) => rpc_ok(
            id,
            json!({
                "content": [{ "type": "text", "text": format!("{err:#}") }],
                "isError": true,
            }),
        ),
    }
}

fn dispatch_tool(
    name: &str,
    args: Value,
    data_dir: &Path,
    roots: &DirRoots,
) -> Option<Result<Value>> {
    Some(match name {
        "get_schema" => Ok(tool_get_schema(data_dir, roots)),
        "get_config" => tool_get_config(data_dir),
        "upsert_folder" => tool_upsert_folder(data_dir, args),
        "delete_folder" => tool_delete_folder(data_dir, args),
        "upsert_rule" => tool_upsert_rule(data_dir, args),
        "delete_rule" => tool_delete_rule(data_dir, args),
        "dry_run" => tool_dry_run(data_dir, roots, args),
        _ => return None,
    })
}

fn current_os_id() -> &'static str {
    if cfg!(target_os = "macos") {
        "mac_os"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

fn tool_get_schema(data_dir: &Path, roots: &DirRoots) -> Value {
    json!({
        "current_os": current_os_id(),
        "data_dir": data_dir.to_string_lossy(),
        "roots": {
            "home": roots.home.to_string_lossy(),
            "downloads": roots.downloads.to_string_lossy(),
            "desktop": roots.desktop.to_string_lossy(),
            "documents": roots.documents.to_string_lossy(),
            "pictures": roots.pictures.to_string_lossy(),
            "videos": roots.videos.to_string_lossy(),
            "music": roots.music.to_string_lossy(),
        },
        "match_modes": ["all", "any"],
        "collision_policies": ["skip", "auto_rename", "overwrite"],
        "conditions": {
            "common": { "negate": "bool (optional, default false)" },
            "extension_in": { "type": "extension_in", "extensions": ["pdf", "docx"] },
            "name_matches": { "type": "name_matches", "op": "contains|starts_with|ends_with|equals|glob|regex", "value": "string", "case_sensitive": "bool (default false)" },
            "media_parse": { "type": "media_parse", "kind": "tv_show|anime|movie|any_video", "strip_brackets": "bool (default true)", "junk_words": "comma-separated string (optional)" },
            "is_screenshot": { "type": "is_screenshot", "use_os_metadata": "bool (default true)", "pattern": "regex string (optional)" },
            "pdf_pages": { "type": "pdf_pages", "op": "gte|lte|gt|lt", "pages": "u32" },
            "file_size": { "type": "file_size", "op": "gte|lte", "mb": "u64" },
            "file_age": { "type": "file_age", "op": "gte|lte", "hours": "u64" },
            "platform_is": { "type": "platform_is", "os": "mac_os|windows|linux" }
        },
        "actions": {
            "move": { "type": "move", "destination": "path template", "collision": "skip|auto_rename|overwrite" },
            "copy": { "type": "copy", "destination": "path template", "collision": "skip|auto_rename|overwrite" },
            "rename": { "type": "rename", "pattern": "filename template", "collision": "skip|auto_rename|overwrite" },
            "move_to_trash": { "type": "move_to_trash" },
            "delete": { "type": "delete", "unsafe": true },
            "extract_archive": { "type": "extract_archive", "destination": "dir template", "delete_archive": "bool (default false)" },
            "install_mac_dmg": { "type": "install_mac_dmg", "delete_dmg": "bool (default true)", "platforms": ["mac_os"] },
            "run_script": { "type": "run_script", "program": "string", "args": ["{path}"], "working_dir": "string|null", "timeout_secs": "1..=300 (default 30)", "unsafe": true },
            "notify": { "type": "notify", "title": "string", "message": "string" }
        },
        "template_tokens": [
            "{home}", "{downloads}", "{desktop}", "{documents}", "{pictures}", "{videos}", "{music}",
            "{path}", "{dir}", "{dest}", "{name}", "{stem}", "{ext}", "{ext_dot}",
            "{yyyy}", "{mm}", "{dd}", "{ym}", "{date}",
            "{media_title}", "{season}", "{season:02}", "{episode}", "{episode:02}", "{year}", "{media_path}",
            "{1}..{9} (regex capture groups)"
        ]
    })
}

fn tool_get_config(data_dir: &Path) -> Result<Value> {
    let cfg = FlowConfig::load(data_dir)?;
    Ok(json!({
        "paused": cfg.paused,
        "debounce_ms": cfg.debounce_ms,
        "ignore_hidden": cfg.ignore_hidden,
        "ignore_extensions": cfg.ignore_extensions,
        "watched_folders": cfg.watched_folders,
        "rules": cfg.rules,
    }))
}

#[derive(Deserialize)]
struct UpsertFolderArgs {
    #[serde(default)]
    id: Option<String>,
    label: String,
    path: String,
    #[serde(default)]
    recursive: bool,
    #[serde(default = "default_true")]
    enabled: bool,
}

fn default_true() -> bool {
    true
}

fn tool_upsert_folder(data_dir: &Path, args: Value) -> Result<Value> {
    let input: UpsertFolderArgs =
        serde_json::from_value(args).context("Invalid upsert_folder arguments")?;
    ensure!(
        !input.label.trim().is_empty(),
        "Folder label cannot be empty"
    );
    ensure!(!input.path.trim().is_empty(), "Folder path cannot be empty");

    let mut cfg = FlowConfig::load(data_dir)?;
    let id = input
        .id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| next_id("folder"));
    let folder = WatchedFolder {
        id: id.clone(),
        label: input.label.trim().to_owned(),
        path: input.path.trim().to_owned(),
        recursive: input.recursive,
        enabled: input.enabled,
    };

    let updated = if let Some(slot) = cfg.watched_folders.iter_mut().find(|f| f.id == id) {
        *slot = folder.clone();
        true
    } else {
        cfg.watched_folders.push(folder.clone());
        false
    };
    cfg.save(data_dir)?;
    Ok(json!({ "status": if updated { "updated" } else { "created" }, "folder": folder }))
}

fn tool_delete_folder(data_dir: &Path, args: Value) -> Result<Value> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("Missing folder id"))?;
    let mut cfg = FlowConfig::load(data_dir)?;
    let before = cfg.watched_folders.len();
    cfg.watched_folders.retain(|f| f.id != id);
    ensure!(
        cfg.watched_folders.len() != before,
        "Folder '{id}' not found"
    );

    let mut cleared_rules = 0usize;
    for rule in &mut cfg.rules {
        if rule.folder_id.as_deref() == Some(id) {
            rule.folder_id = None;
            cleared_rules += 1;
        }
    }
    cfg.save(data_dir)?;
    Ok(json!({ "deleted": id, "cleared_rule_folder_refs": cleared_rules }))
}

#[derive(Deserialize)]
struct UpsertRuleArgs {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_true")]
    stop_on_match: bool,
    #[serde(default)]
    notify_on_run: bool,
    #[serde(default)]
    folder_id: Option<String>,
    #[serde(default)]
    match_mode: MatchMode,
    #[serde(default)]
    conditions: Vec<Condition>,
    #[serde(default)]
    actions: Vec<RuleAction>,
    #[serde(default)]
    confirm_unsafe: bool,
}

fn normalize_rule_conditions(conditions: &mut [Condition]) {
    for cond in conditions {
        if let ConditionKind::ExtensionIn { extensions } = &mut cond.kind {
            *extensions = extensions
                .iter()
                .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
}

fn tool_upsert_rule(data_dir: &Path, args: Value) -> Result<Value> {
    let mut input: UpsertRuleArgs =
        serde_json::from_value(args).context("Invalid upsert_rule arguments")?;
    ensure!(!input.name.trim().is_empty(), "Rule name cannot be empty");
    ensure!(
        !input.actions.is_empty(),
        "Rule must have at least one action"
    );
    normalize_rule_conditions(&mut input.conditions);

    let mut cfg = FlowConfig::load(data_dir)?;
    let folder_id = input
        .folder_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Some(ref fid) = folder_id {
        ensure!(
            cfg.watched_folders.iter().any(|f| f.id == *fid),
            "Unknown folder_id '{fid}'. Call get_config or upsert_folder first."
        );
    }

    let id = input
        .id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| next_id("rule"));
    let mut rule = Rule {
        id: id.clone(),
        name: input.name.trim().to_owned(),
        enabled: input.enabled,
        stop_on_match: input.stop_on_match,
        notify_on_run: input.notify_on_run,
        folder_id,
        match_mode: input.match_mode,
        conditions: input.conditions,
        actions: input.actions,
    };
    validate_rule_regexes(&rule)?;

    let mut warning: Option<&'static str> = None;
    if rule.has_unsafe_action() && rule.enabled && !input.confirm_unsafe {
        rule.enabled = false;
        warning = Some(
            "Rule contains delete or run_script and was saved disabled. Ask the user to confirm, then call upsert_rule with confirm_unsafe=true.",
        );
    }

    let updated = if let Some(slot) = cfg.rules.iter_mut().find(|r| r.id == id) {
        *slot = rule.clone();
        true
    } else {
        cfg.rules.push(rule.clone());
        false
    };
    cfg.normalize();
    let saved = cfg
        .rules
        .iter()
        .find(|r| r.id == id)
        .cloned()
        .unwrap_or(rule);
    cfg.save(data_dir)?;

    let mut out = json!({
        "status": if updated { "updated" } else { "created" },
        "rule": saved,
    });
    if let Some(w) = warning {
        out["warning"] = Value::String(w.into());
    }
    Ok(out)
}

fn tool_delete_rule(data_dir: &Path, args: Value) -> Result<Value> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("Missing rule id"))?;
    let mut cfg = FlowConfig::load(data_dir)?;
    let before = cfg.rules.len();
    cfg.rules.retain(|r| r.id != id);
    ensure!(cfg.rules.len() != before, "Rule '{id}' not found");
    cfg.save(data_dir)?;
    Ok(json!({ "deleted": id }))
}

#[derive(Deserialize)]
struct DryRunArgs {
    #[serde(default)]
    rule_id: Option<String>,
    #[serde(default)]
    rule: Option<Value>,
    #[serde(default)]
    folder_id: Option<String>,
    #[serde(default)]
    sample_paths: Option<Vec<String>>,
    #[serde(default = "default_dry_run_limit")]
    limit: usize,
}

fn default_dry_run_limit() -> usize {
    50
}

fn tool_dry_run(data_dir: &Path, roots: &DirRoots, args: Value) -> Result<Value> {
    let input: DryRunArgs = serde_json::from_value(args).context("Invalid dry_run arguments")?;
    let cfg = FlowConfig::load(data_dir)?;
    let limit = input.limit.clamp(1, 100);

    let target_rule: Option<Rule> = if let Some(raw_rule) = input.rule {
        let mut r: Rule = if raw_rule.get("id").is_none() {
            let mut obj = raw_rule;
            if let Some(map) = obj.as_object_mut() {
                map.insert("id".into(), Value::String("dry_run_candidate".into()));
            }
            serde_json::from_value(obj).context("Invalid candidate rule")?
        } else {
            serde_json::from_value(raw_rule).context("Invalid candidate rule")?
        };
        normalize_rule_conditions(&mut r.conditions);
        validate_rule_regexes(&r)?;
        Some(r)
    } else if let Some(ref rid) = input.rule_id {
        let found = cfg
            .rules
            .iter()
            .find(|r| r.id == *rid)
            .cloned()
            .ok_or_else(|| anyhow!("Rule '{rid}' not found"))?;
        Some(found)
    } else {
        None
    };

    let files: Vec<(Option<String>, PathBuf)> = if let Some(samples) = input.sample_paths {
        if samples.is_empty() {
            bail!("sample_paths cannot be empty when provided");
        }
        let virtual_folder = input
            .folder_id
            .clone()
            .or_else(|| target_rule.as_ref().and_then(|r| r.folder_id.clone()));
        samples
            .into_iter()
            .map(|raw| (virtual_folder.clone(), expand_dir_template(&raw, roots)))
            .collect()
    } else {
        let scope_folder = input
            .folder_id
            .as_deref()
            .or_else(|| target_rule.as_ref().and_then(|r| r.folder_id.as_deref()));
        collect_folder_files(&cfg, roots, scope_folder, target_rule.is_some())
            .into_iter()
            .map(|(fid, p)| (Some(fid), p))
            .collect()
    };

    let mut cache = RegexCache::default();
    let mut matches = Vec::new();
    let mut total_matches = 0usize;

    for (fid, path) in &files {
        let planned = if let Some(rule) = &target_rule {
            evaluate_single_rule(path, fid.as_deref(), rule, &cfg, roots, &mut cache)
                .into_iter()
                .collect()
        } else {
            evaluate_file(path, fid.as_deref(), &cfg, roots, &mut cache)
        };
        for m in planned {
            total_matches += 1;
            if matches.len() < limit {
                let actions: Vec<&str> = m.actions.iter().map(|a| a.preview.as_str()).collect();
                matches.push(json!({
                    "file": path.to_string_lossy(),
                    "rule_name": m.rule_name,
                    "actions": actions,
                }));
            }
        }
    }

    Ok(json!({
        "scanned_files": files.len(),
        "total_matches": total_matches,
        "truncated": total_matches > matches.len(),
        "matches": matches,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn call_tool(dir: &Path, roots: &DirRoots, name: &str, args: Value) -> (bool, Value) {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        });
        let resp = handle_line(&req.to_string(), dir, roots).expect("response");
        let result = &resp["result"];
        let is_err = result["isError"].as_bool().unwrap_or(false);
        let text = result["content"][0]["text"].as_str().unwrap_or("");
        let parsed = serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.into()));
        (is_err, parsed)
    }

    #[test]
    fn mcp_lifecycle_and_rule_flow() {
        let tmp = tempdir().unwrap();
        let roots = DirRoots::under(tmp.path());

        // Initialize + notification silence + tools/list
        let init = handle_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
            tmp.path(),
            &roots,
        )
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "hexa-flowMCP");
        assert!(
            handle_line(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                tmp.path(),
                &roots
            )
            .is_none()
        );
        let list = handle_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            tmp.path(),
            &roots,
        )
        .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 7);

        // Create folder
        let (err, folder) = call_tool(
            tmp.path(),
            &roots,
            "upsert_folder",
            json!({ "id": "dl", "label": "Downloads", "path": "{downloads}" }),
        );
        assert!(!err, "{folder}");
        assert_eq!(folder["status"], "created");

        // Dry-run candidate rule before saving
        let (err, dry) = call_tool(
            tmp.path(),
            &roots,
            "dry_run",
            json!({
                "rule": {
                    "name": "Invoices",
                    "folder_id": "dl",
                    "conditions": [
                        { "type": "extension_in", "extensions": [".PDF"] },
                        { "type": "name_matches", "op": "contains", "value": "invoice" }
                    ],
                    "actions": [
                        { "type": "move", "destination": "{documents}/Invoices/{name}", "collision": "skip" }
                    ]
                },
                "sample_paths": ["{downloads}/Invoice_2026.pdf", "{downloads}/cat.png"]
            }),
        );
        assert!(!err, "{dry}");
        assert_eq!(dry["total_matches"], 1);

        // Save rule + verify unsafe action guard
        let (err, saved) = call_tool(
            tmp.path(),
            &roots,
            "upsert_rule",
            json!({
                "id": "del_tmp",
                "name": "Delete temp",
                "folder_id": "dl",
                "conditions": [{ "type": "extension_in", "extensions": ["bak"] }],
                "actions": [{ "type": "delete" }]
            }),
        );
        assert!(!err, "{saved}");
        assert_eq!(saved["rule"]["enabled"], false);
        assert!(saved["warning"].is_string());

        // Reject invalid regex
        let (err, _) = call_tool(
            tmp.path(),
            &roots,
            "upsert_rule",
            json!({
                "name": "Bad Regex",
                "conditions": [{ "type": "name_matches", "op": "regex", "value": "[unclosed" }],
                "actions": [{ "type": "move_to_trash" }]
            }),
        );
        assert!(err);

        // Delete rule & folder
        let (err, _) = call_tool(
            tmp.path(),
            &roots,
            "delete_rule",
            json!({ "id": "del_tmp" }),
        );
        assert!(!err);
        let (err, _) = call_tool(tmp.path(), &roots, "delete_folder", json!({ "id": "dl" }));
        assert!(!err);

        // Disabled MCP blocks initialize and tool calls
        let mut cfg = FlowConfig::load(tmp.path()).unwrap();
        cfg.mcp_enabled = false;
        cfg.save(tmp.path()).unwrap();
        let blocked_init = handle_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{}}"#,
            tmp.path(),
            &roots,
        )
        .unwrap();
        assert_eq!(blocked_init["error"]["code"], -32000);
        let (err, msg) = call_tool(tmp.path(), &roots, "get_config", json!({}));
        assert!(err, "{msg}");
    }
}
