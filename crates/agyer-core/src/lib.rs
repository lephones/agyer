//! `agyer-core`: UI-free core library for the `agyer` macOS terminal client.
//!
//! Strict architectural invariants (GEMINI.md §1.4 & §2.3):
//! - Zero GPUI or GUI dependencies.
//! - Only public `agy` CLI contracts are ever constructed or invoked.

pub mod agy_cli;
pub mod backend;
pub mod config;
pub mod fs_guard;
pub mod hyperlink;
pub mod scripts;
pub mod session_db;
pub mod ssh_config;
pub mod state;

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::agy_cli::{
        brain_dir_for, build_new_session_command, build_resume_command,
        extract_brain_conversation_id, parse_conversations_list, sort_conversations,
        AgyLaunchOptions, AgyMode, ConversationStatus, PendingSessionTracker,
    };
    use crate::backend::HostId;
    use crate::config::{AppConfig, ThemeMode};
    use crate::fs_guard::{inspect_sample, truncate_dir_entries, DirEntry, FileKind};
    use crate::hyperlink::{detect_hyperlinks, parse_osc8_uri, resolve_file_path, HyperlinkTarget};
    use crate::ssh_config::{parse_ssh_config, shell_escape};
    use crate::state::AppState;

    #[test]
    fn config_default_template_parses_cleanly() {
        let cfg: AppConfig =
            toml::from_str(AppConfig::default_template()).expect("default template parses");
        assert_eq!(cfg.ui.theme, ThemeMode::System);
        assert_eq!(cfg.ui.sidebar_sessions_width, 220.0);
        assert_eq!(cfg.ui.sidebar_files_width, 260.0);
        assert_eq!(cfg.terminal.scrollback_lines, 10_000);
        assert_eq!(cfg.viewer.max_inline_file_mb, 2);
        assert_eq!(cfg.viewer.preview_head_kb, 200);
        assert_eq!(cfg.viewer.max_dir_entries, 2_000);
        assert_eq!(cfg.agy_binary_for(&HostId::Local), "agy");
    }

    #[test]
    fn state_session_mapping_and_json_roundtrip() {
        let mut state = AppState::default();
        let host = HostId::Ssh("prod-gpu".into());
        state.set_session_project(&host, "abc-123", "/srv/work".into(), vec!["/srv/extra".into()]);
        assert!(state.toggle_pin(&host, "abc-123"));
        assert_eq!(state.recent_dirs_for(&host), &["/srv/work".to_string()]);

        let json = serde_json::to_string(&state).expect("serialize state");
        let parsed: AppState = serde_json::from_str(&json).expect("deserialize state");
        let meta = parsed.get_session(&host, "abc-123").expect("session exists");
        assert_eq!(meta.project_dir.as_deref(), Some("/srv/work"));
        assert!(meta.pinned);
    }

    #[test]
    fn agy_conversations_list_parser_and_sorting() {
        let sample = "\
Saved conversations: 32 (total 237.6 MB)

ID                                    SIZE     MODIFIED          STATUS  TITLE
98c2d5b6-9d8f-40d9-bed2-44900c73f330  1.9 MB   2026-09-12 23:24  idle    Resume Learning Session
d724a757-f3d4-4672-ad9f-2aad17a65b2c  2.0 MB   2026-09-18 22:20  running Docker部署TTS API

Showing 2 of 32 conversations (use --limit 0 to show all).
";
        let mut items = parse_conversations_list(sample);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].status, ConversationStatus::Running);
        assert_eq!(items[1].title, "Docker部署TTS API");

        let pinned: HashSet<String> = ["98c2d5b6-9d8f-40d9-bed2-44900c73f330".to_string()].into();
        sort_conversations(&mut items, &pinned);
        assert_eq!(items[0].id, "98c2d5b6-9d8f-40d9-bed2-44900c73f330");
    }

    #[test]
    fn agy_command_builders_and_pending_tracker() {
        let cmd = build_new_session_command(
            "agy",
            &AgyLaunchOptions {
                project_dir: Some("/Users/alice/my proj".into()),
                model: Some("gemini-2.5-pro".into()),
                mode: Some(AgyMode::Plan),
                add_dirs: vec!["/tmp/a'b".into()],
                sandbox: true,
                effort: None,
                project: None,
            },
        );
        assert!(cmd.starts_with("cd '/Users/alice/my proj' && agy"));
        assert!(cmd.contains("--mode plan"));
        assert!(cmd.contains("--add-dir '/tmp/a'\\''b'"));
        assert!(cmd.contains("--sandbox"));

        let resume = build_resume_command("agy", "7903e226-416d-40f1-b5fe-58ac47655576", Some("/work"), &[]);
        assert_eq!(
            resume,
            "cd '/work' && agy -r '7903e226-416d-40f1-b5fe-58ac47655576'"
        );

        let tracker = PendingSessionTracker::new(HashSet::new(), "/work".into(), vec![]);
        let uri = "file:///Users/alice/.gemini/antigravity-cli/brain/7903e226-416d-40f1-b5fe-58ac47655576/plan.md#L10";
        assert_eq!(
            tracker.detect_from_osc8_uri(uri).as_deref(),
            Some("7903e226-416d-40f1-b5fe-58ac47655576")
        );
        assert_eq!(
            extract_brain_conversation_id(&brain_dir_for("/home/u", "7903e226-416d-40f1-b5fe-58ac47655576")).as_deref(),
            Some("7903e226-416d-40f1-b5fe-58ac47655576")
        );
    }

    #[test]
    fn ssh_config_parser_and_shell_escape() {
        let cfg = r#"
Host *
    ServerAliveInterval 60

Host prod-gpu staging
    HostName 10.0.0.8
    User ubuntu
    Port 2222
    ProxyJump bastion
"#;
        let hosts = parse_ssh_config(cfg);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].alias, "prod-gpu");
        assert_eq!(hosts[0].hostname.as_deref(), Some("10.0.0.8"));
        assert_eq!(hosts[0].port, Some(2222));
        assert_eq!(hosts[1].alias, "staging");
        assert_eq!(shell_escape("a'b c"), "'a'\\''b c'");
    }

    #[test]
    fn hyperlink_osc8_regex_and_path_resolution() {
        let osc8 = parse_osc8_uri("file:///Users/alice/proj/main.rs#L10-L20").unwrap();
        assert_eq!(
            osc8,
            HyperlinkTarget::File {
                path: "/Users/alice/proj/main.rs".into(),
                line_start: Some(10),
                line_end: Some(20),
                col: None,
            }
        );

        let matches = detect_hyperlinks("error at src/main.rs:42:10 and https://example.com/docs.");
        assert_eq!(matches.len(), 2);
        assert_eq!(
            matches[0].target,
            HyperlinkTarget::File {
                path: "src/main.rs".into(),
                line_start: Some(42),
                line_end: None,
                col: Some(10),
            }
        );
        assert_eq!(
            matches[1].target,
            HyperlinkTarget::WebUrl("https://example.com/docs".into())
        );

        assert_eq!(
            resolve_file_path("../lib.rs", Some("/work/proj/src"), Some("/Users/alice")),
            "/work/proj/lib.rs"
        );
        assert_eq!(
            resolve_file_path("~/notes/plan.md", None, Some("/Users/alice")),
            "/Users/alice/notes/plan.md"
        );
    }

    #[test]
    fn fs_guard_classification_and_truncation() {
        assert_eq!(inspect_sample("shot.png", &[0x89, b'P', b'N', b'G']), FileKind::Image);
        assert_eq!(inspect_sample("data.bin", &[0x00, 0x01, 0x02]), FileKind::Binary);
        assert_eq!(inspect_sample("plan.md", b"# Hello\n"), FileKind::Markdown);
        assert_eq!(inspect_sample("main.rs", b"fn main() {}\n"), FileKind::Text);

        let entries: Vec<DirEntry> = (0..5)
            .map(|i| DirEntry {
                name: format!("f{i}.txt"),
                path: format!("/tmp/f{i}.txt"),
                is_dir: false,
                is_symlink: false,
                is_hidden: false,
                is_ignored: false,
                size_bytes: 10,
                modified_unix_secs: None,
            })
            .collect();
        let (kept, total, truncated) = truncate_dir_entries(entries, 3);
        assert_eq!(kept.len(), 3);
        assert_eq!(total, 5);
        assert!(truncated);
    }
}
