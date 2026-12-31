//! IF-THEN evaluation pipeline (shared by live watcher, manual sweep, and dry-run)
//! and safe cross-platform action execution.
use crate::history::{HistoryEntry, HistoryStore, UndoOp};
use crate::media::{
    DEFAULT_JUNK_WORDS, MediaInfo, build_junk_regex_pattern, parse_media_with_regex,
};
use crate::pdf::count_pdf_pages;
use crate::protocol::Tone;
use crate::rules::{
    CollisionPolicy, Condition, ConditionKind, FlowConfig, MatchMode, MediaKind, NameMatchOp,
    PdfPageOp, REGEX_DFA_LIMIT, Rule, RuleAction, SizeAgeOp,
};
use crate::template::{
    DirRoots, TemplateContext, expand_path, expand_text, normalize_separators, safe_filename_only,
};
use anyhow::{Context, Result, bail};
use chrono::Local;
use flate2::read::GzDecoder;
use regex::{Regex, RegexBuilder};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const MAX_REGEX_CACHE_ENTRIES: usize = 32;

#[derive(Default)]
pub struct RegexCache {
    entries: HashMap<(String, bool), Regex>,
}

impl RegexCache {
    pub fn get_or_compile(&mut self, pattern: &str, case_sensitive: bool) -> Option<&Regex> {
        let key = (pattern.to_owned(), case_sensitive);
        if !self.entries.contains_key(&key) {
            if self.entries.len() >= MAX_REGEX_CACHE_ENTRIES {
                self.entries.clear();
            }
            let re = RegexBuilder::new(pattern)
                .case_insensitive(!case_sensitive)
                .dfa_size_limit(REGEX_DFA_LIMIT)
                .build()
                .ok()?;
            self.entries.insert(key.clone(), re);
        }
        self.entries.get(&key)
    }

