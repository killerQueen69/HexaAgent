//! Data schema, atomic persistence, validation, and portable import/export for HexaFlow rules.
use anyhow::{Context, Result, ensure};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const REGEX_DFA_LIMIT: usize = 128 * 1024;
pub const BUNDLE_VERSION: u32 = 1;
pub const MIN_SCRIPT_TIMEOUT_SECS: u32 = 1;
pub const MAX_SCRIPT_TIMEOUT_SECS: u32 = 300;
pub const DEFAULT_SCREENSHOT_PATTERN: &str = r"(?i)^(screenshot|screen\s*shot)\b";

static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn next_id(prefix: &str) -> String {
    let n = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{prefix}_{ts:x}_{n}")
}

fn default_true() -> bool {
    true
}

fn default_debounce_ms() -> u64 {
    2000
}

fn default_stability_checks() -> u32 {
    2
}

fn default_ignore_extensions() -> Vec<String> {
    vec![
        "crdownload".into(),
        "part".into(),
        "download".into(),
        "tmp".into(),
    ]
}

pub fn default_screenshot_pattern() -> String {
    DEFAULT_SCREENSHOT_PATTERN.into()
}

pub const DEFAULT_HISTORY_LIMIT: usize = 50;
pub const MIN_HISTORY_LIMIT: usize = 10;
pub const MAX_HISTORY_LIMIT: usize = 500;

fn default_history_limit() -> usize {
    DEFAULT_HISTORY_LIMIT
}

