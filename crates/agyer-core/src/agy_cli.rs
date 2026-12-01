use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use chrono::{DateTime, NaiveDateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::ssh_config::{shell_escape, shell_escape_remote_path};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConversationStatus {
    Idle,
    Running,
    Unknown(String),
}

impl ConversationStatus {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "idle" => Self::Idle,
            "running" | "active" => Self::Running,
            other => Self::Unknown(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Unknown(s) => s.as_str(),
        }
    }
}

/// Public conversation summary parsed from `agy conversations list --limit 0 --sort age`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSummary {
    pub id: String,
    pub size_display: String,
    pub size_bytes: u64,
    pub modified_display: String,
    pub modified_at: Option<NaiveDateTime>,
    pub status: ConversationStatus,
    pub title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgyMode {
    Auto,
    Plan,
    AcceptEdits,
}

impl AgyMode {
    pub fn as_cli_value(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Plan => "plan",
            Self::AcceptEdits => "accept-edits",
        }
    }
}

/// Public launch options allowed by GEMINI.md §1.4.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgyLaunchOptions {
    pub project_dir: Option<String>,
    pub model: Option<String>,
    pub mode: Option<AgyMode>,
    pub add_dirs: Vec<String>,
    pub sandbox: bool,
    pub effort: Option<String>,
    pub project: Option<String>,
}

/// Tracks a newly launched session until its public conversation ID is observed (GEMINI.md §5.4).
#[derive(Debug, Clone)]
pub struct PendingSessionTracker {
    pub baseline_ids: HashSet<String>,
    pub project_dir: String,
    pub extra_dirs: Vec<String>,
    pub started_at: DateTime<Utc>,
}

impl PendingSessionTracker {
    pub fn new(
        baseline_ids: HashSet<String>,
        project_dir: String,
        extra_dirs: Vec<String>,
    ) -> Self {
        Self {
            baseline_ids,
            project_dir,
            extra_dirs,
            started_at: Utc::now(),
        }
    }

    /// Convenience constructor snapshotting existing IDs from a conversation listing.
    pub fn from_conversations(
        existing: &[ConversationSummary],
        project_dir: String,
        extra_dirs: Vec<String>,
    ) -> Self {
        let baseline = existing.iter().map(|c| c.id.clone()).collect();
        Self::new(baseline, project_dir, extra_dirs)
    }

    /// Detects a newly created conversation ID from a conversation list snapshot.
    pub fn detect_from_list(&self, list: &[ConversationSummary]) -> Option<String> {
        let mut candidates: Vec<&ConversationSummary> = list
            .iter()
            .filter(|item| !self.baseline_ids.contains(&item.id))
            .collect();
        candidates.sort_by(|a, b| {
            let a_running = matches!(a.status, ConversationStatus::Running);
            let b_running = matches!(b.status, ConversationStatus::Running);
            b.modified_at
                .cmp(&a.modified_at)
                .then_with(|| b.modified_display.cmp(&a.modified_display))
                .then_with(|| b_running.cmp(&a_running))
                .then_with(|| a.id.cmp(&b.id))
        });
        candidates.first().map(|item| item.id.clone())
    }

    /// Detects a newly created UUID directory under `~/.gemini/antigravity-cli/brain/`.
    /// Accepts either bare UUID directory names or full paths containing `/brain/<uuid>`.
    pub fn detect_from_brain_dirs(&self, dir_names: &[String]) -> Option<String> {
        for raw in dir_names {
            let candidate = if is_uuid_like(raw.trim()) {
                Some(raw.trim().to_string())
            } else {
                extract_brain_conversation_id(raw).or_else(|| {
                    Path::new(raw)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|name| is_uuid_like(name))
                        .map(str::to_string)
                })
            };
            if let Some(id) = candidate {
                if !self.baseline_ids.contains(&id) {
                    return Some(id);
                }
            }
        }
        None
    }

    /// Detects a newly observed conversation ID inside an OSC 8 URI or path pointing to `brain/<uuid>`.
    pub fn detect_from_osc8_uri(&self, uri: &str) -> Option<String> {
        let id = extract_brain_conversation_id(uri)?;
        if self.baseline_ids.contains(&id) {
            None
        } else {
            Some(id)
        }
    }
}