    pub fn get_or_compile_junk(&mut self, words_raw: &str) -> Option<&Regex> {
        let trimmed = words_raw.trim();
        if trimmed.is_empty() || trimmed == DEFAULT_JUNK_WORDS {
            return None;
        }
        let pattern = build_junk_regex_pattern(trimmed)?;
        self.get_or_compile(&pattern, true)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        if self.entries.capacity() > MAX_REGEX_CACHE_ENTRIES {
            self.entries.shrink_to_fit();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct PlannedAction {
    pub action: RuleAction,
    pub preview: String,
}

#[derive(Clone, Debug)]
pub struct PlannedRuleMatch {
    pub rule_name: String,
    pub notify_on_run: bool,
    pub source: PathBuf,
    pub captures: Vec<String>,
    pub media: Option<MediaInfo>,
    pub actions: Vec<PlannedAction>,
}

pub fn should_ignore_file(path: &Path, config: &FlowConfig) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    if config.ignore_hidden && name.starts_with('.') {
        return true;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    !ext.is_empty()
        && config
            .ignore_extensions
            .iter()
            .any(|ig| ig.eq_ignore_ascii_case(&ext))
}

/// Pure read-only evaluation of one specific rule (used when testing/running a selected rule).
pub fn evaluate_single_rule(
    path: &Path,
    folder_id: Option<&str>,
    rule: &Rule,
    config: &FlowConfig,
    roots: &DirRoots,
    cache: &mut RegexCache,
) -> Option<PlannedRuleMatch> {
    if should_ignore_file(path, config) {
        return None;
    }
    if let Some(target_folder) = &rule.folder_id
        && folder_id != Some(target_folder.as_str())
    {
        return None;
    }
    let name = path.file_name().and_then(|n| n.to_str())?;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut cached_pdf_pages: Option<Option<u32>> = None;
    let mut captures: Vec<String> = Vec::new();
    let mut media_info: Option<MediaInfo> = None;

    if eval_rule_conditions(
        rule,
        path,
        name,
        stem,
        &ext,
        cache,
        &mut cached_pdf_pages,
        &mut captures,
        &mut media_info,
    ) {
        let ctx = TemplateContext {
            path: path.to_path_buf(),
            captures: captures.clone(),
            media: media_info.clone(),
            dest: None,
            now: Local::now(),
            roots: roots.clone(),
        };
        let planned_actions = plan_actions(&rule.actions, &ctx);
        Some(PlannedRuleMatch {
            rule_name: rule.name.clone(),
            notify_on_run: rule.notify_on_run,
            source: path.to_path_buf(),
            captures,
            media: media_info,
            actions: planned_actions,
        })
    } else {
        None
    }
}

/// Pure read-only evaluation used by live watcher, manual sweep, and Dry-Run Tester.
pub fn evaluate_file(
    path: &Path,
    folder_id: Option<&str>,
    config: &FlowConfig,
    roots: &DirRoots,
    cache: &mut RegexCache,
) -> Vec<PlannedRuleMatch> {
    if should_ignore_file(path, config) {
        return Vec::new();
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut matches = Vec::new();
    let mut cached_pdf_pages: Option<Option<u32>> = None;

    for rule in &config.rules {
        if !rule.enabled {
            continue;
        }
        if let Some(target_folder) = &rule.folder_id
            && folder_id != Some(target_folder.as_str())
        {
            continue;
        }

        let mut captures: Vec<String> = Vec::new();
        let mut media_info: Option<MediaInfo> = None;

        if eval_rule_conditions(
            rule,
            path,
            name,
            stem,
            &ext,
            cache,
            &mut cached_pdf_pages,
            &mut captures,
            &mut media_info,
        ) {
            let ctx = TemplateContext {
                path: path.to_path_buf(),
                captures: captures.clone(),
                media: media_info.clone(),
                dest: None,
                now: Local::now(),
                roots: roots.clone(),
            };
            let planned_actions = plan_actions(&rule.actions, &ctx);
            matches.push(PlannedRuleMatch {
                rule_name: rule.name.clone(),
                notify_on_run: rule.notify_on_run,
                source: path.to_path_buf(),
                captures,
                media: media_info,
                actions: planned_actions,
            });
            if rule.stop_on_match {
                break;
            }
        }
    }

    matches
}

#[allow(clippy::too_many_arguments)]
fn eval_rule_conditions(
    rule: &Rule,
    path: &Path,
    name: &str,
    stem: &str,
    ext: &str,
    cache: &mut RegexCache,
    cached_pdf_pages: &mut Option<Option<u32>>,
    captures: &mut Vec<String>,
    media_info: &mut Option<MediaInfo>,
) -> bool {
    if rule.conditions.is_empty() {
        return true;
    }
    match rule.match_mode {
        MatchMode::All => {
            for cond in &rule.conditions {
                if !eval_condition(
                    cond,
                    path,
                    name,
                    stem,
                    ext,
                    cache,
                    cached_pdf_pages,
                    captures,
                    media_info,
                ) {
                    return false;
                }
            }
            true
        }
        MatchMode::Any => {
            let mut matched = false;
            for cond in &rule.conditions {
                if eval_condition(
                    cond,
                    path,
                    name,
                    stem,
                    ext,
                    cache,
                    cached_pdf_pages,
                    captures,
                    media_info,
                ) {
                    matched = true;
                    break;
                }
            }
            matched
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_condition(
    cond: &Condition,
    path: &Path,
    name: &str,
    stem: &str,
    ext: &str,
    cache: &mut RegexCache,
    cached_pdf_pages: &mut Option<Option<u32>>,
    captures: &mut Vec<String>,
    media_info: &mut Option<MediaInfo>,
) -> bool {
    let raw = match &cond.kind {
        ConditionKind::ExtensionIn { extensions } => {
            !ext.is_empty() && extensions.iter().any(|e| e.eq_ignore_ascii_case(ext))
        }
        ConditionKind::NameMatches {
            op,
            value,
            case_sensitive,
        } => {
            if value.is_empty() {
                false
            } else {
                match op {
                    NameMatchOp::Contains => {
                        if *case_sensitive {
                            name.contains(value.as_str())
                        } else {
                            name.to_ascii_lowercase()
                                .contains(&value.to_ascii_lowercase())
                        }
                    }
                    NameMatchOp::StartsWith => {
                        if *case_sensitive {
                            name.starts_with(value.as_str())
                        } else {
                            name.to_ascii_lowercase()
                                .starts_with(&value.to_ascii_lowercase())
                        }
                    }
                    NameMatchOp::EndsWith => {
                        if *case_sensitive {
                            name.ends_with(value.as_str())
                        } else {
                            name.to_ascii_lowercase()
                                .ends_with(&value.to_ascii_lowercase())
                        }
                    }
                    NameMatchOp::Equals => {
                        if *case_sensitive {
                            name == value
                        } else {
                            name.eq_ignore_ascii_case(value)
                        }
                    }
                    NameMatchOp::Glob => glob_match(value, name, *case_sensitive),
                    NameMatchOp::Regex => {
                        if let Some(re) = cache.get_or_compile(value, *case_sensitive) {
                            if let Some(caps) = re.captures(name) {
                                if !cond.negate {
                                    captures.clear();
                                    for i in 0..caps.len().min(10) {
                                        captures.push(
                                            caps.get(i)
                                                .map(|m| m.as_str().to_owned())
                                                .unwrap_or_default(),
                                        );
                                    }
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    }
                }
            }
        }
        ConditionKind::MediaParse {
            kind,
            strip_brackets,
            junk_words,
        } => {
            let cached_junk = cache.get_or_compile_junk(junk_words);
            let info = parse_media_with_regex(stem, *strip_brackets, junk_words, cached_junk);
            let ok = match kind {
                MediaKind::AnyVideo => true,
                other => info.kind == *other,
            };
            if ok && !cond.negate {
                *media_info = Some(info);
            }
            ok
        }
        ConditionKind::IsScreenshot {
            use_os_metadata,
            pattern,
        } => {
            let by_name = if !pattern.is_empty() {
                cache
                    .get_or_compile(pattern, false)
                    .is_some_and(|re| re.is_match(name))
            } else {
                let lower = name.to_ascii_lowercase();
                lower.starts_with("screenshot") || lower.starts_with("screen shot")
            };
            if by_name {
                true
            } else if *use_os_metadata && path.is_file() {
                has_os_screenshot_metadata(path)
            } else {
                false
            }
        }
        ConditionKind::PdfPages { op, pages } => {
            if ext != "pdf" {
                false
            } else {
                let count = *cached_pdf_pages.get_or_insert_with(|| {
                    if path.is_file() {
                        count_pdf_pages(path)
                    } else {
                        None
                    }
                });
                match count {
                    Some(actual) => match op {
                        PdfPageOp::Gte => actual >= *pages,
                        PdfPageOp::Lte => actual <= *pages,
                        PdfPageOp::Gt => actual > *pages,
                        PdfPageOp::Lt => actual < *pages,
                    },
                    None => false,
                }
            }
        }
        ConditionKind::FileSize { op, mb } => {
            let Ok(meta) = fs::metadata(path) else {
                return false;
            };
            let threshold = mb.saturating_mul(1024 * 1024);
            match op {
                SizeAgeOp::Gte => meta.len() >= threshold,
                SizeAgeOp::Lte => meta.len() <= threshold,
            }
        }
        ConditionKind::FileAge { op, hours } => {
            let Ok(meta) = fs::metadata(path) else {
                return false;
            };
            let Ok(modified) = meta.modified() else {
                return false;
            };
            let age_secs = SystemTime::now()
                .duration_since(modified)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let threshold_secs = hours.saturating_mul(3600);
            match op {
                SizeAgeOp::Gte => age_secs >= threshold_secs,
                SizeAgeOp::Lte => age_secs <= threshold_secs,
            }
        }
        ConditionKind::PlatformIs { os } => os.is_current(),
    };

    if cond.negate { !raw } else { raw }
}

fn plan_actions(actions: &[RuleAction], base_ctx: &TemplateContext) -> Vec<PlannedAction> {
    let mut ctx = base_ctx.clone();
    let mut out = Vec::with_capacity(actions.len());
    for action in actions {
        match action {
            RuleAction::Move { destination, .. } => {
                let dest = normalize_separators(&expand_path(destination, &ctx));
                ctx.dest = Some(dest.clone());
                ctx.path = dest.clone();
                out.push(PlannedAction {
                    action: action.clone(),
                    preview: format!("Move -> {}", dest.display()),
                });
            }
            RuleAction::Copy { destination, .. } => {
                let dest = normalize_separators(&expand_path(destination, &ctx));
                ctx.dest = Some(dest.clone());
                out.push(PlannedAction {
                    action: action.clone(),
                    preview: format!("Copy -> {}", dest.display()),
                });
            }
            RuleAction::Rename { pattern, .. } => {
                let new_name = safe_filename_only(&expand_text(pattern, &ctx));
                let dest = ctx
                    .path
                    .parent()
                    .map(|p| p.join(&new_name))
                    .unwrap_or_else(|| PathBuf::from(&new_name));
                ctx.dest = Some(dest.clone());
                ctx.path = dest.clone();
                out.push(PlannedAction {
                    action: action.clone(),
                    preview: format!("Rename -> {new_name}"),
                });
            }
            RuleAction::MoveToTrash => out.push(PlannedAction {
                action: action.clone(),
                preview: "Move to Trash".into(),
            }),
            RuleAction::Delete => out.push(PlannedAction {
                action: action.clone(),
                preview: "Delete permanently".into(),
            }),
            RuleAction::ExtractArchive { destination, .. } => {
                let dest = normalize_separators(&expand_path(destination, &ctx));
                ctx.dest = Some(dest.clone());
                out.push(PlannedAction {
                    action: action.clone(),
                    preview: format!("Extract -> {}", dest.display()),
                });
            }
            RuleAction::InstallMacDmg { delete_dmg } => out.push(PlannedAction {
                action: action.clone(),
                preview: if *delete_dmg {
                    "Install macOS DMG -> /Applications (delete DMG)".into()
                } else {
                    "Install macOS DMG -> /Applications".into()
                },
            }),
            RuleAction::RunScript { program, args, .. } => {
                let expanded_args: Vec<String> =
                    args.iter().map(|a| expand_text(a, &ctx)).collect();
                out.push(PlannedAction {
                    action: action.clone(),
                    preview: format!("Run `{program} {}`", expanded_args.join(" ")),
                });
            }
            RuleAction::Notify { title, message } => {
                let t = expand_text(title, &ctx);
                let m = expand_text(message, &ctx);
                out.push(PlannedAction {
                    action: action.clone(),
                    preview: format!("Notify: {t} — {m}"),
                });
            }
        }
    }
    out
}

pub fn execute_matches<F>(
    matches: &[PlannedRuleMatch],
    roots: &DirRoots,
    history: &mut HistoryStore,
    mut on_notify: F,
) -> Vec<HistoryEntry>
where
    F: FnMut(String, String),
{
    let mut created = Vec::new();
    for m in matches {
        let mut current_path = m.source.clone();
        let mut last_dest: Option<PathBuf> = None;
        let rule_start_idx = created.len();
        let mut explicit_notify_sent = false;

        for planned in &m.actions {
            if !current_path.exists()
                && !matches!(
                    planned.action,
                    RuleAction::Notify { .. } | RuleAction::RunScript { .. }
                )
            {
                break;
            }
            let ctx = TemplateContext {
                path: current_path.clone(),
                captures: m.captures.clone(),
                media: m.media.clone(),
                dest: last_dest.clone(),
                now: Local::now(),
                roots: roots.clone(),
            };
            let source_str = current_path.to_string_lossy().into_owned();

            match &planned.action {
                RuleAction::Move {
                    destination,
                    collision,
                } => {
                    let target = normalize_separators(&expand_path(destination, &ctx));
                    match execute_move(&current_path, &target, *collision) {
                        Ok(Some(final_dest)) => {
                            let entry = history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Moved to {}", final_dest.display()),
                                Tone::Ok,
                                Some(UndoOp::MoveBack {
                                    from: final_dest.clone(),
                                    to: current_path.clone(),
                                }),
                            );
                            created.push(entry);
                            current_path = final_dest.clone();
                            last_dest = Some(final_dest);
                        }
                        Ok(None) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Skipped (exists: {})", target.display()),
                                Tone::Neutral,
                                None,
                            ));
                        }
                        Err(err) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Move failed: {err}"),
                                Tone::Error,
                                None,
                            ));
                        }
                    }
                }
                RuleAction::Copy {
                    destination,
                    collision,
                } => {
                    let target = normalize_separators(&expand_path(destination, &ctx));
                    match execute_copy(&current_path, &target, *collision) {
                        Ok(Some(final_dest)) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Copied to {}", final_dest.display()),
                                Tone::Ok,
                                Some(UndoOp::RemoveCopy {
                                    created: final_dest.clone(),
                                }),
                            ));
                            last_dest = Some(final_dest);
                        }
                        Ok(None) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Skipped copy (exists: {})", target.display()),
                                Tone::Neutral,
                                None,
                            ));
                        }
                        Err(err) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Copy failed: {err}"),
                                Tone::Error,
                                None,
                            ));
                        }
                    }
                }
                RuleAction::Rename { pattern, collision } => {
                    let new_name = safe_filename_only(&expand_text(pattern, &ctx));
                    let target = current_path
                        .parent()
                        .map(|p| p.join(&new_name))
                        .unwrap_or_else(|| PathBuf::from(&new_name));
                    match execute_move(&current_path, &target, *collision) {
                        Ok(Some(final_dest)) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Renamed to {}", final_dest.display()),
                                Tone::Ok,
                                Some(UndoOp::MoveBack {
                                    from: final_dest.clone(),
                                    to: current_path.clone(),
                                }),
                            ));
                            current_path = final_dest.clone();
                            last_dest = Some(final_dest);
                        }
                        Ok(None) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Skipped rename (exists: {})", target.display()),
                                Tone::Neutral,
                                None,
                            ));
                        }
                        Err(err) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Rename failed: {err}"),
                                Tone::Error,
                                None,
                            ));
                        }
                    }
                }
                RuleAction::MoveToTrash => match trash::delete(&current_path) {
                    Ok(()) => {
                        created.push(history.push(
                            &m.rule_name,
                            &source_str,
                            "Moved to Trash",
                            Tone::Ok,
                            None,
                        ));
                    }
                    Err(err) => {
                        created.push(history.push(
                            &m.rule_name,
                            &source_str,
                            format!("Trash failed: {err}"),
                            Tone::Error,
                            None,
                        ));
                    }
                },
                RuleAction::Delete => match fs::remove_file(&current_path) {
                    Ok(()) => {
                        created.push(history.push(
                            &m.rule_name,
                            &source_str,
                            "Deleted permanently",
                            Tone::Warn,
                            None,
                        ));
                    }
                    Err(err) => {
                        created.push(history.push(
                            &m.rule_name,
                            &source_str,
                            format!("Delete failed: {err}"),
                            Tone::Error,
                            None,
                        ));
                    }
                },
                RuleAction::ExtractArchive {
                    destination,
                    delete_archive,
                } => {
                    let target = normalize_separators(&expand_path(destination, &ctx));
                    match extract_archive_safe(&current_path, &target) {
                        Ok(count) => {
                            if *delete_archive {
                                let _ = fs::remove_file(&current_path);
                            }
                            last_dest = Some(target.clone());
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Extracted {count} file(s) to {}", target.display()),
                                Tone::Ok,
                                None,
                            ));
                        }
                        Err(err) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Extract failed: {err}"),
                                Tone::Error,
                                None,
                            ));
                        }
                    }
                }
                RuleAction::InstallMacDmg { delete_dmg } => {
                    match install_mac_dmg(&current_path, *delete_dmg) {
                        Ok((summary, tone)) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                summary,
                                tone,
                                None,
                            ));
                        }
                        Err(err) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("DMG install failed: {err}"),
                                Tone::Error,
                                None,
                            ));
                        }
                    }
                }
                RuleAction::RunScript {
                    program,
                    args,
                    working_dir,
                    timeout_secs,
                } => {
                    let expanded_args: Vec<String> =
                        args.iter().map(|a| expand_text(a, &ctx)).collect();
                    let cwd = working_dir
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(|w| expand_path(w, &ctx));
                    match run_script_safe(
                        program,
                        &expanded_args,
                        cwd.as_deref(),
                        *timeout_secs,
                        &current_path,
                        &m.rule_name,
                    ) {
                        Ok(msg) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                msg,
                                Tone::Ok,
                                None,
                            ));
                        }
                        Err(err) => {
                            created.push(history.push(
                                &m.rule_name,
                                &source_str,
                                format!("Script failed: {err}"),
                                Tone::Error,
                                None,
                            ));
                        }
                    }
                }
                RuleAction::Notify { title, message } => {
                    let t = expand_text(title, &ctx);
                    let msg = expand_text(message, &ctx);
                    on_notify(t.clone(), msg.clone());
                    explicit_notify_sent = true;
                    created.push(history.push(
                        &m.rule_name,
                        &source_str,
                        format!("Notified: {t}"),
                        Tone::Accent,
                        None,
                    ));
                }
            }
        }

        if m.notify_on_run && !explicit_notify_sent {
            let summaries: Vec<&str> = created[rule_start_idx..]
                .iter()
                .filter(|e| e.tone != Tone::Neutral)
                .map(|e| e.summary.as_str())
                .collect();
            if !summaries.is_empty() {
                on_notify(m.rule_name.clone(), summaries.join(" · "));
            }
        }
    }
    created
}