fn default_timeout_secs() -> u32 {
    30
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FlowConfig {
    pub paused: bool,
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    #[serde(default = "default_stability_checks")]
    pub stability_checks: u32,
    #[serde(default = "default_true")]
    pub ignore_hidden: bool,
    #[serde(default = "default_ignore_extensions")]
    pub ignore_extensions: Vec<String>,
    #[serde(default = "default_history_limit")]
    pub history_limit: usize,
    #[serde(default = "default_true")]
    pub ha_expose_plugin_switch: bool,
    #[serde(default = "default_true")]
    pub ha_expose_switch: bool,
    #[serde(default = "default_true")]
    pub ha_expose_status: bool,
    #[serde(default = "default_true")]
    pub ha_expose_last_match: bool,
    #[serde(default = "default_true")]
    pub mcp_enabled: bool,
    #[serde(default)]
    pub watched_folders: Vec<WatchedFolder>,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

impl Default for FlowConfig {
    fn default() -> Self {
        Self {
            paused: false,
            debounce_ms: default_debounce_ms(),
            stability_checks: default_stability_checks(),
            ignore_hidden: true,
            ignore_extensions: default_ignore_extensions(),
            history_limit: default_history_limit(),
            ha_expose_plugin_switch: true,
            ha_expose_switch: true,
            ha_expose_status: true,
            ha_expose_last_match: true,
            mcp_enabled: true,
            watched_folders: Vec::new(),
            rules: Vec::new(),
        }
    }
}

impl FlowConfig {
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("config.toml");
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let mut cfg: Self = toml::from_str(&raw)
                    .with_context(|| format!("Invalid config.toml at {}", path.display()))?;
                cfg.normalize();
                Ok(cfg)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err.into()),
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = data_dir.join("config.toml");
        let raw = toml::to_string_pretty(self)?;
        write_atomic(&path, raw.as_bytes())
    }

    pub fn normalize(&mut self) {
        self.debounce_ms = self.debounce_ms.clamp(100, 60_000);
        self.stability_checks = self.stability_checks.clamp(1, 20);
        self.history_limit = self
            .history_limit
            .clamp(MIN_HISTORY_LIMIT, MAX_HISTORY_LIMIT);
        for rule in &mut self.rules {
            for action in &mut rule.actions {
                if let RuleAction::RunScript { timeout_secs, .. } = action {
                    *timeout_secs =
                        (*timeout_secs).clamp(MIN_SCRIPT_TIMEOUT_SECS, MAX_SCRIPT_TIMEOUT_SECS);
                }
            }
        }
    }

    pub fn enabled_rules_count(&self) -> usize {
        self.rules.iter().filter(|r| r.enabled).count()
    }

    pub fn enabled_folders_count(&self) -> usize {
        self.watched_folders.iter().filter(|f| f.enabled).count()
    }

    pub fn folder_label(&self, folder_id: Option<&str>) -> String {
        match folder_id {
            None => "All folders".into(),
            Some(id) => self
                .watched_folders
                .iter()
                .find(|f| f.id == id)
                .map(|f| f.label.clone())
                .unwrap_or_else(|| id.to_owned()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchedFolder {
    pub id: String,
    pub label: String,
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    #[default]
    All,
    Any,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub id: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub stop_on_match: bool,
    #[serde(default)]
    pub notify_on_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub match_mode: MatchMode,
    #[serde(default)]
    pub conditions: Vec<Condition>,
    #[serde(default)]
    pub actions: Vec<RuleAction>,
}

impl Rule {
    pub fn has_unsafe_action(&self) -> bool {
        self.actions
            .iter()
            .any(|a| matches!(a, RuleAction::RunScript { .. } | RuleAction::Delete))
    }

    pub fn summary(&self) -> String {
        let cond_count = self.conditions.len();
        let act_count = self.actions.len();
        let mode = match self.match_mode {
            MatchMode::All => "match all",
            MatchMode::Any => "match any",
        };
        let c_word = if cond_count == 1 {
            "condition"
        } else {
            "conditions"
        };
        let a_word = if act_count == 1 { "action" } else { "actions" };
        if let Some(first_act) = self.actions.first() {
            format!(
                "{cond_count} {c_word} ({mode}) · {act_count} {a_word}: {}",
                first_act.short_label()
            )
        } else {
            format!("{cond_count} {c_word} ({mode}) · no action")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    #[serde(default)]
    pub negate: bool,
    #[serde(flatten)]
    pub kind: ConditionKind,
}

impl Condition {
    pub fn new(kind: ConditionKind) -> Self {
        Self {
            negate: false,
            kind,
        }
    }

    pub fn short_label(&self) -> String {
        let prefix = if self.negate { "NOT " } else { "" };
        let body = match &self.kind {
            ConditionKind::ExtensionIn { extensions } => {
                let sample: Vec<_> = extensions.iter().take(3).cloned().collect();
                let suffix = if extensions.len() > 3 { "..." } else { "" };
                format!(".{}{suffix}", sample.join(", ."))
            }
            ConditionKind::NameMatches { op, value, .. } => {
                format!("Name {} \"{}\"", op.short_label(), value)
            }
            ConditionKind::MediaParse { kind, .. } => format!("Media ({})", kind.label()),
            ConditionKind::IsScreenshot { .. } => "Screenshot".into(),
            ConditionKind::PdfPages { op, pages } => format!("PDF {} {pages}p", op.symbol()),
            ConditionKind::FileSize { op, mb } => format!("Size {} {mb} MB", op.symbol()),
            ConditionKind::FileAge { op, hours } => format!("Age {} {hours}h", op.symbol()),
            ConditionKind::PlatformIs { os } => format!("OS is {}", os.label()),
        };
        format!("{prefix}{body}")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NameMatchOp {
    #[default]
    Contains,
    StartsWith,
    EndsWith,
    Equals,
    Glob,
    Regex,
}

impl NameMatchOp {
    pub fn id(self) -> &'static str {
        match self {
            Self::Contains => "contains",
            Self::StartsWith => "starts_with",
            Self::EndsWith => "ends_with",
            Self::Equals => "equals",
            Self::Glob => "glob",
            Self::Regex => "regex",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "starts_with" => Self::StartsWith,
            "ends_with" => Self::EndsWith,
            "equals" => Self::Equals,
            "glob" => Self::Glob,
            "regex" => Self::Regex,
            _ => Self::Contains,
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Contains => "contains",
            Self::StartsWith => "starts with",
            Self::EndsWith => "ends with",
            Self::Equals => "equals",
            Self::Glob => "matches glob",
            Self::Regex => "matches regex",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    TvShow,
    Anime,
    Movie,
    #[default]
    AnyVideo,
}

impl MediaKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::TvShow => "tv_show",
            Self::Anime => "anime",
            Self::Movie => "movie",
            Self::AnyVideo => "any_video",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "tv_show" => Self::TvShow,
            "anime" => Self::Anime,
            "movie" => Self::Movie,
            _ => Self::AnyVideo,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::TvShow => "TV Show",
            Self::Anime => "Anime",
            Self::Movie => "Movie",
            Self::AnyVideo => "Any Video",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfPageOp {
    #[default]
    Gte,
    Lte,
    Gt,
    Lt,
}

impl PdfPageOp {
    pub fn id(self) -> &'static str {
        match self {
            Self::Gte => "gte",
            Self::Lte => "lte",
            Self::Gt => "gt",
            Self::Lt => "lt",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "lte" => Self::Lte,
            "gt" => Self::Gt,
            "lt" => Self::Lt,
            _ => Self::Gte,
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Gte => ">=",
            Self::Lte => "<=",
            Self::Gt => ">",
            Self::Lt => "<",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeAgeOp {
    #[default]
    Gte,
    Lte,
}

impl SizeAgeOp {
    pub fn id(self) -> &'static str {
        match self {
            Self::Gte => "gte",
            Self::Lte => "lte",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "lte" => Self::Lte,
            _ => Self::Gte,
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Gte => ">=",
            Self::Lte => "<=",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformOs {
    #[default]
    #[serde(rename = "mac_os", alias = "macos")]
    MacOS,
    Windows,
    Linux,
}

impl PlatformOs {
    pub fn id(self) -> &'static str {
        match self {
            Self::MacOS => "mac_os",
            Self::Windows => "windows",
            Self::Linux => "linux",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "windows" => Self::Windows,
            "linux" => Self::Linux,
            _ => Self::MacOS,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::MacOS => "macOS",
            Self::Windows => "Windows",
            Self::Linux => "Linux",
        }
    }

    pub fn is_current(self) -> bool {
        match self {
            Self::MacOS => cfg!(target_os = "macos"),
            Self::Windows => cfg!(target_os = "windows"),
            Self::Linux => cfg!(target_os = "linux"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConditionKind {
    ExtensionIn {
        extensions: Vec<String>,
    },
    NameMatches {
        #[serde(default)]
        op: NameMatchOp,
        value: String,
        #[serde(default)]
        case_sensitive: bool,
    },
    MediaParse {
        #[serde(default)]
        kind: MediaKind,
        #[serde(default = "default_true")]
        strip_brackets: bool,
        #[serde(default)]
        junk_words: String,
    },
    IsScreenshot {
        #[serde(default = "default_true")]
        use_os_metadata: bool,
        #[serde(default = "default_screenshot_pattern")]
        pattern: String,
    },
    PdfPages {
        #[serde(default)]
        op: PdfPageOp,
        pages: u32,
    },
    FileSize {
        #[serde(default)]
        op: SizeAgeOp,
        mb: u64,
    },
    FileAge {
        #[serde(default)]
        op: SizeAgeOp,
        hours: u64,
    },
    PlatformIs {
        #[serde(default)]
        os: PlatformOs,
    },
}

impl ConditionKind {
    pub fn type_id(&self) -> &'static str {
        match self {
            Self::ExtensionIn { .. } => "extension_in",
            Self::NameMatches { .. } => "name_matches",
            Self::MediaParse { .. } => "media_parse",
            Self::IsScreenshot { .. } => "is_screenshot",
            Self::PdfPages { .. } => "pdf_pages",
            Self::FileSize { .. } => "file_size",
            Self::FileAge { .. } => "file_age",
            Self::PlatformIs { .. } => "platform_is",
        }
    }

    pub fn default_for_type(id: &str) -> Self {
        match id {
            "name_matches" => Self::NameMatches {
                op: NameMatchOp::Contains,
                value: String::new(),
                case_sensitive: false,
            },
            "media_parse" => Self::MediaParse {
                kind: MediaKind::TvShow,
                strip_brackets: true,
                junk_words: crate::media::DEFAULT_JUNK_WORDS.into(),
            },
            "is_screenshot" => Self::IsScreenshot {
                use_os_metadata: true,
                pattern: default_screenshot_pattern(),
            },
            "pdf_pages" => Self::PdfPages {
                op: PdfPageOp::Gte,
                pages: 80,
            },
            "file_size" => Self::FileSize {
                op: SizeAgeOp::Gte,
                mb: 100,
            },
            "file_age" => Self::FileAge {
                op: SizeAgeOp::Gte,
                hours: 24,
            },
            "platform_is" => Self::PlatformIs {
                os: PlatformOs::MacOS,
            },
            _ => Self::ExtensionIn {
                extensions: vec!["pdf".into()],
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollisionPolicy {
    #[default]
    Skip,
    AutoRename,
    Overwrite,
}

impl CollisionPolicy {
    pub fn id(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::AutoRename => "auto_rename",
            Self::Overwrite => "overwrite",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "auto_rename" => Self::AutoRename,
            "overwrite" => Self::Overwrite,
            _ => Self::Skip,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuleAction {
    Move {
        destination: String,
        #[serde(default)]
        collision: CollisionPolicy,
    },
    Copy {
        destination: String,
        #[serde(default)]
        collision: CollisionPolicy,
    },
    Rename {
        pattern: String,
        #[serde(default)]
        collision: CollisionPolicy,
    },
    MoveToTrash,
    Delete,
    ExtractArchive {
        destination: String,
        #[serde(default)]
        delete_archive: bool,
    },
    InstallMacDmg {
        #[serde(default = "default_true")]
        delete_dmg: bool,
    },
    RunScript {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<String>,
        #[serde(default = "default_timeout_secs")]
        timeout_secs: u32,
    },
    Notify {
        title: String,
        message: String,
    },
}

impl RuleAction {
    pub fn type_id(&self) -> &'static str {
        match self {
            Self::Move { .. } => "move",
            Self::Copy { .. } => "copy",
            Self::Rename { .. } => "rename",
            Self::MoveToTrash => "move_to_trash",
            Self::Delete => "delete",
            Self::ExtractArchive { .. } => "extract_archive",
            Self::InstallMacDmg { .. } => "install_mac_dmg",
            Self::RunScript { .. } => "run_script",
            Self::Notify { .. } => "notify",
        }
    }

    pub fn default_for_type(id: &str) -> Self {
        match id {
            "copy" => Self::Copy {
                destination: "{downloads}/Sorted/{name}".into(),
                collision: CollisionPolicy::AutoRename,
            },
            "rename" => Self::Rename {
                pattern: "{date}_{name}".into(),
                collision: CollisionPolicy::AutoRename,
            },
            "move_to_trash" => Self::MoveToTrash,
            "delete" => Self::Delete,
            "extract_archive" => Self::ExtractArchive {
                destination: "{downloads}/Extracted/{stem}".into(),
                delete_archive: false,
            },
            "install_mac_dmg" => Self::InstallMacDmg { delete_dmg: true },
            "run_script" => Self::RunScript {
                program: String::new(),
                args: vec!["{path}".into()],
                working_dir: None,
                timeout_secs: default_timeout_secs(),
            },
            "notify" => Self::Notify {
                title: "HexaFlow".into(),
                message: "Matched {name}".into(),
            },
            _ => Self::Move {
                destination: "{downloads}/Sorted/{name}".into(),
                collision: CollisionPolicy::Skip,
            },
        }
    }

    pub fn short_label(&self) -> String {
        match self {
            Self::Move { destination, .. } => format!("Move to {destination}"),
            Self::Copy { destination, .. } => format!("Copy to {destination}"),
            Self::Rename { pattern, .. } => format!("Rename to {pattern}"),
            Self::MoveToTrash => "Move to Trash".into(),
            Self::Delete => "Delete permanently".into(),
            Self::ExtractArchive { destination, .. } => format!("Extract to {destination}"),
            Self::InstallMacDmg { .. } => "Install macOS DMG".into(),
            Self::RunScript { program, .. } => format!("Run {program}"),
            Self::Notify { title, .. } => format!("Notify: {title}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleBundle {
    #[serde(default = "default_bundle_version")]
    pub version: u32,
    #[serde(default)]
    pub watched_folders: Vec<WatchedFolder>,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

fn default_bundle_version() -> u32 {
    BUNDLE_VERSION
}

#[derive(Clone, Debug)]
pub struct ImportResult {
    pub bundle: RuleBundle,
    pub disabled_unsafe_rules: usize,
}

pub fn export_bundle_json(cfg: &FlowConfig) -> Result<String> {
    let bundle = RuleBundle {
        version: BUNDLE_VERSION,
        watched_folders: cfg.watched_folders.clone(),
        rules: cfg.rules.clone(),
    };
    Ok(serde_json::to_string_pretty(&bundle)? + "\n")
}

#[cfg(test)]
pub fn export_bundle_toml(cfg: &FlowConfig) -> Result<String> {
    let bundle = RuleBundle {
        version: BUNDLE_VERSION,
        watched_folders: cfg.watched_folders.clone(),
        rules: cfg.rules.clone(),
    };
    Ok(toml::to_string_pretty(&bundle)?)
}

pub fn import_bundle_str(raw: &str) -> Result<ImportResult> {
    let trimmed = raw.trim();
    let mut bundle: RuleBundle = if trimmed.starts_with('{') {
        serde_json::from_str(trimmed)
            .or_else(|json_err| toml::from_str(trimmed).map_err(|_| json_err))
            .context("Could not parse rules bundle as JSON or TOML")?
    } else {
        toml::from_str(trimmed)
            .or_else(|toml_err| serde_json::from_str(trimmed).map_err(|_| toml_err))
            .context("Could not parse rules bundle as TOML or JSON")?
    };

    ensure!(
        bundle.version <= BUNDLE_VERSION,
        "Unsupported bundle version {} (max {BUNDLE_VERSION})",
        bundle.version
    );

    let mut disabled_unsafe_rules = 0usize;
    for rule in &mut bundle.rules {
        validate_rule_regexes(rule)?;
        for action in &mut rule.actions {
            if let RuleAction::RunScript { timeout_secs, .. } = action {
                *timeout_secs =
                    (*timeout_secs).clamp(MIN_SCRIPT_TIMEOUT_SECS, MAX_SCRIPT_TIMEOUT_SECS);
            }
        }
        if rule.has_unsafe_action() && rule.enabled {
            rule.enabled = false;
            disabled_unsafe_rules += 1;
        }
    }

    Ok(ImportResult {
        bundle,
        disabled_unsafe_rules,
    })
}

pub fn validate_rule_regexes(rule: &Rule) -> Result<()> {
    for cond in &rule.conditions {
        match &cond.kind {
            ConditionKind::NameMatches {
                op: NameMatchOp::Regex,
                value,
                case_sensitive,
            } if !value.is_empty() => {
                RegexBuilder::new(value)
                    .case_insensitive(!case_sensitive)
                    .dfa_size_limit(REGEX_DFA_LIMIT)
                    .build()
                    .with_context(|| format!("Rule '{}' has invalid regex '{value}'", rule.name))?;
            }
            ConditionKind::IsScreenshot { pattern, .. } if !pattern.is_empty() => {
                RegexBuilder::new(pattern)
                    .dfa_size_limit(REGEX_DFA_LIMIT)
                    .build()
                    .with_context(|| {
                        format!(
                            "Rule '{}' has invalid screenshot pattern '{pattern}'",
                            rule.name
                        )
                    })?;
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn merge_bundle(cfg: &mut FlowConfig, bundle: RuleBundle) -> (usize, usize) {
    let mut added_folders = 0usize;
    for folder in bundle.watched_folders {
        if !cfg
            .watched_folders
            .iter()
            .any(|f| f.id == folder.id || f.path == folder.path)
        {
            cfg.watched_folders.push(folder);
            added_folders += 1;
        }
    }
    let mut added_rules = 0usize;
    for rule in bundle.rules {
        if !cfg.rules.iter().any(|r| r.id == rule.id) {
            cfg.rules.push(rule);
            added_rules += 1;
        }
    }
    (added_folders, added_rules)
}

pub fn parse_extensions_csv(raw: &str) -> Vec<String> {
    raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    if let Err(err) = fs::rename(&tmp, path) {
        #[cfg(windows)]
        {
            let _ = fs::remove_file(path);
            fs::rename(&tmp, path).map_err(|_| err)?;
            return Ok(());
        }
        #[cfg(not(windows))]
        {
            let _ = fs::remove_file(&tmp);
            return Err(err.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_export_disables_unsafe_rules_and_clamps_timeout() {
        let cfg = FlowConfig {
            watched_folders: vec![WatchedFolder {
                id: "dl".into(),
                label: "Downloads".into(),
                path: "{downloads}".into(),
                recursive: false,
                enabled: true,
            }],
            rules: vec![
                Rule {
                    id: "safe".into(),
                    name: "Safe Move".into(),
                    enabled: true,
                    stop_on_match: true,
                    notify_on_run: false,
                    folder_id: Some("dl".into()),
                    match_mode: MatchMode::All,
                    conditions: vec![Condition::new(ConditionKind::ExtensionIn {
                        extensions: vec!["pdf".into()],
                    })],
                    actions: vec![RuleAction::Move {
                        destination: "{downloads}/pdf/{name}".into(),
                        collision: CollisionPolicy::Skip,
                    }],
                },
                Rule {
                    id: "script".into(),
                    name: "Script Rule".into(),
                    enabled: true,
                    stop_on_match: true,
                    notify_on_run: false,
                    folder_id: Some("dl".into()),
                    match_mode: MatchMode::All,
                    conditions: vec![],
                    actions: vec![RuleAction::RunScript {
                        program: "/usr/bin/env".into(),
                        args: vec!["echo".into(), "{path}".into()],
                        working_dir: None,
                        timeout_secs: 9999,
                    }],
                },
                Rule {
                    id: "del".into(),
                    name: "Delete Rule".into(),
                    enabled: true,
                    stop_on_match: true,
                    notify_on_run: false,
                    folder_id: Some("dl".into()),
                    match_mode: MatchMode::All,
                    conditions: vec![],
                    actions: vec![RuleAction::Delete],
                },
            ],
            ..FlowConfig::default()
        };

        let json = export_bundle_json(&cfg).unwrap();
        let imported = import_bundle_str(&json).unwrap();
        assert_eq!(imported.disabled_unsafe_rules, 2);
        assert!(imported.bundle.rules[0].enabled);
        assert!(!imported.bundle.rules[1].enabled);
        assert!(!imported.bundle.rules[2].enabled);
        if let RuleAction::RunScript { timeout_secs, .. } = &imported.bundle.rules[1].actions[0] {
            assert_eq!(*timeout_secs, MAX_SCRIPT_TIMEOUT_SECS);
        } else {
            panic!("expected RunScript");
        }

        // TOML roundtrip also works.
        let toml_raw = export_bundle_toml(&cfg).unwrap();
        let from_toml = import_bundle_str(&toml_raw).unwrap();
        assert_eq!(from_toml.disabled_unsafe_rules, 2);
        assert_eq!(from_toml.bundle.rules.len(), 3);
    }

    #[test]
    fn import_rejects_invalid_regex() {
        let bad = r#"{"version":1,"watched_folders":[],"rules":[{"id":"r1","name":"Bad","enabled":true,"conditions":[{"type":"name_matches","op":"regex","value":"[unclosed"}],"actions":[]}]}"#;
        assert!(import_bundle_str(bad).is_err());
    }
}