/// Public CLI args for listing conversations: `agy conversations list --limit <N> --sort age`.
pub fn build_list_args(limit: usize) -> Vec<String> {
    vec![
        "conversations".to_string(),
        "list".to_string(),
        "--limit".to_string(),
        limit.to_string(),
        "--sort".to_string(),
        "age".to_string(),
    ]
}

/// Public CLI args for compacting a conversation: `agy conversations compact --yes <id>`.
pub fn build_compact_args(conversation_id: &str) -> Vec<String> {
    vec![
        "conversations".to_string(),
        "compact".to_string(),
        "--yes".to_string(),
        conversation_id.to_string(),
    ]
}

/// Public CLI args for cleaning a conversation: `agy conversations clean --yes <id>`.
pub fn build_clean_args(conversation_id: &str) -> Vec<String> {
    vec![
        "conversations".to_string(),
        "clean".to_string(),
        "--yes".to_string(),
        conversation_id.to_string(),
    ]
}

/// Validates stdout from `agy conversations clean --yes <id>`.
///
/// `agy` exits with code 0 even when it skips an active conversation or matches nothing
/// (e.g. `No conversations matched. Skipped 1 active conversation(s)...`).
/// When that happens, returns `Err` containing the exact cleaned stdout text.
pub fn validate_clean_output(stdout: &str) -> Result<(), String> {
    let stripped = strip_ansi_codes(stdout);
    let message = stripped
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if message.is_empty() {
        return Ok(());
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("no conversations matched") || lower.contains("skipped ") {
        return Err(message);
    }
    Ok(())
}

/// Builds the interactive shell command for starting a new `agy` session (GEMINI.md §1.4 & §5.4).
pub fn build_new_session_command(agy_bin: &str, opts: &AgyLaunchOptions) -> String {
    let mut cmd_parts = vec![format_binary_token(agy_bin)];

    if let Some(model) = opts.model.as_deref().filter(|s| !s.trim().is_empty()) {
        cmd_parts.push("--model".to_string());
        cmd_parts.push(shell_escape(model.trim()));
    }
    if let Some(mode) = opts.mode {
        cmd_parts.push("--mode".to_string());
        cmd_parts.push(mode.as_cli_value().to_string());
    }
    for dir in &opts.add_dirs {
        if !dir.trim().is_empty() {
            cmd_parts.push("--add-dir".to_string());
            cmd_parts.push(shell_escape_remote_path(dir.trim()));
        }
    }
    if opts.sandbox {
        cmd_parts.push("--sandbox".to_string());
    }
    if let Some(effort) = opts.effort.as_deref().filter(|s| !s.trim().is_empty()) {
        cmd_parts.push("--effort".to_string());
        cmd_parts.push(shell_escape(effort.trim()));
    }
    if let Some(project) = opts.project.as_deref().filter(|s| !s.trim().is_empty()) {
        cmd_parts.push("--project".to_string());
        cmd_parts.push(shell_escape(project.trim()));
    }

    let agy_cmd = cmd_parts.join(" ");
    match opts.project_dir.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(dir) => format!("cd {} && {}", shell_escape_remote_path(dir.trim()), agy_cmd),
        None => agy_cmd,
    }
}

