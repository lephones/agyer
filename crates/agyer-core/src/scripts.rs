//! Built-in clipboard text transforms and language-agnostic external `stdin -> stdout` scripts.
//!
//! External scripts live in `~/.config/agyer/scripts/`. Any executable file (`chmod +x`) is
//! automatically discovered (single-level scan only, max 100 entries, never recursive).
//! Optional header comments (`#` or `//`) in the first 2 KB may customize display name and I/O:
//!
//! ```text
//! # @agyer.name 格式化 JSON
//! # @agyer.input clipboard   # clipboard (default) | selection
//! # @agyer.output clipboard  # clipboard (default) | paste | toast
//! ```

use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Maximum number of entries scanned in `~/.config/agyer/scripts/` (single-level only).
pub const MAX_DISCOVERED_SCRIPTS: usize = 100;

/// Maximum header bytes inspected for optional `@agyer.*` metadata comments.
const HEADER_SCAN_BYTES: usize = 2048;

/// Default execution timeout for external user scripts.
pub const DEFAULT_SCRIPT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum ScriptError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("脚本 `{name}` 执行超时（超过 {secs} 秒）")]
    Timeout { name: String, secs: u64 },
    #[error("脚本 `{name}` 执行失败（退出码 {exit_code:?}）: {stderr}")]
    Failed {
        name: String,
        exit_code: Option<i32>,
        stderr: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScriptInput {
    /// Feed system clipboard text to script `stdin`.
    #[default]
    Clipboard,
    /// Prefer active terminal selection; falls back to system clipboard if nothing is selected.
    Selection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScriptOutput {
    /// Write script `stdout` back to the system clipboard.
    #[default]
    Clipboard,
    /// Paste script `stdout` directly into the active terminal.
    Paste,
    /// Display script `stdout` in a toast notification without modifying clipboard.
    Toast,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserScript {
    pub name: String,
    pub path: PathBuf,
    pub input: ScriptInput,
    pub output: ScriptOutput,
}

/// Joins multi-line clipboard text directly into a single line with no spaces inserted between
/// lines, trimming line-wrap indentation/whitespace on each line.
/// Ideal for long API keys, JWTs, URLs, or Base64 strings wrapped by terminal columns.
pub fn clipboard_to_single_line_join(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            out.push_str(trimmed);
        }
    }
    out
}

/// Collapses newlines and consecutive whitespace/indentation into a single ASCII space.
/// Ideal for multi-line shell commands, SQL snippets, or prose copied from a terminal.
pub fn clipboard_to_single_line_space(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (idx, word) in text.split_whitespace().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Returns the user scripts directory (`~/.config/agyer/scripts`).
pub fn scripts_dir() -> PathBuf {
    if let Some(home) = dirs::home_dir() {
        home.join(".config").join("agyer").join("scripts")
    } else {
        PathBuf::from(".config/agyer/scripts")
    }
}

/// Ensures `~/.config/agyer/scripts` exists and returns its path.
pub fn ensure_scripts_dir() -> Result<PathBuf, ScriptError> {
    let dir = scripts_dir();
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Discovers executable user scripts directly inside `~/.config/agyer/scripts`.
pub fn discover_scripts() -> Vec<UserScript> {
    discover_scripts_in(&scripts_dir())
}

/// Single-level scan of `dir` for executable user scripts (never recursive).
pub fn discover_scripts_in(dir: &Path) -> Vec<UserScript> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten().take(MAX_DISCOVERED_SCRIPTS * 2) {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if meta.permissions().mode() & 0o111 == 0 {
            continue;
        }
        paths.push(path);
        if paths.len() >= MAX_DISCOVERED_SCRIPTS {
            break;
        }
    }

    paths.sort();
    paths.into_iter().map(inspect_script_metadata).collect()
}

fn inspect_script_metadata(path: PathBuf) -> UserScript {
    let fallback_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .or_else(|| path.file_name().and_then(|s| s.to_str()))
        .unwrap_or("script")
        .to_string();

    let mut name = fallback_name;
    let mut input = ScriptInput::Clipboard;
    let mut output = ScriptOutput::Clipboard;

    if let Ok(mut file) = File::open(&path) {
        let mut buf = [0u8; HEADER_SCAN_BYTES];
        if let Ok(n) = file.read(&mut buf) {
            // Skip metadata parsing for binary executables (contain NUL byte in header).
            if !buf[..n].contains(&0) {
                let header = String::from_utf8_lossy(&buf[..n]);
                parse_header_metadata(&header, &mut name, &mut input, &mut output);
            }
        }
    }

    UserScript {
        name,
        path,
        input,
        output,
    }
}

fn parse_header_metadata(
    header: &str,
    name: &mut String,
    input: &mut ScriptInput,
    output: &mut ScriptOutput,
) {
    for line in header.lines().take(24) {
        let trimmed = line.trim();
        let comment_body = if let Some(rest) = trimmed.strip_prefix('#') {
            rest.trim()
        } else if let Some(rest) = trimmed.strip_prefix("//") {
            rest.trim()
        } else {
            continue;
        };

        if let Some(val) = comment_body.strip_prefix("@agyer.name") {
            let val = val.trim().trim_start_matches(':').trim();
            if !val.is_empty() {
                *name = val.to_string();
            }
        } else if let Some(val) = comment_body.strip_prefix("@agyer.input") {
            let val = val
                .trim()
                .trim_start_matches(':')
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            match val.as_str() {
                "selection" => *input = ScriptInput::Selection,
                "clipboard" => *input = ScriptInput::Clipboard,
                _ => {}
            }
        } else if let Some(val) = comment_body.strip_prefix("@agyer.output") {
            let val = val
                .trim()
                .trim_start_matches(':')
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            match val.as_str() {
                "paste" => *output = ScriptOutput::Paste,
                "toast" => *output = ScriptOutput::Toast,
                "clipboard" => *output = ScriptOutput::Clipboard,
                _ => {}
            }
        }
    }
}

/// Runs an external executable script asynchronously, feeding `stdin_text` to its `stdin`
/// and returning its `stdout` on exit code 0.
pub async fn run_script(
    script: &UserScript,
    stdin_text: &str,
    inherited_path: Option<&str>,
    timeout: Duration,
) -> Result<String, ScriptError> {
    let mut cmd = Command::new(&script.path);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(path_env) = inherited_path {
        if !path_env.trim().is_empty() {
            cmd.env("PATH", path_env);
        }
    }

    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_text.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| ScriptError::Timeout {
            name: script.name.clone(),
            secs: timeout.as_secs().max(1),
        })??;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ScriptError::Failed {
            name: script.name.clone(),
            exit_code: output.status.code(),
            stderr: if stderr.is_empty() {
                "无错误输出".to_string()
            } else {
                stderr
            },
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn single_line_join_strips_newlines_and_wrap_indentation() {
        let wrapped_key = "sk-proj-abc123\r\n   def456\n  ghi789\n\n";
        assert_eq!(
            clipboard_to_single_line_join(wrapped_key),
            "sk-proj-abc123def456ghi789"
        );
        assert_eq!(clipboard_to_single_line_join("   \n\t\r\n  "), "");
    }

    #[test]
    fn single_line_space_collapses_newlines_and_whitespace() {
        let cmd = "  curl -sS \\\n    -H 'Accept: application/json'\r\n    https://example.com  ";
        assert_eq!(
            clipboard_to_single_line_space(cmd),
            "curl -sS \\ -H 'Accept: application/json' https://example.com"
        );
        assert_eq!(clipboard_to_single_line_space("\n  \t "), "");
    }

    #[test]
    fn discover_scripts_parses_metadata_and_skips_non_executable_and_hidden() {
        let dir = unique_temp_dir("agyer_scripts_disc");

        // 1. Executable with metadata
        let s1 = dir.join("01_upper.sh");
        fs::write(
            &s1,
            "#!/bin/sh\n# @agyer.name 转大写\n# @agyer.input selection\n# @agyer.output paste\ntr 'a-z' 'A-Z'\n",
        )
        .unwrap();
        fs::set_permissions(&s1, fs::Permissions::from_mode(0o755)).unwrap();

        // 2. Executable with no metadata (fallback to filename stem)
        let s2 = dir.join("02_plain_tool.sh");
        fs::write(&s2, "#!/bin/sh\ncat\n").unwrap();
        fs::set_permissions(&s2, fs::Permissions::from_mode(0o755)).unwrap();

        // 3. Non-executable file (must be ignored)
        let s3 = dir.join("03_readme.txt");
        fs::write(&s3, "hello").unwrap();
        fs::set_permissions(&s3, fs::Permissions::from_mode(0o644)).unwrap();

        // 4. Hidden executable file (must be ignored)
        let s4 = dir.join(".hidden.sh");
        fs::write(&s4, "#!/bin/sh\ncat\n").unwrap();
        fs::set_permissions(&s4, fs::Permissions::from_mode(0o755)).unwrap();

        let found = discover_scripts_in(&dir);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].name, "转大写");
        assert_eq!(found[0].input, ScriptInput::Selection);
        assert_eq!(found[0].output, ScriptOutput::Paste);
        assert_eq!(found[1].name, "02_plain_tool");
        assert_eq!(found[1].input, ScriptInput::Clipboard);
        assert_eq!(found[1].output, ScriptOutput::Clipboard);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_script_pipes_stdin_to_stdout_and_handles_errors_and_timeout() {
        let dir = unique_temp_dir("agyer_scripts_run");

        let ok_path = dir.join("upper.sh");
        fs::write(&ok_path, "#!/bin/sh\ntr 'a-z' 'A-Z'\n").unwrap();
        fs::set_permissions(&ok_path, fs::Permissions::from_mode(0o755)).unwrap();
        let ok_script = UserScript {
            name: "upper".to_string(),
            path: ok_path,
            input: ScriptInput::Clipboard,
            output: ScriptOutput::Clipboard,
        };
        let out = run_script(&ok_script, "hello agyer", None, Duration::from_secs(3))
            .await
            .expect("script succeeds");
        assert_eq!(out, "HELLO AGYER");

        let fail_path = dir.join("fail.sh");
        fs::write(&fail_path, "#!/bin/sh\necho 'bad input' >&2\nexit 2\n").unwrap();
        fs::set_permissions(&fail_path, fs::Permissions::from_mode(0o755)).unwrap();
        let fail_script = UserScript {
            name: "fail".to_string(),
            path: fail_path,
            input: ScriptInput::Clipboard,
            output: ScriptOutput::Clipboard,
        };
        let err = run_script(&fail_script, "", None, Duration::from_secs(3))
            .await
            .expect_err("script fails");
        match err {
            ScriptError::Failed {
                exit_code, stderr, ..
            } => {
                assert_eq!(exit_code, Some(2));
                assert_eq!(stderr, "bad input");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let slow_path = dir.join("slow.sh");
        fs::write(&slow_path, "#!/bin/sh\nsleep 5\n").unwrap();
        fs::set_permissions(&slow_path, fs::Permissions::from_mode(0o755)).unwrap();
        let slow_script = UserScript {
            name: "slow".to_string(),
            path: slow_path,
            input: ScriptInput::Clipboard,
            output: ScriptOutput::Clipboard,
        };
        let err = run_script(&slow_script, "", None, Duration::from_millis(120))
            .await
            .expect_err("script times out");
        assert!(matches!(err, ScriptError::Timeout { .. }));

        let _ = fs::remove_dir_all(&dir);
    }
}
