use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::SshConfig;

const MAX_INCLUDE_DEPTH: usize = 4;
const MAX_INCLUDE_GLOB_MATCHES: usize = 64;

/// Parsed host alias entry from `~/.ssh/config` (GEMINI.md §4.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshHostEntry {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<String>,
    pub proxy_jump: Option<String>,
}

/// Strictly escapes an argument for POSIX shells using single quotes.
/// Safe against spaces, Unicode, quotes, `$`, backticks, newlines, and command injection.
pub fn shell_escape(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Escapes a remote POSIX path safely while preserving leading `~` / `~/` expansion against remote `$HOME`.
pub fn shell_escape_remote_path(path: &str) -> String {
    if path == "~" {
        "\"$HOME\"".to_string()
    } else if let Some(rest) = path.strip_prefix("~/") {
        if rest.is_empty() {
            "\"$HOME\"".to_string()
        } else {
            format!("\"$HOME\"/{}", shell_escape(rest))
        }
    } else {
        shell_escape(path)
    }
}

/// Parses `~/.ssh/config` contents into concrete `Host` entries, skipping wildcard patterns (`*`, `?`, `!`).
/// Preserves aliases verbatim so `/usr/bin/ssh` resolves `HostName`, `User`, `ProxyJump`, `IdentityAgent`, etc.
pub fn parse_ssh_config(content: &str) -> Vec<SshHostEntry> {
    let mut entries = Vec::new();
    parse_ssh_config_into(content, None, None, 0, &mut HashSet::new(), &mut entries);
    entries
}

/// Parses an OpenSSH config file from disk, safely expanding bounded `Include` directives without broad scanning.
pub fn parse_ssh_config_from_path(
    config_path: &Path,
    ssh_dir: &Path,
    home_dir: Option<&Path>,
) -> Vec<SshHostEntry> {
    let mut entries = Vec::new();
    let mut visited = HashSet::new();
    if let Ok(canon) = std::fs::canonicalize(config_path) {
        visited.insert(canon);
    }
    if let Ok(content) = std::fs::read_to_string(config_path) {
        parse_ssh_config_into(
            &content,
            Some(ssh_dir),
            home_dir,
            0,
            &mut visited,
            &mut entries,
        );
    }
    entries
}

/// Loads SSH host entries from `~/.ssh/config` (including safe `Include` files).
/// Returns an empty list if unreadable or missing.
pub fn load_ssh_hosts() -> Vec<SshHostEntry> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let ssh_dir = home.join(".ssh");
    let path = ssh_dir.join("config");
    parse_ssh_config_from_path(&path, &ssh_dir, Some(&home))
}

/// Directory for OpenSSH ControlMaster sockets (`~/.cache/agyer/ssh`, mode `0700`).
pub fn ssh_control_dir() -> PathBuf {
    dirs::home_dir()
        .map(|h| h.join(".cache").join("agyer").join("ssh"))
        .unwrap_or_else(|| PathBuf::from("/tmp/agyer-ssh"))
}

/// Ensures `~/.cache/agyer/ssh` exists with strict `0700` permissions on Unix.
pub fn ensure_ssh_control_dir() -> std::io::Result<PathBuf> {
    let dir = ssh_control_dir();
    ensure_control_dir_at(&dir)?;
    Ok(dir)
}