/// Builds the interactive shell command for resuming a conversation (GEMINI.md §1.4 & §5.3).
pub fn build_resume_command(
    agy_bin: &str,
    conversation_id: &str,
    project_dir: Option<&str>,
    add_dirs: &[String],
) -> String {
    let mut cmd_parts = vec![
        format_binary_token(agy_bin),
        "-r".to_string(),
        shell_escape(conversation_id.trim()),
    ];
    for dir in add_dirs {
        if !dir.trim().is_empty() {
            cmd_parts.push("--add-dir".to_string());
            cmd_parts.push(shell_escape_remote_path(dir.trim()));
        }
    }
    let agy_cmd = cmd_parts.join(" ");
    match project_dir.filter(|s| !s.trim().is_empty()) {
        Some(dir) => format!("cd {} && {}", shell_escape_remote_path(dir.trim()), agy_cmd),
        None => agy_cmd,
    }
}

/// Read-only artifact directory path `~/.gemini/antigravity-cli/brain/<conversation_id>`.
pub fn brain_dir_for(home_dir: &str, conversation_id: &str) -> String {
    let trimmed = home_dir.trim_end_matches('/');
    format!("{trimmed}/.gemini/antigravity-cli/brain/{conversation_id}")
}

/// Extracts a conversation UUID from a path or `file://` URI referencing `.../brain/<uuid>(/...)`.
pub fn extract_brain_conversation_id(path_or_uri: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?:/|%2[fF])brain(?:/|%2[fF])([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})(?:[/?#]|%2[fF]|$)",
        )
        .expect("valid brain uuid regex")
    });
    re.captures(path_or_uri)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// Strips ANSI CSI/OSC escape sequences so CLI parsers stay resilient if color output is enabled.
pub fn strip_ansi_codes(input: &str) -> String {
    static ANSI_RE: OnceLock<Regex> = OnceLock::new();
    let re = ANSI_RE.get_or_init(|| {
        Regex::new(r"\x1b(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
            .expect("valid ansi strip regex")
    });
    re.replace_all(input, "").into_owned()
}

/// Parses stdout of `agy conversations list --limit 0 --sort age` (GEMINI.md §5.1).
pub fn parse_conversations_list(output: &str) -> Vec<ConversationSummary> {
    static ROW_RE: OnceLock<Regex> = OnceLock::new();
    let re = ROW_RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?P<id>[0-9a-f-]{8,})\s+(?P<size><?\s*\d+(?:\.\d+)?\s*(?:B|KB|MB|GB|TB|KiB|MiB|GiB|TiB))\s+(?P<modified>\d{4}-\d{2}-\d{2}(?:[ T]\d{2}:\d{2}(?::\d{2})?Z?)?)\s+(?P<status>\S+)(?:\s+(?P<title>.*))?$",
        )
        .expect("valid conversation row regex")
    });

    let clean_output = if output.contains('\x1b') {
        std::borrow::Cow::Owned(strip_ansi_codes(output))
    } else {
        std::borrow::Cow::Borrowed(output)
    };

    let mut items = Vec::new();
    for raw_line in clean_output.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with("Saved conversations:")
            || line.starts_with("ID ")
            || line.starts_with("ID\t")
            || line.starts_with("Showing ")
            || line.starts_with("No saved conversations")
            || line.chars().all(|c| c == '-' || c == '=' || c == ' ')
        {
            continue;
        }

        if let Some(caps) = re.captures(line) {
            let id = caps["id"].to_string();
            let size_display = normalize_size_display(&caps["size"]);
            let size_bytes = parse_size_bytes(&size_display);
            let modified_display = caps["modified"].trim().to_string();
            let modified_at = parse_modified_datetime(&modified_display);
            let status = ConversationStatus::parse(&caps["status"]);
            let title = caps
                .name("title")
                .map(|m| m.as_str().trim().to_string())
                .unwrap_or_default();

            items.push(ConversationSummary {
                id,
                size_display,
                size_bytes,
                modified_display,
                modified_at,
                status,
                title,
            });
        }
    }

    items
}