fn resolve_collision(target: &Path, policy: CollisionPolicy) -> Option<PathBuf> {
    if !target.exists() {
        return Some(target.to_path_buf());
    }
    match policy {
        CollisionPolicy::Skip => None,
        CollisionPolicy::Overwrite => Some(target.to_path_buf()),
        CollisionPolicy::AutoRename => {
            let parent = target.parent().unwrap_or_else(|| Path::new("."));
            let stem = target
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("file");
            let ext = target
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{e}"))
                .unwrap_or_default();
            for n in 1..=9999 {
                let candidate = parent.join(format!("{stem} ({n}){ext}"));
                if !candidate.exists() {
                    return Some(candidate);
                }
            }
            None
        }
    }
}

fn execute_move(src: &Path, target: &Path, policy: CollisionPolicy) -> Result<Option<PathBuf>> {
    if src == target {
        return Ok(None);
    }
    let Some(final_dest) = resolve_collision(target, policy) else {
        return Ok(None);
    };
    if let Some(parent) = final_dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if policy == CollisionPolicy::Overwrite && final_dest.exists() {
        let _ = fs::remove_file(&final_dest);
    }
    if fs::rename(src, &final_dest).is_err() {
        fs::copy(src, &final_dest)?;
        fs::remove_file(src)?;
    }
    Ok(Some(final_dest))
}

