use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;
use url::Url;

const SYSTEM_SQLITE3_BIN: &str = "/usr/bin/sqlite3";
const CONVERSATION_DB_REL_PATH: &str = ".gemini/antigravity-cli/conversation_summaries.db";
const READONLY_SELECT_SQL: &str = "PRAGMA query_only = ON; PRAGMA busy_timeout = 200; SELECT conversation_id, workspace_uris FROM conversation_summaries WHERE workspace_uris IS NOT NULL AND workspace_uris != '' AND workspace_uris != '[]';";

/// Returns `<home>/.gemini/antigravity-cli/conversation_summaries.db`.
pub fn db_path_for_home(home: &Path) -> PathBuf {
    home.join(CONVERSATION_DB_REL_PATH)
}

/// Builds a strictly read-only SQLite URI (`file:///...?mode=ro[&immutable=1]`).
pub fn build_readonly_sqlite_uri(db_path: &Path, immutable: bool) -> Option<String> {
    let mut url = Url::from_file_path(db_path).ok()?;
    if immutable {
        url.set_query(Some("mode=ro&immutable=1"));
    } else {
        url.set_query(Some("mode=ro"));
    }
    Some(url.into())
}

/// Parses a `workspace_uris` column value (typically a JSON array of `file://` URIs)
/// into deduplicated filesystem paths.
pub fn parse_workspace_uris(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return Vec::new();
    }

    let candidates: Vec<String> = if let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed) {
        list
    } else if let Ok(single) = serde_json::from_str::<String>(trimmed) {
        vec![single]
    } else {
        vec![trimmed.to_string()]
    };

    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    for item in candidates {
        if let Some(path) = normalize_workspace_uri(&item) {
            if seen.insert(path.clone()) {
                paths.push(path);
            }
        }
    }
    paths
}

fn normalize_workspace_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with("file://") {
        if let Ok(url) = Url::parse(trimmed) {
            if let Ok(path_buf) = url.to_file_path() {
                let path = path_buf.to_string_lossy().trim().to_string();
                if !path.is_empty() {
                    return Some(path);
                }
            }
            let decoded = percent_decode_utf8(url.path());
            let decoded_trimmed = decoded.trim();
            if !decoded_trimmed.is_empty() {
                return Some(decoded_trimmed.to_string());
            }
        }
        let fallback = trimmed.trim_start_matches("file://").trim();
        return (!fallback.is_empty()).then(|| fallback.to_string());
    }

    Some(trimmed.to_string())
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses tab-separated `<conversation_id>\t<workspace_uris>` rows emitted by a read-only query.
pub fn parse_db_rows_output(stdout: &str) -> BTreeMap<String, Vec<String>> {
    let mut map = BTreeMap::new();
    for line in stdout.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            continue;
        }
        let Some((id_raw, uris_raw)) = trimmed.split_once('\t') else {
            continue;
        };
        let id = id_raw.trim();
        if id.is_empty() {
            continue;
        }
        let paths = parse_workspace_uris(uris_raw);
        if !paths.is_empty() {
            map.insert(id.to_string(), paths);
        }
    }
    map
}

fn sqlite3_binary() -> &'static str {
    if Path::new(SYSTEM_SQLITE3_BIN).exists() {
        SYSTEM_SQLITE3_BIN
    } else {
        "sqlite3"
    }
}

/// Reads conversation-to-workspace mappings from a local unencrypted SQLite database
/// in strictly read-only mode (GEMINI.md §1.4 & §5.2).
///
/// Best-effort: never writes or locks the DB, and returns an empty map on any error.
pub async fn read_local_conversation_projects(home_dir: &Path) -> BTreeMap<String, Vec<String>> {
    let db_path = db_path_for_home(home_dir);
    read_local_conversation_projects_from_path(&db_path).await
}

/// Reads conversation-to-workspace mappings from an explicit local SQLite file path
/// in strictly read-only mode.
pub async fn read_local_conversation_projects_from_path(
    db_path: &Path,
) -> BTreeMap<String, Vec<String>> {
    if !db_path.is_file() {
        return BTreeMap::new();
    }

    // Try standard WAL-aware read-only mode first; fall back to `immutable=1`
    // if `-shm` cannot be opened in a restricted read-only environment.
    for immutable in [false, true] {
        let Some(uri) = build_readonly_sqlite_uri(db_path, immutable) else {
            return BTreeMap::new();
        };

        let output = Command::new(sqlite3_binary())
            .args(["-readonly", "-noheader", "-separator", "\t", &uri, READONLY_SELECT_SQL])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output()
            .await;

        match output {
            Ok(out) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                return parse_db_rows_output(&stdout);
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                tracing::debug!(
                    path = %db_path.display(),
                    immutable,
                    code = ?out.status.code(),
                    stderr = %stderr.trim(),
                    "read-only conversation_summaries.db query failed"
                );
            }
            Err(err) => {
                tracing::debug!(
                    path = %db_path.display(),
                    immutable,
                    error = %err,
                    "failed to invoke sqlite3 for read-only conversation DB"
                );
                return BTreeMap::new();
            }
        }
    }

    BTreeMap::new()
}