/// Ensures `dir` exists and sets `0700` permissions on Unix.
pub fn ensure_control_dir_at(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// ControlPath option value using OpenSSH `%C` hash to avoid 104-byte Unix socket path limits.
pub fn ssh_control_path_arg() -> String {
    ssh_control_dir().join("cm-%C").to_string_lossy().into_owned()
}

/// Standard OpenSSH ControlMaster multiplexing arguments per GEMINI.md §4.3.
pub fn build_control_master_args(config: &SshConfig) -> Vec<String> {
    vec![
        "-o".to_string(),
        "ControlMaster=auto".to_string(),
        "-o".to_string(),
        format!("ControlPath={}", ssh_control_path_arg()),
        "-o".to_string(),
        format!("ControlPersist={}", config.control_persist),
        "-o".to_string(),
        format!("ServerAliveInterval={}", config.server_alive_interval),
        "-o".to_string(),
        format!("ServerAliveCountMax={}", config.server_alive_count_max),
    ]
}

/// Splits an optional port suffix from an SSH target string so OpenSSH receives `-p <port> -- <dest>`.
///
/// Supported forms:
/// - `user@host:2222` -> `("user@host", Some(2222))`
/// - `host:2222` -> `("host", Some(2222))`
/// - `[::1]:2222` / `user@[2001:db8::1]:2222` -> `("::1", Some(2222))` / `("user@2001:db8::1", Some(2222))`
/// - `[::1]` / `user@[::1]` -> `("::1", None)` / `("user@::1", None)`
/// - `ssh://user@host:2222` -> preserved verbatim as `("ssh://user@host:2222", None)` (OpenSSH parses URI ports natively)
/// - bare IPv6 `::1` / `user@fe80::1` or plain aliases `prod-gpu` -> preserved verbatim with `None`
pub fn split_ssh_target_and_port(target: &str) -> (String, Option<u16>) {
    let trimmed = target.trim();
    if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("ssh://") {
        return (trimmed.to_string(), None);
    }

    let (user_prefix, host_part) = match trimmed.rsplit_once('@') {
        Some((user, host)) if !user.is_empty() && !host.is_empty() => (Some(user), host),
        _ => (None, trimmed),
    };

    let (clean_host, port) = if let Some(after_open) = host_part.strip_prefix('[') {
        if let Some(close_idx) = after_open.find(']') {
            let inner = &after_open[..close_idx];
            let suffix = &after_open[close_idx + 1..];
            if inner.is_empty() {
                (host_part, None)
            } else if suffix.is_empty() {
                (inner, None)
            } else if let Some(port_str) = suffix.strip_prefix(':') {
                if let Some(port) = parse_valid_port(port_str) {
                    (inner, Some(port))
                } else {
                    (host_part, None)
                }
            } else {
                (host_part, None)
            }
        } else {
            (host_part, None)
        }
    } else if host_part.bytes().filter(|&b| b == b':').count() == 1 {
        let (h, port_str) = host_part.split_once(':').expect("single colon present");
        if !h.is_empty() {
            if let Some(port) = parse_valid_port(port_str) {
                (h, Some(port))
            } else {
                (host_part, None)
            }
        } else {
            (host_part, None)
        }
    } else {
        (host_part, None)
    };

    let dest = match user_prefix {
        Some(user) => format!("{user}@{clean_host}"),
        None => clean_host.to_string(),
    };
    (dest, port)
}

fn parse_valid_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u16>().ok().filter(|&p| p > 0)
}

/// Builds arguments for `ssh -O check` to probe an existing ControlMaster socket.
pub fn build_check_control_args(target: &str, _config: &SshConfig) -> Vec<String> {
    let (dest, port) = split_ssh_target_and_port(target);
    let mut args = vec![
        "-O".to_string(),
        "check".to_string(),
        "-S".to_string(),
        ssh_control_path_arg(),
    ];
    if let Some(p) = port {
        args.push("-p".to_string());
        args.push(p.to_string());
    }
    args.push("--".to_string());
    args.push(dest);
    args
}

/// Builds arguments for an interactive SSH terminal session (`ssh -t ... [-p <port>] -- <target> [cmd]`).
pub fn build_interactive_ssh_args(
    target: &str,
    config: &SshConfig,
    initial_cwd: Option<&str>,
) -> Vec<String> {
    let (dest, port) = split_ssh_target_and_port(target);
    let mut args = vec!["-t".to_string()];
    args.extend(build_control_master_args(config));
    if let Some(p) = port {
        args.push("-p".to_string());
        args.push(p.to_string());
    }
    args.push("--".to_string());
    args.push(dest);
    if let Some(dir) = initial_cwd.map(str::trim).filter(|d| !d.is_empty()) {
        args.push(format!(
            "cd {} 2>/dev/null; exec ${{SHELL:-/bin/sh}} -l",
            shell_escape_remote_path(dir)
        ));
    }
    args
}

/// Builds non-interactive multiplexed SSH command arguments (`-T -n -o BatchMode=yes ...`)
/// so background read-only queries never hang waiting for interactive password/2FA prompts.
pub fn build_multiplexed_exec_args(
    target: &str,
    config: &SshConfig,
    remote_cmd: &str,
) -> Vec<String> {
    let (dest, port) = split_ssh_target_and_port(target);
    let mut args = vec![
        "-T".to_string(),
        "-n".to_string(),
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ConnectTimeout=10".to_string(),
    ];
    args.extend(build_control_master_args(config));
    if let Some(p) = port {
        args.push("-p".to_string());
        args.push(p.to_string());
    }
    args.push("--".to_string());
    args.push(dest);
    args.push(remote_cmd.to_string());
    args
}