fn execute_copy(src: &Path, target: &Path, policy: CollisionPolicy) -> Result<Option<PathBuf>> {
    if src == target {
        return Ok(None);
    }
    let Some(final_dest) = resolve_collision(target, policy) else {
        return Ok(None);
    };
    if let Some(parent) = final_dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(src, &final_dest)?;
    Ok(Some(final_dest))
}

/// Pure-Rust zip/tar/tar.gz extractor with strict zip-slip confinement.
pub fn extract_archive_safe(archive: &Path, dest_root: &Path) -> Result<usize> {
    let lower = archive
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    fs::create_dir_all(dest_root)?;

    if lower.ends_with(".zip") {
        let file = File::open(archive)?;
        let mut zip = zip::ZipArchive::new(file)?;
        let mut count = 0usize;
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i)?;
            let enclosed = safe_archive_entry_path(entry.name())
                .with_context(|| format!("Rejected unsafe archive entry '{}'", entry.name()))?;
            let out_path = dest_root.join(enclosed);
            if entry.is_dir() {
                fs::create_dir_all(&out_path)?;
            } else {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut out_file = File::create(&out_path)?;
                std::io::copy(&mut entry, &mut out_file)?;
                count += 1;
            }
        }
        Ok(count)
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        let file = File::open(archive)?;
        let dec = GzDecoder::new(file);
        extract_tar_stream(tar::Archive::new(dec), dest_root)
    } else if lower.ends_with(".tar") {
        let file = File::open(archive)?;
        extract_tar_stream(tar::Archive::new(file), dest_root)
    } else {
        bail!("Unsupported archive format (supported: .zip, .tar, .tar.gz, .tgz)");
    }
}