/// Sorts conversations: pinned first, then newest modified timestamp first (GEMINI.md §5.1).
pub fn sort_conversations(list: &mut [ConversationSummary], pinned_ids: &HashSet<String>) {
    list.sort_by(|a, b| {
        let a_pin = pinned_ids.contains(&a.id);
        let b_pin = pinned_ids.contains(&b.id);
        b_pin
            .cmp(&a_pin)
            .then_with(|| b.modified_at.cmp(&a.modified_at))
            .then_with(|| b.modified_display.cmp(&a.modified_display))
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn format_binary_token(agy_bin: &str) -> String {
    let trimmed = agy_bin.trim();
    if trimmed.is_empty() || trimmed == "agy" {
        "agy".to_string()
    } else {
        shell_escape_remote_path(trimmed)
    }
}

fn normalize_size_display(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_size_bytes(size: &str) -> u64 {
    let cleaned = size.trim().trim_start_matches('<').trim();
    let parts: Vec<&str> = cleaned.split_whitespace().collect();
    if parts.is_empty() {
        return 0;
    }
    let (num_str, unit) = if parts.len() >= 2 {
        (parts[0], parts[1])
    } else {
        let idx = cleaned
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(cleaned.len());
        (&cleaned[..idx], &cleaned[idx..])
    };
    let val: f64 = num_str.parse().unwrap_or(0.0);
    let mult: f64 = match unit.to_ascii_uppercase().as_str() {
        "B" | "" => 1.0,
        "KB" | "KIB" => 1024.0,
        "MB" | "MIB" => 1024.0 * 1024.0,
        "GB" | "GIB" => 1024.0 * 1024.0 * 1024.0,
        "TB" | "TIB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    (val * mult).max(0.0).round() as u64
}

fn parse_modified_datetime(raw: &str) -> Option<NaiveDateTime> {
    let trimmed = raw.trim().trim_end_matches('Z');
    NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M"))
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M"))
        .ok()
}

fn is_uuid_like(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_agy_list_with_units_statuses_cjk_symbols_and_empty_titles() {
        let output = "\
Saved conversations: 6 (total 1.2 GB)

ID                                    SIZE      MODIFIED          STATUS   TITLE
7903e226-416d-40f1-b5fe-58ac47655576  512 B     2026-09-23 04:36  idle     Simple ASCII Title
eb193511-675e-4856-bf54-8c5e8e83dcb0  448.0 KB  2026-11-12 14:13  running  端侧AI系统架构师私教 / v2 (测试)
4434ca60-4b1e-402f-ad63-65b474224ace  24.7 MB   2026-11-29 23:29  active   /plan Return JSON with status='OK' & msg=\"hi\"
15583682-b800-4cde-978c-cfd8e023e255  1.5 GB    2026-11-29 23:25  paused   (untitled)
3bcecb53-539b-40e8-8e27-78a107748b49  <1 KB     2026-11-29 23:30  idle
b645bc56-1225-4466-9138-17a5cd52b3c2  2.0MB     2026-11-29 23:31:15  idle  WiFi Speed\r

Showing 6 of 6 conversations (use --limit 0 to show all).
";
        let items = parse_conversations_list(output);
        assert_eq!(items.len(), 6);

        assert_eq!(items[0].size_bytes, 512);
        assert_eq!(items[0].status, ConversationStatus::Idle);
        assert_eq!(items[0].title, "Simple ASCII Title");

        assert_eq!(items[1].size_bytes, 448 * 1024);
        assert_eq!(items[1].status, ConversationStatus::Running);
        assert_eq!(items[1].title, "端侧AI系统架构师私教 / v2 (测试)");

        assert_eq!(items[2].status, ConversationStatus::Running);
        assert_eq!(items[2].title, "/plan Return JSON with status='OK' & msg=\"hi\"");

        assert_eq!(items[3].size_bytes, (1.5 * 1024.0 * 1024.0 * 1024.0) as u64);
        assert_eq!(items[3].status, ConversationStatus::Unknown("paused".into()));

        assert_eq!(items[4].title, "");
        assert_eq!(items[4].size_bytes, 1024);

        assert_eq!(items[5].size_bytes, 2 * 1024 * 1024);
        assert_eq!(items[5].title, "WiFi Speed");
        assert!(items[5].modified_at.is_some());
    }

    #[test]
    fn parses_empty_and_ansi_colored_outputs() {
        let empty = "Saved conversations: 0 (total 0 B)\n\nNo saved conversations found.\n";
        assert!(parse_conversations_list(empty).is_empty());

        let ansi = "\x1b[1mID\x1b[0m  SIZE  MODIFIED  STATUS  TITLE\n\
                    \x1b[32m7903e226-416d-40f1-b5fe-58ac47655576\x1b[0m  10.0 MB  2026-11-29 12:00  \x1b[33mactive\x1b[0m  Colored Title\n";
        let items = parse_conversations_list(ansi);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "7903e226-416d-40f1-b5fe-58ac47655576");
        assert_eq!(items[0].status, ConversationStatus::Running);
        assert_eq!(items[0].title, "Colored Title");
    }

    #[test]
    fn sort_conversations_puts_pinned_first_then_newest() {
        let raw = "\
ID                                    SIZE    MODIFIED          STATUS  TITLE
aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa  1.0 MB  2026-01-01 00:00  idle    Oldest Pinned
bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb  1.0 MB  2026-11-01 00:00  idle    Middle
cccccccc-cccc-cccc-cccc-cccccccccccc  1.0 MB  2026-12-01 00:00  idle    Newest Unpinned
dddddddd-dddd-dddd-dddd-dddddddddddd  1.0 MB  2026-06-01 00:00  idle    Newer Pinned
";
        let mut items = parse_conversations_list(raw);
        let pinned = HashSet::from([
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".to_string(),
            "dddddddd-dddd-dddd-dddd-dddddddddddd".to_string(),
        ]);
        sort_conversations(&mut items, &pinned);
        let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "dddddddd-dddd-dddd-dddd-dddddddddddd",
                "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "cccccccc-cccc-cccc-cccc-cccccccccccc",
                "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
            ]
        );
    }

    #[test]
    fn command_builders_escape_all_arguments_safely() {
        let cmd = build_new_session_command(
            "/Users/a b/.local/bin/agy",
            &AgyLaunchOptions {
                project_dir: Some("/work/$(rm -rf /); echo 'hi'".into()),
                model: Some("gemini-2.5-pro".into()),
                mode: Some(AgyMode::AcceptEdits),
                add_dirs: vec!["/extra dir".into(), "  ".into(), "/dir'2".into()],
                sandbox: true,
                effort: Some("high".into()),
                project: Some("my proj".into()),
            },
        );
        assert!(cmd.starts_with("cd '/work/$(rm -rf /); echo '\\''hi'\\''' && '/Users/a b/.local/bin/agy'"));
        assert!(cmd.contains("--model 'gemini-2.5-pro'"));
        assert!(cmd.contains("--mode accept-edits"));
        assert!(cmd.contains("--add-dir '/extra dir'"));
        assert!(cmd.contains("--add-dir '/dir'\\''2'"));
        assert!(cmd.contains("--sandbox"));
        assert!(cmd.contains("--effort 'high'"));
        assert!(cmd.contains("--project 'my proj'"));

        let no_dir = build_resume_command("agy", "7903e226-416d-40f1-b5fe-58ac47655576", None, &["/a".into()]);
        assert_eq!(
            no_dir,
            "agy -r '7903e226-416d-40f1-b5fe-58ac47655576' --add-dir '/a'"
        );

        assert_eq!(
            build_list_args(0),
            vec!["conversations", "list", "--limit", "0", "--sort", "age"]
        );
        assert_eq!(
            build_compact_args("id-1"),
            vec!["conversations", "compact", "--yes", "id-1"]
        );
        assert_eq!(
            build_clean_args("id-1"),
            vec!["conversations", "clean", "--yes", "id-1"]
        );
    }

    #[test]
    fn validate_clean_output_surfaces_skipped_or_unmatched_messages() {
        let skipped = "No conversations matched.\nSkipped 1 active conversation(s) currently open in another process.\n";
        assert_eq!(
            validate_clean_output(skipped),
            Err(
                "No conversations matched. Skipped 1 active conversation(s) currently open in another process."
                    .to_string()
            )
        );
        assert_eq!(validate_clean_output("Deleted 1 conversation (4.2 MB)."), Ok(()));
        assert_eq!(validate_clean_output(""), Ok(()));
    }

    #[test]
    fn command_builders_expand_tilde_paths_safely() {
        let new_cmd = build_new_session_command(
            "~/.local/bin/agy",
            &AgyLaunchOptions {
                project_dir: Some("~/proj".into()),
                model: None,
                mode: None,
                add_dirs: vec!["~/extra dir".into(), "~".into(), "~/a'b".into()],
                sandbox: false,
                effort: None,
                project: None,
            },
        );
        assert_eq!(
            new_cmd,
            "cd \"$HOME\"/'proj' && \"$HOME\"/'.local/bin/agy' --add-dir \"$HOME\"/'extra dir' --add-dir \"$HOME\" --add-dir \"$HOME\"/'a'\\''b'"
        );

        let resume_cmd = build_resume_command(
            "~/.local/bin/agy",
            "7903e226-416d-40f1-b5fe-58ac47655576",
            Some("~/proj"),
            &["~/shared docs".into()],
        );
        assert_eq!(
            resume_cmd,
            "cd \"$HOME\"/'proj' && \"$HOME\"/'.local/bin/agy' -r '7903e226-416d-40f1-b5fe-58ac47655576' --add-dir \"$HOME\"/'shared docs'"
        );

        let home_only = build_resume_command("agy", "7903e226-416d-40f1-b5fe-58ac47655576", Some("~"), &[]);
        assert_eq!(
            home_only,
            "cd \"$HOME\" && agy -r '7903e226-416d-40f1-b5fe-58ac47655576'"
        );
    }

    #[test]
    fn pending_session_tracker_discovers_new_ids_and_ignores_baseline() {
        let old_id = "98c2d5b6-9d8f-40d9-bed2-44900c73f330";
        let new_id_1 = "7903e226-416d-40f1-b5fe-58ac47655576";
        let new_id_2 = "d724a757-f3d4-4672-ad9f-2aad17a65b2c";

        let baseline = parse_conversations_list(&format!(
            "{old_id}  1.0 MB  2026-11-01 10:00  idle  Old\n"
        ));
        let tracker = PendingSessionTracker::from_conversations(&baseline, "/proj".into(), vec![]);

        // List diff picks newest non-baseline ID
        let updated = parse_conversations_list(&format!(
            "{old_id}  1.0 MB  2026-11-01 10:00  idle  Old\n\
             {new_id_1}  1.0 MB  2026-11-29 10:00  idle  First New\n\
             {new_id_2}  1.0 MB  2026-11-29 10:05  active  Newest\n"
        ));
        assert_eq!(tracker.detect_from_list(&updated).as_deref(), Some(new_id_2));

        // Brain dir diff handles bare names & full paths, ignores baseline & non-UUIDs
        let dirs = vec![
            "not-a-uuid".to_string(),
            old_id.to_string(),
            format!("/home/u/.gemini/antigravity-cli/brain/{new_id_1}"),
        ];
        assert_eq!(
            tracker.detect_from_brain_dirs(&dirs).as_deref(),
            Some(new_id_1)
        );

        // OSC 8 URI detection ignores baseline and extracts new UUID
        assert_eq!(
            tracker.detect_from_osc8_uri(&format!(
                "file:///Users/alice/.gemini/antigravity-cli/brain/{old_id}/plan.md#L1"
            )),
            None
        );
        assert_eq!(
            tracker
                .detect_from_osc8_uri(&format!(
                    "file:///Users/alice/.gemini/antigravity-cli/brain/{new_id_2}/plan.md#L10-L20"
                ))
                .as_deref(),
            Some(new_id_2)
        );
    }
}