fn parse_ssh_config_into(
    content: &str,
    ssh_dir: Option<&Path>,
    home_dir: Option<&Path>,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    entries: &mut Vec<SshHostEntry>,
) {
    let mut current_indices: Vec<usize> = Vec::new();

    for raw_line in content.lines() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        let Some((key, value)) = split_directive(line) else {
            continue;
        };

        let key_lower = key.to_ascii_lowercase();
        if key_lower == "include" {
            if depth < MAX_INCLUDE_DEPTH {
                if let Some(base_ssh_dir) = ssh_dir {
                    for pattern in split_ssh_tokens(value) {
                        for inc_path in resolve_safe_include_paths(&pattern, base_ssh_dir, home_dir)
                        {
                            let canon = std::fs::canonicalize(&inc_path).unwrap_or(inc_path.clone());
                            if !visited.insert(canon) {
                                continue;
                            }
                            if let Ok(inc_content) = std::fs::read_to_string(&inc_path) {
                                parse_ssh_config_into(
                                    &inc_content,
                                    ssh_dir,
                                    home_dir,
                                    depth + 1,
                                    visited,
                                    entries,
                                );
                            }
                        }
                    }
                }
            }
            continue;
        }

        if key_lower == "host" {
            current_indices.clear();
            for pattern in split_ssh_tokens(value) {
                if pattern.contains('*') || pattern.contains('?') || pattern.starts_with('!') {
                    continue;
                }
                if let Some(existing_idx) = entries.iter().position(|e| e.alias == pattern) {
                    current_indices.push(existing_idx);
                } else {
                    entries.push(SshHostEntry {
                        alias: pattern,
                        hostname: None,
                        user: None,
                        port: None,
                        identity_file: None,
                        proxy_jump: None,
                    });
                    current_indices.push(entries.len() - 1);
                }
            }
            continue;
        }

        if key_lower == "match" {
            current_indices.clear();
            continue;
        }

        let clean_value = unquote(value);
        for &idx in &current_indices {
            let entry = &mut entries[idx];
            match key_lower.as_str() {
                "hostname" if entry.hostname.is_none() => {
                    entry.hostname = Some(clean_value.to_string());
                }
                "user" if entry.user.is_none() => {
                    entry.user = Some(clean_value.to_string());
                }
                "port" if entry.port.is_none() => {
                    entry.port = clean_value.parse::<u16>().ok();
                }
                "identityfile" if entry.identity_file.is_none() => {
                    entry.identity_file = Some(clean_value.to_string());
                }
                "proxyjump" if entry.proxy_jump.is_none() => {
                    entry.proxy_jump = Some(clean_value.to_string());
                }
                _ => {}
            }
        }
    }
}

/// Safely resolves a single `Include` pattern without recursive or broad filesystem scanning.
/// - Rejects `**` recursive globs and root-level wildcards (`/*`, `~/*`).
/// - Allows single-level filename globbing (e.g. `config.d/*.conf`) capped at 64 files.
fn resolve_safe_include_paths(
    pattern: &str,
    ssh_dir: &Path,
    home_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() || trimmed.contains("**") {
        return Vec::new();
    }

    let resolved_pattern = if let Some(rest) = trimmed.strip_prefix("~/") {
        match home_dir {
            Some(home) => home.join(rest),
            None => return Vec::new(),
        }
    } else if Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else {
        ssh_dir.join(trimmed)
    };

    let pattern_str = resolved_pattern.to_string_lossy();
    let has_glob = pattern_str.contains('*') || pattern_str.contains('?');
    if !has_glob {
        return if resolved_pattern.is_file() {
            vec![resolved_pattern]
        } else {
            Vec::new()
        };
    }

    let Some(parent) = resolved_pattern.parent() else {
        return Vec::new();
    };
    let Some(file_pat) = resolved_pattern.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };

    // Guard against broad scanning: parent must not contain wildcards, must not be `/` or `~`.
    let parent_str = parent.to_string_lossy();
    if parent_str.contains('*') || parent_str.contains('?') || parent == Path::new("/") {
        return Vec::new();
    }
    if let Some(home) = home_dir {
        if parent == home {
            return Vec::new();
        }
    }
    if !parent.is_dir() {
        return Vec::new();
    }

    let Ok(read_dir) = std::fs::read_dir(parent) else {
        return Vec::new();
    };

    let mut matched: Vec<PathBuf> = read_dir
        .filter_map(|e| e.ok())
        .filter_map(|entry| {
            let name = entry.file_name();
            let name_str = name.to_str()?;
            if simple_glob_match(file_pat, name_str) {
                let p = entry.path();
                if p.is_file() {
                    return Some(p);
                }
            }
            None
        })
        .collect();
    matched.sort();
    matched.truncate(MAX_INCLUDE_GLOB_MATCHES);
    matched
}