fn extract_tar_stream<R: Read>(mut archive: tar::Archive<R>, dest_root: &Path) -> Result<usize> {
    let mut count = 0usize;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let etype = entry.header().entry_type();
        if etype.is_symlink() || etype.is_hard_link() {
            bail!("Rejected symlink/hardlink entry in archive");
        }
        let raw_path = entry.path()?.into_owned();
        let enclosed = safe_archive_entry_path(&raw_path.to_string_lossy())
            .with_context(|| format!("Rejected unsafe tar entry '{}'", raw_path.display()))?;
        let out_path = dest_root.join(enclosed);
        if etype.is_dir() {
            fs::create_dir_all(&out_path)?;
        } else if etype.is_file() {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out_file = File::create(&out_path)?;
            std::io::copy(&mut entry, &mut out_file)?;
            count += 1;
        }
    }
    Ok(count)
}

fn safe_archive_entry_path(raw: &str) -> Result<PathBuf> {
    if raw.contains('\0') {
        bail!("NUL byte in archive entry");
    }
    let normalized = raw.replace('\\', "/");
    let p = Path::new(&normalized);
    if p.is_absolute() {
        bail!("Absolute archive path");
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("Path traversal in archive entry");
            }
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("Empty archive entry path");
    }
    Ok(clean)
}