/// Builds a strictly read-only POSIX shell command for querying remote
/// `$HOME/.gemini/antigravity-cli/conversation_summaries.db` over SSH.
///
/// Uses `sqlite3` if installed on the remote host, falling back to `python3`'s
/// built-in `sqlite3` module; silently exits 0 with empty output if unavailable.
pub fn build_remote_read_conversation_projects_command() -> &'static str {
    concat!(
        "DB=\"$HOME/.gemini/antigravity-cli/conversation_summaries.db\"; ",
        "[ -r \"$DB\" ] || exit 0; ",
        "SQL=\"PRAGMA query_only = ON; PRAGMA busy_timeout = 200; ",
        "SELECT conversation_id, workspace_uris FROM conversation_summaries ",
        "WHERE workspace_uris IS NOT NULL AND workspace_uris != '' AND workspace_uris != '[]';\"; ",
        "if command -v sqlite3 >/dev/null 2>&1; then ",
        "sqlite3 -readonly -noheader -separator \"$(printf '\\t')\" \"file:$DB?mode=ro\" \"$SQL\" 2>/dev/null ",
        "|| sqlite3 -readonly -noheader -separator \"$(printf '\\t')\" \"file:$DB?mode=ro&immutable=1\" \"$SQL\" 2>/dev/null ",
        "|| true; ",
        "elif command -v python3 >/dev/null 2>&1; then ",
        "python3 -c 'import os, sqlite3, sys, urllib.parse\n",
        "db = os.path.expanduser(\"~/.gemini/antigravity-cli/conversation_summaries.db\")\n",
        "q = urllib.parse.quote(db, safe=\"/\")\n",
        "sql = \"SELECT conversation_id, workspace_uris FROM conversation_summaries WHERE workspace_uris IS NOT NULL AND workspace_uris != \\x27\\x27 AND workspace_uris != \\x27[]\\x27\"\n",
        "for suf in (\"mode=ro\", \"mode=ro&immutable=1\"):\n",
        "    try:\n",
        "        con = sqlite3.connect(f\"file:{q}?{suf}\", uri=True)\n",
        "        con.execute(\"PRAGMA query_only = ON\")\n",
        "        con.execute(\"PRAGMA busy_timeout = 200\")\n",
        "        for cid, uris in con.execute(sql):\n",
        "            sys.stdout.write(f\"{cid}\\t{uris}\\n\")\n",
        "        con.close()\n",
        "        break\n",
        "    except Exception:\n",
        "        pass\n",
        "' 2>/dev/null || true; ",
        "fi"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_array_and_percent_encoded_file_uris() {
        let parsed = parse_workspace_uris(r#"["file:///Users/alice/ai%20plan", "file:///Users/alice/workshop/agyer"]"#);
        assert_eq!(
            parsed,
            vec![
                "/Users/alice/ai plan".to_string(),
                "/Users/alice/workshop/agyer".to_string()
            ]
        );
    }

    #[test]
    fn parses_cjk_percent_encoded_and_deduplicates() {
        let parsed = parse_workspace_uris(
            r#"["file:///Users/alice/%E9%A1%B9%E7%9B%AE", "file:///Users/alice/%E9%A1%B9%E7%9B%AE"]"#,
        );
        assert_eq!(parsed, vec!["/Users/alice/项目".to_string()]);
    }

    #[test]
    fn handles_empty_and_plain_paths() {
        assert!(parse_workspace_uris("").is_empty());
        assert!(parse_workspace_uris("[]").is_empty());
        assert_eq!(
            parse_workspace_uris("/srv/work/app"),
            vec!["/srv/work/app".to_string()]
        );
    }

    #[test]
    fn parses_tab_separated_rows_output() {
        let raw = "\
4b6c59da-48ea-4087-8db0-14a975a10812\t[\"file:///Users/alice/workshop/agyer\"]\n\
98c2d5b6-9d8f-40d9-bed2-44900c73f330\t[\"file:///Users/alice/ai%20plan\",\"file:///tmp/extra\"]\n\
empty-id\t[]\n";
        let map = parse_db_rows_output(raw);
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("4b6c59da-48ea-4087-8db0-14a975a10812"),
            Some(&vec!["/Users/alice/workshop/agyer".to_string()])
        );
        assert_eq!(
            map.get("98c2d5b6-9d8f-40d9-bed2-44900c73f330"),
            Some(&vec![
                "/Users/alice/ai plan".to_string(),
                "/tmp/extra".to_string()
            ])
        );
    }

    #[tokio::test]
    async fn reads_temp_sqlite_database_in_readonly_mode() {
        let dir = std::env::temp_dir().join(format!("agyer-session-db-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("conversation_summaries.db");

        let setup_sql = r#"
CREATE TABLE conversation_summaries (
    conversation_id text PRIMARY KEY,
    workspace_uris text NOT NULL
);
INSERT INTO conversation_summaries VALUES ('conv-1', '["file:///Users/alice/workshop/agyer"]');
INSERT INTO conversation_summaries VALUES ('conv-2', '["file:///Users/alice/ai%20plan","file:///tmp/extra"]');
INSERT INTO conversation_summaries VALUES ('conv-empty', '[]');
"#;
        let status = std::process::Command::new(sqlite3_binary())
            .arg(&db_path)
            .arg(setup_sql)
            .status()
            .expect("create temp sqlite db");
        assert!(status.success());

        let result = read_local_conversation_projects_from_path(&db_path).await;
        assert_eq!(
            result.get("conv-1"),
            Some(&vec!["/Users/alice/workshop/agyer".to_string()])
        );
        assert_eq!(
            result.get("conv-2"),
            Some(&vec![
                "/Users/alice/ai plan".to_string(),
                "/tmp/extra".to_string()
            ])
        );
        assert!(!result.contains_key("conv-empty"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