fn simple_glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn split_ssh_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn split_directive(line: &str) -> Option<(&str, &str)> {
    if let Some((k, v)) = line.split_once('=') {
        let k = k.trim();
        let v = v.trim();
        if !k.is_empty() && !v.is_empty() && !k.contains(char::is_whitespace) {
            return Some((k, v));
        }
    }
    let mut parts = line.splitn(2, char::is_whitespace);
    let key = parts.next()?.trim();
    let val = parts.next()?.trim();
    if key.is_empty() || val.is_empty() {
        None
    } else {
        Some((key, val))
    }
}

fn unquote(val: &str) -> &str {
    let trimmed = val.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn parses_hosts_skips_wildcards_respects_first_match_and_match_blocks() {
        let cfg = r#"
# Global defaults
Host *
    ServerAliveInterval 60
    User ignored-default

Host prod-* web-? !excluded prod-gpu staging
    HostName=10.0.0.8
    User ubuntu
    Port 2222
    IdentityFile "~/.ssh/id ed25519"
    ProxyJump bastion # inline comment

Match host prod-gpu exec "test -f /tmp/x"
    User overridden-inside-match

Host prod-gpu
    HostName 10.0.0.99
    User should-not-override
"#;
        let hosts = parse_ssh_config(cfg);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].alias, "prod-gpu");
        assert_eq!(hosts[0].hostname.as_deref(), Some("10.0.0.8"));
        assert_eq!(hosts[0].user.as_deref(), Some("ubuntu"));
        assert_eq!(hosts[0].port, Some(2222));
        assert_eq!(hosts[0].identity_file.as_deref(), Some("~/.ssh/id ed25519"));
        assert_eq!(hosts[0].proxy_jump.as_deref(), Some("bastion"));

        assert_eq!(hosts[1].alias, "staging");
        assert_eq!(hosts[1].hostname.as_deref(), Some("10.0.0.8"));
    }

    #[test]
    fn safe_include_loads_nested_files_and_prevents_cycles_or_broad_scans() {
        let root = std::env::temp_dir().join(format!("agyer-ssh-inc-{}", Uuid::new_v4()));
        let ssh_dir = root.join(".ssh");
        let conf_d = ssh_dir.join("config.d");
        std::fs::create_dir_all(&conf_d).unwrap();

        std::fs::write(
            conf_d.join("01-gpu.conf"),
            "Host gpu-a\n  HostName 192.168.1.10\n  User ml\nInclude ../config\n",
        )
        .unwrap();
        std::fs::write(
            conf_d.join("02-db.conf"),
            "Host db-1\n  HostName 192.168.1.20\n  Port 2200\n",
        )
        .unwrap();
        std::fs::write(
            conf_d.join("ignored.txt"),
            "Host should-skip\n  HostName 1.2.3.4\n",
        )
        .unwrap();

        let main_cfg = ssh_dir.join("config");
        std::fs::write(
            &main_cfg,
            "\
Include config.d/*.conf
Include /*
Include ~/*
Include config.d/**/*.conf

Host main-box
  HostName 10.0.0.1
",
        )
        .unwrap();

        let hosts = parse_ssh_config_from_path(&main_cfg, &ssh_dir, Some(&root));
        let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(aliases, vec!["gpu-a", "db-1", "main-box"]);
        assert_eq!(hosts[0].user.as_deref(), Some("ml"));
        assert_eq!(hosts[1].port, Some(2200));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shell_escape_blocks_injection_and_preserves_unicode() {
        assert_eq!(shell_escape(""), "''");
        assert_eq!(shell_escape("simple"), "'simple'");
        assert_eq!(
            shell_escape("$(rm -rf /); `id` \"$HOME\" 'q' 中文"),
            "'$(rm -rf /); `id` \"$HOME\" '\\''q'\\'' 中文'"
        );
        assert_eq!(shell_escape_remote_path("~"), "\"$HOME\"");
        assert_eq!(
            shell_escape_remote_path("~/my dir/a'b"),
            "\"$HOME\"/'my dir/a'\\''b'"
        );
        assert_eq!(shell_escape_remote_path("/srv/app"), "'/srv/app'");
    }

    #[test]
    fn control_master_args_and_permissions_match_spec() {
        let cfg = SshConfig::default();
        let cm = build_control_master_args(&cfg);
        assert!(cm.contains(&"ControlMaster=auto".to_string()));
        assert!(cm.iter().any(|a| a.starts_with("ControlPath=") && a.ends_with("/cm-%C")));
        assert!(cm.contains(&"ControlPersist=10m".to_string()));
        assert!(cm.contains(&"ServerAliveInterval=30".to_string()));
        assert!(cm.contains(&"ServerAliveCountMax=3".to_string()));

        let check = build_check_control_args("prod-gpu", &cfg);
        assert_eq!(check[0], "-O");
        assert_eq!(check[1], "check");
        assert_eq!(check[2], "-S");
        assert!(check[3].ends_with("/cm-%C"));
        assert_eq!(check[4], "--");
        assert_eq!(check[5], "prod-gpu");

        let interactive = build_interactive_ssh_args("prod-gpu", &cfg, Some("~/my proj"));
        assert_eq!(interactive[0], "-t");
        assert!(interactive.last().unwrap().contains("cd \"$HOME\"/'my proj'"));

        let exec = build_multiplexed_exec_args("prod-gpu", &cfg, "printf '%s\\n' \"$HOME\"");
        assert!(exec.contains(&"-T".to_string()));
        assert!(exec.contains(&"-n".to_string()));
        assert!(exec.contains(&"BatchMode=yes".to_string()));
        assert_eq!(exec[exec.len() - 3], "--");
        assert_eq!(exec[exec.len() - 2], "prod-gpu");

        let dir = std::env::temp_dir().join(format!("agyer-cm-perm-{}", Uuid::new_v4()));
        ensure_control_dir_at(&dir).expect("create control dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ssh_target_port_splitting_covers_ipv4_host_ipv6_and_uri_consistently() {
        assert_eq!(
            split_ssh_target_and_port("ubuntu@10.0.0.8:2222"),
            ("ubuntu@10.0.0.8".to_string(), Some(2222))
        );
        assert_eq!(
            split_ssh_target_and_port("prod.example.com:2200"),
            ("prod.example.com".to_string(), Some(2200))
        );
        assert_eq!(
            split_ssh_target_and_port("[::1]:2222"),
            ("::1".to_string(), Some(2222))
        );
        assert_eq!(
            split_ssh_target_and_port("ubuntu@[2001:db8::1]:2222"),
            ("ubuntu@2001:db8::1".to_string(), Some(2222))
        );
        assert_eq!(
            split_ssh_target_and_port("[::1]"),
            ("::1".to_string(), None)
        );
        assert_eq!(
            split_ssh_target_and_port("::1"),
            ("::1".to_string(), None)
        );
        assert_eq!(
            split_ssh_target_and_port("ubuntu@fe80::1"),
            ("ubuntu@fe80::1".to_string(), None)
        );
        assert_eq!(
            split_ssh_target_and_port("ssh://ubuntu@10.0.0.8:2222"),
            ("ssh://ubuntu@10.0.0.8:2222".to_string(), None)
        );
        assert_eq!(
            split_ssh_target_and_port("prod-gpu"),
            ("prod-gpu".to_string(), None)
        );
        assert_eq!(
            split_ssh_target_and_port("host:0"),
            ("host:0".to_string(), None)
        );

        let cfg = SshConfig::default();

        for (raw, expected_dest, expected_port) in [
            ("ubuntu@10.0.0.8:2222", "ubuntu@10.0.0.8", Some("2222")),
            ("host.local:2200", "host.local", Some("2200")),
            ("[::1]:2222", "::1", Some("2222")),
            ("ssh://ubuntu@10.0.0.8:2222", "ssh://ubuntu@10.0.0.8:2222", None),
        ] {
            let check = build_check_control_args(raw, &cfg);
            let interactive = build_interactive_ssh_args(raw, &cfg, None);
            let exec = build_multiplexed_exec_args(raw, &cfg, "true");

            for args in [&check, &interactive, &exec] {
                let sep_idx = args.iter().position(|a| a == "--").expect("-- separator");
                assert_eq!(args[sep_idx + 1], expected_dest);
                if let Some(p) = expected_port {
                    assert_eq!(args[sep_idx - 2], "-p");
                    assert_eq!(args[sep_idx - 1], p);
                } else {
                    assert!(!args.iter().any(|a| a == "-p"));
                }
            }
        }
    }
}