#[cfg(target_os = "macos")]
fn has_os_screenshot_metadata(path: &Path) -> bool {
    Command::new("xattr")
        .args(["-p", "com.apple.metadata:kMDItemIsScreenCapture"])
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(not(target_os = "macos"))]
fn has_os_screenshot_metadata(_path: &Path) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn install_mac_dmg(dmg_path: &Path, delete_dmg: bool) -> Result<(String, Tone)> {
    let mount_point = std::env::temp_dir().join(format!(
        "hexaflow_dmg_{}_{}",
        std::process::id(),
        Local::now().timestamp_millis()
    ));
    fs::create_dir_all(&mount_point)?;

    let attached = Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-quiet", "-mountpoint"])
        .arg(&mount_point)
        .arg(dmg_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !attached {
        let _ = fs::remove_dir(&mount_point);
        bail!("hdiutil failed to attach DMG");
    }

    let mut installed_apps = Vec::new();
    if let Ok(entries) = fs::read_dir(&mount_point) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("app")
                && let Some(app_name) = p.file_name()
            {
                let target = PathBuf::from("/Applications").join(app_name);
                let ok = Command::new("ditto")
                    .arg(&p)
                    .arg(&target)
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if ok {
                    installed_apps.push(app_name.to_string_lossy().into_owned());
                }
            }
        }
    }

    let _ = Command::new("hdiutil")
        .args(["detach", "-quiet", "-force"])
        .arg(&mount_point)
        .status();
    let _ = fs::remove_dir(&mount_point);

    if installed_apps.is_empty() {
        return Ok(("No .app found inside DMG".into(), Tone::Warn));
    }
    if delete_dmg {
        let _ = fs::remove_file(dmg_path);
    }
    Ok((format!("Installed {}", installed_apps.join(", ")), Tone::Ok))
}

#[cfg(not(target_os = "macos"))]
fn install_mac_dmg(_dmg_path: &Path, _delete_dmg: bool) -> Result<(String, Tone)> {
    Ok(("Skipped (macOS-only action)".into(), Tone::Neutral))
}

/// Direct exec (no shell) with bounded timeout polling and stderr tail capture.
pub fn run_script_safe(
    program: &str,
    args: &[String],
    working_dir: Option<&Path>,
    timeout_secs: u32,
    file_path: &Path,
    rule_name: &str,
) -> Result<String> {
    let prog = program.trim();
    if prog.is_empty() {
        bail!("Script program path is empty");
    }
    let timeout = Duration::from_secs(u64::from(timeout_secs.clamp(1, 300)));
    let file_name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    let mut cmd = Command::new(prog);
    cmd.args(args)
        .env("HEXAFLOW_PATH", file_path)
        .env("HEXAFLOW_NAME", file_name)
        .env("HEXAFLOW_RULE", rule_name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("Could not spawn '{prog}'"))?;

    // Drain stderr concurrently so scripts emitting >64 KB never deadlock on the OS pipe buffer.
    let stderr_handle = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            let mut chunk = [0u8; 1024];
            while let Ok(n) = stderr.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if kept.len() < 4096 {
                    let take = n.min(4096 - kept.len());
                    kept.extend_from_slice(&chunk[..take]);
                }
            }
            kept
        })
    });

    let start = Instant::now();

    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = stderr_handle {
                let _ = h.join();
            }
            bail!("Timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    let mut stderr_tail = String::new();
    if let Some(h) = stderr_handle
        && let Ok(buf) = h.join()
    {
        let text = String::from_utf8_lossy(&buf);
        if let Some(line) = text.lines().rev().find(|l| !l.trim().is_empty()) {
            stderr_tail = line.trim().chars().take(160).collect();
        }
    }

    if status.success() {
        Ok(format!("Ran {prog} (exit 0)"))
    } else if stderr_tail.is_empty() {
        bail!("Exit status {}", status.code().unwrap_or(-1));
    } else {
        bail!("Exit {}: {stderr_tail}", status.code().unwrap_or(-1));
    }
}

/// Simple `*` and `?` glob matcher (stdlib only).
pub fn glob_match(pattern: &str, text: &str, case_sensitive: bool) -> bool {
    let p: Vec<char> = if case_sensitive {
        pattern.chars().collect()
    } else {
        pattern.to_ascii_lowercase().chars().collect()
    };
    let t: Vec<char> = if case_sensitive {
        text.chars().collect()
    } else {
        text.to_ascii_lowercase().chars().collect()
    };
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn collision_policies_skip_autorename_and_overwrite() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("doc.pdf");
        fs::write(&target, b"existing").unwrap();

        // Skip
        let s1 = dir.path().join("src1.pdf");
        fs::write(&s1, b"new1").unwrap();
        assert_eq!(
            execute_move(&s1, &target, CollisionPolicy::Skip).unwrap(),
            None
        );
        assert!(s1.exists());
        assert_eq!(fs::read(&target).unwrap(), b"existing");

        // AutoRename
        let s2 = dir.path().join("src2.pdf");
        fs::write(&s2, b"new2").unwrap();
        let renamed = execute_move(&s2, &target, CollisionPolicy::AutoRename)
            .unwrap()
            .unwrap();
        assert_eq!(renamed, dir.path().join("doc (1).pdf"));
        assert_eq!(fs::read(&renamed).unwrap(), b"new2");

        // Overwrite
        let s3 = dir.path().join("src3.pdf");
        fs::write(&s3, b"new3").unwrap();
        let over = execute_move(&s3, &target, CollisionPolicy::Overwrite)
            .unwrap()
            .unwrap();
        assert_eq!(over, target);
        assert_eq!(fs::read(&target).unwrap(), b"new3");
    }

    #[test]
    fn zip_extraction_rejects_zip_slip() {
        let dir = tempdir().unwrap();
        let zip_path = dir.path().join("evil.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../escape.txt", opts).unwrap();
            zw.write_all(b"pwned").unwrap();
            zw.finish().unwrap();
        }
        let dest = dir.path().join("out");
        assert!(extract_archive_safe(&zip_path, &dest).is_err());
        assert!(!dir.path().join("escape.txt").exists());

        // Safe zip succeeds.
        let safe_zip = dir.path().join("good.zip");
        {
            let f = File::create(&safe_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("folder/hello.txt", opts).unwrap();
            zw.write_all(b"ok").unwrap();
            zw.finish().unwrap();
        }
        let n = extract_archive_safe(&safe_zip, &dest).unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            fs::read_to_string(dest.join("folder/hello.txt")).unwrap(),
            "ok"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_script_prevents_shell_injection_and_enforces_timeout() {
        let dir = tempdir().unwrap();
        let marker = dir.path().join("injected");
        let sneaky = dir.path().join("a; touch injected; b.pdf");
        fs::write(&sneaky, b"x").unwrap();

        // Direct argv execution passes the filename literally without shell expansion.
        let res = run_script_safe(
            "/bin/echo",
            &[sneaky.to_string_lossy().into_owned()],
            Some(dir.path()),
            5,
            &sneaky,
            "Test",
        );
        assert!(res.is_ok());
        assert!(!marker.exists());

        // Timeout kills long-running child.
        let timed_out = run_script_safe("/bin/sleep", &["5".into()], None, 1, &sneaky, "Slow");
        assert!(timed_out.is_err());
        assert!(timed_out.unwrap_err().to_string().contains("Timed out"));
    }

    #[test]
    fn glob_matching_works() {
        assert!(glob_match("Invoice_*.pdf", "invoice_2026.PDF", false));
        assert!(!glob_match("Invoice_*.pdf", "invoice_2026.PDF", true));
        assert!(glob_match("doc-?.txt", "doc-a.txt", false));
        assert!(!glob_match("doc-?.txt", "doc-ab.txt", false));
    }

    #[test]
    fn classic_autoflow_json_imports_and_evaluates_end_to_end() {
        use crate::rules::{import_bundle_str, merge_bundle};

        const CLASSIC_JSON: &str = include_str!("../examples/autoflow-classic.json");
        let imported = import_bundle_str(CLASSIC_JSON).unwrap();
        assert_eq!(imported.disabled_unsafe_rules, 0);
        assert_eq!(imported.bundle.watched_folders.len(), 2);
        assert_eq!(imported.bundle.rules.len(), 9);

        let tmp = tempdir().unwrap();
        let roots = DirRoots::under(tmp.path());
        fs::create_dir_all(&roots.downloads).unwrap();
        fs::create_dir_all(&roots.desktop).unwrap();

        let mut cfg = FlowConfig::default();
        merge_bundle(&mut cfg, imported.bundle);
        let mut cache = RegexCache::default();
        let mut history = HistoryStore::default();

        // Desktop screenshot -> Image/Screenshots/YYYY-MM/
        let shot = roots.desktop.join("Screenshot 2026-12-13.png");
        fs::write(&shot, b"png").unwrap();
        let m = evaluate_file(&shot, Some("desktop"), &cfg, &roots, &mut cache);
        execute_matches(&m, &roots, &mut history, |_, _| {});
        let ym = Local::now().format("%Y-%m").to_string();
        assert!(
            roots
                .downloads
                .join("Image/Screenshots")
                .join(&ym)
                .join("Screenshot 2026-12-13.png")
                .exists()
        );

        // Single Videos & Media rule routes TV, Anime, Movie, and Unsorted
        let tv = roots
            .downloads
            .join("[RARBG] Breaking.Bad.S01E03.1080p.WEB-DL.mkv");
        fs::write(&tv, b"vid").unwrap();
        let m = evaluate_file(&tv, Some("downloads"), &cfg, &roots, &mut cache);
        execute_matches(&m, &roots, &mut history, |_, _| {});
        assert!(
            roots
                .downloads
                .join("TV Shows/Breaking Bad - Season 1/Breaking Bad - S01E03.mkv")
                .exists()
        );

        let anime = roots.downloads.join("[WitAnime] Frieren EP 12 [1080p].mkv");
        fs::write(&anime, b"vid").unwrap();
        let m = evaluate_file(&anime, Some("downloads"), &cfg, &roots, &mut cache);
        execute_matches(&m, &roots, &mut history, |_, _| {});
        assert!(
            roots
                .downloads
                .join("Anime/Frieren - Season 1/Frieren - S01E12.mkv")
                .exists()
        );

        let movie = roots.downloads.join("Inception.2010.1080p.BluRay.mp4");
        fs::write(&movie, b"vid").unwrap();
        let m = evaluate_file(&movie, Some("downloads"), &cfg, &roots, &mut cache);
        execute_matches(&m, &roots, &mut history, |_, _| {});
        assert!(
            roots
                .downloads
                .join("Movie/Inception (2010)/Inception (2010).mp4")
                .exists()
        );

        let clip = roots.downloads.join("demo_clip_1080p.mp4");
        fs::write(&clip, b"vid").unwrap();
        let m = evaluate_file(&clip, Some("downloads"), &cfg, &roots, &mut cache);
        execute_matches(&m, &roots, &mut history, |_, _| {});
        assert!(
            roots
                .downloads
                .join("Unsorted Videos/demo clip.mp4")
                .exists()
        );

        // Books & Ebooks rule (80+ page PDF, publisher PDF, epub)
        let big_pdf = roots.downloads.join("random_notes.pdf");
        fs::write(
            &big_pdf,
            b"%PDF-1.7\n1 0 obj << /Type /Pages /Count 120 >> endobj\n",
        )
        .unwrap();
        let m = evaluate_file(&big_pdf, Some("downloads"), &cfg, &roots, &mut cache);
        execute_matches(&m, &roots, &mut history, |_, _| {});
        assert!(roots.downloads.join("pdf/Books/random_notes.pdf").exists());

        let oreilly = roots.downloads.join("OReilly_Rust_2nd_ed.pdf");
        fs::write(
            &oreilly,
            b"%PDF-1.7\n1 0 obj << /Type /Pages /Count 5 >> endobj\n",
        )
        .unwrap();
        let m = evaluate_file(&oreilly, Some("downloads"), &cfg, &roots, &mut cache);
        execute_matches(&m, &roots, &mut history, |_, _| {});
        assert!(
            roots
                .downloads
                .join("pdf/Books/OReilly_Rust_2nd_ed.pdf")
                .exists()
        );

        let epub = roots.downloads.join("novel.epub");
        fs::write(&epub, b"epub").unwrap();
        let m = evaluate_file(&epub, Some("downloads"), &cfg, &roots, &mut cache);
        execute_matches(&m, &roots, &mut history, |_, _| {});
        assert!(roots.downloads.join("pdf/Books/novel.epub").exists());

        // PDFs go to pdf/ (outside Documents/)
        let invoice = roots.downloads.join("invoice_nov.pdf");
        fs::write(
            &invoice,
            b"%PDF-1.7\n1 0 obj << /Type /Pages /Count 2 >> endobj\n",
        )
        .unwrap();
        let m = evaluate_file(&invoice, Some("downloads"), &cfg, &roots, &mut cache);
        execute_matches(&m, &roots, &mut history, |_, _| {});
        assert!(roots.downloads.join("pdf/invoice_nov.pdf").exists());

        let rs_file = roots.downloads.join("main.rs");
        fs::write(&rs_file, b"fn main() {}").unwrap();
        let m = evaluate_file(&rs_file, Some("downloads"), &cfg, &roots, &mut cache);
        execute_matches(&m, &roots, &mut history, |_, _| {});
        assert!(roots.downloads.join("Documents/Code/main.rs").exists());

        // Archives & Installers rule
        let zip_file = roots.downloads.join("bundle.zip");
        fs::write(&zip_file, b"zip").unwrap();
        let m = evaluate_file(&zip_file, Some("downloads"), &cfg, &roots, &mut cache);
        execute_matches(&m, &roots, &mut history, |_, _| {});
        assert!(roots.downloads.join("Archives/bundle.zip").exists());

        // Ignored incomplete browser download
        let partial = roots.downloads.join("movie.mp4.crdownload");
        fs::write(&partial, b"part").unwrap();
        assert!(evaluate_file(&partial, Some("downloads"), &cfg, &roots, &mut cache).is_empty());
    }
}
