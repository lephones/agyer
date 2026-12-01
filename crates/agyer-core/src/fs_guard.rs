use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Mutex;

use lru::LruCache;
use serde::{Deserialize, Serialize};

/// Directories dimmed and collapsed by default in Column 2 (GEMINI.md §6.2).
pub const IGNORED_DIRS: &[&str] = &[".git", "target", "node_modules", ".venv", "dist", "build"];

/// Maximum entries rendered in a single directory level before truncation (GEMINI.md §6.2).
pub const DEFAULT_MAX_DIR_ENTRIES: usize = 2_000;

/// Initial sample size inspected before reading full file contents (GEMINI.md §8.1).
pub const SAMPLE_BYTES_LEN: usize = 8 * 1024;

/// Relative path under `$HOME` containing `agy` internal files that must NEVER be written
/// directly by `agyer` (GEMINI.md §1.4).
pub const AGY_INTERNAL_DIR_REL: &str = ".gemini/antigravity-cli";

/// Returns `true` if `path` points to or resides inside `~/.gemini/antigravity-cli`
/// (e.g. `brain/<id>`, `conversation_summaries.db`, tokens, settings).
///
/// Any write attempt targeting a protected path MUST be rejected.
pub fn is_protected_agy_internal_path(path: &str, home_dir: Option<&str>) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return false;
    }

    let expanded = if trimmed == "~" {
        home_dir.unwrap_or("~").to_string()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        match home_dir {
            Some(home) => format!("{}/{}", home.trim_end_matches('/'), rest),
            None => trimmed.to_string(),
        }
    } else {
        trimmed.to_string()
    };

    // Lexically normalize `.` and `..` segments to prevent trivial traversal bypasses.
    let mut normalized_parts: Vec<&str> = Vec::new();
    let is_abs = expanded.starts_with('/');
    for seg in expanded.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                normalized_parts.pop();
            }
            other => normalized_parts.push(other),
        }
    }
    let normalized = if is_abs {
        format!("/{}", normalized_parts.join("/"))
    } else {
        normalized_parts.join("/")
    };

    if let Some(home) = home_dir.map(|h| h.trim_end_matches('/')).filter(|h| !h.is_empty()) {
        let protected_root = format!("{home}/{AGY_INTERNAL_DIR_REL}");
        if normalized == protected_root
            || normalized
                .strip_prefix(&protected_root)
                .is_some_and(|rest| rest.starts_with('/'))
        {
            return true;
        }
    }

    normalized == AGY_INTERNAL_DIR_REL
        || normalized.ends_with(&format!("/{AGY_INTERNAL_DIR_REL}"))
        || normalized.contains(&format!("/{AGY_INTERNAL_DIR_REL}/"))
        || normalized.starts_with(&format!("{AGY_INTERNAL_DIR_REL}/"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileKind {
    Text,
    Markdown,
    Image,
    Binary,
    Directory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMeta {
    pub path: String,
    pub size_bytes: u64,
    pub modified_unix_secs: Option<i64>,
    pub is_dir: bool,
    pub kind: FileKind,
    pub mime_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContent {
    pub path: String,
    pub bytes: Vec<u8>,
    pub total_size_bytes: u64,
    pub truncated: bool,
    pub meta: FileMeta,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub is_hidden: bool,
    pub is_ignored: bool,
    pub size_bytes: u64,
    pub modified_unix_secs: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirListing {
    pub dir_path: String,
    pub entries: Vec<DirEntry>,
    pub total_count: usize,
    pub truncated: bool,
}

pub fn is_ignored_dir_name(name: &str) -> bool {
    IGNORED_DIRS.contains(&name)
}

pub fn is_image_extension(path: &str) -> bool {
    let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg"
    )
}

pub fn is_markdown_extension(path: &str) -> bool {
    let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "md" | "markdown" | "mdown" | "mkd"
    )
}

/// Classifies a file using its extension and an initial sample (up to 8 KB).
/// Images are routed to the image viewer; NUL bytes or >30% non-text / invalid-UTF-8 bytes indicate binary.
pub fn inspect_sample(path: &str, sample: &[u8]) -> FileKind {
    if is_image_extension(path) {
        return FileKind::Image;
    }

    let sample = &sample[..sample.len().min(SAMPLE_BYTES_LEN)];
    if !sample.is_empty() {
        if sample.contains(&0) {
            return FileKind::Binary;
        }
        let control_bytes = sample
            .iter()
            .filter(|&&b| b < 0x09 || (b > 0x0D && b < 0x20 && b != 0x1B) || b == 0x7F)
            .count();
        if control_bytes * 10 > sample.len() * 3 {
            return FileKind::Binary;
        }

        // Also guard against NUL-free random binary blobs without misclassifying UTF-8 CJK/Emoji.
        let invalid_utf8_bytes = count_invalid_utf8_bytes(sample);
        if sample.len() >= 16 && (control_bytes + invalid_utf8_bytes) * 10 > sample.len() * 3 {
            return FileKind::Binary;
        }
    }

    if is_markdown_extension(path) {
        FileKind::Markdown
    } else {
        FileKind::Text
    }
}

/// Counts bytes that are not part of valid UTF-8 sequences, ignoring an incomplete trailing
/// multi-byte sequence that may have been sliced at the 8 KB sample boundary.
fn count_invalid_utf8_bytes(sample: &[u8]) -> usize {
    let mut invalid = 0usize;
    let mut rest = sample;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(_) => break,
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                let after_valid = &rest[valid_up_to..];
                match err.error_len() {
                    Some(bad_len) => {
                        invalid += bad_len;
                        rest = &after_valid[bad_len..];
                    }
                    None => {
                        // Incomplete multi-byte character right at the end of the 8 KB sample.
                        break;
                    }
                }
            }
        }
    }
    invalid
}

pub fn mime_hint_for_path(path: &str, kind: FileKind) -> Option<String> {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    match ext.as_deref() {
        Some("png") => Some("image/png".to_string()),
        Some("jpg" | "jpeg") => Some("image/jpeg".to_string()),
        Some("gif") => Some("image/gif".to_string()),
        Some("webp") => Some("image/webp".to_string()),
        Some("bmp") => Some("image/bmp".to_string()),
        Some("svg") => Some("image/svg+xml".to_string()),
        Some("md" | "markdown" | "mdown" | "mkd") => Some("text/markdown".to_string()),
        Some("json") => Some("application/json".to_string()),
        Some("toml") => Some("application/toml".to_string()),
        Some("yaml" | "yml") => Some("application/yaml".to_string()),
        Some("xml") => Some("application/xml".to_string()),
        Some("html" | "htm") => Some("text/html".to_string()),
        Some("css") => Some("text/css".to_string()),
        Some("js" | "mjs" | "cjs") => Some("text/javascript".to_string()),
        Some("ts" | "tsx") => Some("text/typescript".to_string()),
        Some("rs") => Some("text/x-rust".to_string()),
        Some("py") => Some("text/x-python".to_string()),
        Some("go") => Some("text/x-go".to_string()),
        Some("sh" | "zsh" | "bash") => Some("text/x-shellscript".to_string()),
        Some("sql") => Some("application/sql".to_string()),
        Some("pdf") => Some("application/pdf".to_string()),
        Some("sqlite" | "sqlite3" | "db") => Some("application/x-sqlite3".to_string()),
        Some("dylib" | "so" | "o" | "a") => Some("application/x-object".to_string()),
        Some("wasm") => Some("application/wasm".to_string()),
        Some("zip") => Some("application/zip".to_string()),
        Some("gz" | "tgz") => Some("application/gzip".to_string()),
        Some("tar") => Some("application/x-tar".to_string()),
        _ => match kind {
            FileKind::Binary => Some("application/octet-stream".to_string()),
            FileKind::Text => Some("text/plain".to_string()),
            FileKind::Markdown => Some("text/markdown".to_string()),
            FileKind::Image => Some("image/*".to_string()),
            FileKind::Directory => Some("inode/directory".to_string()),
        },
    }
}

pub fn should_preview_head_only(size_bytes: u64, max_inline_bytes: u64) -> bool {
    size_bytes > max_inline_bytes
}

/// Returns `Some(preview_head_bytes)` when `size_bytes` exceeds `max_inline_bytes`, or `None` for full read.
pub fn effective_read_limit(
    size_bytes: u64,
    max_inline_bytes: u64,
    preview_head_bytes: u64,
) -> Option<u64> {
    if should_preview_head_only(size_bytes, max_inline_bytes) {
        Some(preview_head_bytes)
    } else {
        None
    }
}

/// Sorts directory entries: directories first, non-ignored before ignored, case-insensitively by name.
pub fn sort_dir_entries(entries: &mut [DirEntry]) {
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.is_ignored.cmp(&b.is_ignored))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// Truncates a directory listing to `max_entries`, returning `(kept_entries, total_count, truncated)`.
pub fn truncate_dir_entries(
    mut entries: Vec<DirEntry>,
    max_entries: usize,
) -> (Vec<DirEntry>, usize, bool) {
    let total_count = entries.len();
    if total_count > max_entries {
        entries.truncate(max_entries);
        (entries, total_count, true)
    } else {
        (entries, total_count, false)
    }
}

/// Bounded in-memory LRU cache for read-only file/image contents (GEMINI.md §9.4 & §4.3).
/// Enforces both entry-count and total-byte caps to prevent unbounded memory growth.
pub struct FileContentCache {
    max_total_bytes: usize,
    inner: Mutex<FileCacheInner>,
}

struct FileCacheInner {
    lru: LruCache<String, FileContent>,
    total_bytes: usize,
}

impl FileContentCache {
    pub fn new(max_entries: usize, max_total_bytes: usize) -> Self {
        let cap = NonZeroUsize::new(max_entries.max(1)).expect("non-zero capacity");
        Self {
            max_total_bytes: max_total_bytes.max(1),
            inner: Mutex::new(FileCacheInner {
                lru: LruCache::new(cap),
                total_bytes: 0,
            }),
        }
    }

    pub fn get(&self, key: &str) -> Option<FileContent> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.lru.get(key).cloned()
    }

    pub fn insert(&self, key: String, content: FileContent) {
        let entry_bytes = content.bytes.len();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(old) = guard.lru.pop(&key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(old.bytes.len());
        }

        // Skip caching a single item that exceeds the entire byte budget.
        if entry_bytes > self.max_total_bytes {
            return;
        }

        while guard.total_bytes.saturating_add(entry_bytes) > self.max_total_bytes {
            let Some((_, evicted)) = guard.lru.pop_lru() else {
                break;
            };
            guard.total_bytes = guard.total_bytes.saturating_sub(evicted.bytes.len());
        }

        if let Some((_, evicted)) = guard.lru.push(key, content) {
            guard.total_bytes = guard.total_bytes.saturating_sub(evicted.bytes.len());
        }
        guard.total_bytes = guard.total_bytes.saturating_add(entry_bytes);
    }

    pub fn invalidate(&self, key: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = guard.lru.pop(key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(old.bytes.len());
        }
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.lru.clear();
        guard.total_bytes = 0;
    }

    pub fn len(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.lru.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn total_bytes(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.total_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_sample_classifies_images_text_markdown_cjk_ansi_and_binary() {
        for ext in ["png", "JPG", "jpeg", "gif", "webp", "bmp", "svg"] {
            assert_eq!(
                inspect_sample(&format!("pic.{ext}"), &[0x00, 0xFF, 0x01]),
                FileKind::Image
            );
        }

        assert_eq!(inspect_sample("doc.MD", b"# Title\n"), FileKind::Markdown);
        assert_eq!(inspect_sample("README.markdown", b""), FileKind::Markdown);

        // UTF-8 CJK + Emoji + ANSI log must stay Text
        let utf8_text = "日志开始 🚀 中文内容一切正常\n\x1b[32mOK\x1b[0m\n".as_bytes();
        assert_eq!(inspect_sample("run.log", utf8_text), FileKind::Text);

        // Multi-byte UTF-8 character sliced at the end of 8KB sample must still stay Text
        let mut sliced_utf8 = "中文".repeat(2000).into_bytes();
        sliced_utf8.truncate(SAMPLE_BYTES_LEN); // cuts inside a 3-byte char
        assert_eq!(inspect_sample("notes.md", &sliced_utf8), FileKind::Markdown);

        // NUL byte -> Binary
        assert_eq!(
            inspect_sample("weights.bin", b"header\x00payload"),
            FileKind::Binary
        );
        // High control-char ratio without NUL -> Binary
        let ctrl_blob = vec![0x01u8; 64];
        assert_eq!(inspect_sample("blob", &ctrl_blob), FileKind::Binary);
        // NUL-free invalid UTF-8 binary blob -> Binary
        let invalid_utf8: Vec<u8> = (0..128).map(|i| 0x80u8 + (i % 64) as u8).collect();
        assert_eq!(inspect_sample("raw.dat", &invalid_utf8), FileKind::Binary);
    }

    #[test]
    fn ignored_dirs_large_file_guard_and_2000_truncation() {
        for d in [".git", "target", "node_modules", ".venv", "dist", "build"] {
            assert!(is_ignored_dir_name(d));
        }
        assert!(!is_ignored_dir_name("src"));

        assert!(!should_preview_head_only(2 * 1024 * 1024, 2 * 1024 * 1024));
        assert!(should_preview_head_only(
            2 * 1024 * 1024 + 1,
            2 * 1024 * 1024
        ));
        assert_eq!(
            effective_read_limit(10_000_000, 2_097_152, 204_800),
            Some(204_800)
        );
        assert_eq!(effective_read_limit(1000, 2_097_152, 204_800), None);

        let entries: Vec<DirEntry> = (0..2_500)
            .map(|i| DirEntry {
                name: format!("file_{i:04}.txt"),
                path: format!("/proj/file_{i:04}.txt"),
                is_dir: false,
                is_symlink: false,
                is_hidden: false,
                is_ignored: false,
                size_bytes: 1,
                modified_unix_secs: None,
            })
            .collect();
        let (kept, total, truncated) = truncate_dir_entries(entries, DEFAULT_MAX_DIR_ENTRIES);
        assert_eq!(kept.len(), 2_000);
        assert_eq!(total, 2_500);
        assert!(truncated);
    }

    #[test]
    fn sort_dir_entries_orders_dirs_non_ignored_and_case_insensitive() {
        let mut entries = vec![
            DirEntry {
                name: "zebra.rs".into(),
                path: "/zebra.rs".into(),
                is_dir: false,
                is_symlink: false,
                is_hidden: false,
                is_ignored: false,
                size_bytes: 1,
                modified_unix_secs: None,
            },
            DirEntry {
                name: "target".into(),
                path: "/target".into(),
                is_dir: true,
                is_symlink: false,
                is_hidden: false,
                is_ignored: true,
                size_bytes: 0,
                modified_unix_secs: None,
            },
            DirEntry {
                name: "Alpha.rs".into(),
                path: "/Alpha.rs".into(),
                is_dir: false,
                is_symlink: false,
                is_hidden: false,
                is_ignored: false,
                size_bytes: 1,
                modified_unix_secs: None,
            },
            DirEntry {
                name: "src".into(),
                path: "/src".into(),
                is_dir: true,
                is_symlink: false,
                is_hidden: false,
                is_ignored: false,
                size_bytes: 0,
                modified_unix_secs: None,
            },
        ];
        sort_dir_entries(&mut entries);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["src", "target", "Alpha.rs", "zebra.rs"]);
    }

    #[test]
    fn lru_file_content_cache_enforces_byte_and_entry_limits() {
        let cache = FileContentCache::new(4, 100);
        let make = |p: &str, len: usize| FileContent {
            path: p.into(),
            bytes: vec![b'a'; len],
            total_size_bytes: len as u64,
            truncated: false,
            meta: FileMeta {
                path: p.into(),
                size_bytes: len as u64,
                modified_unix_secs: None,
                is_dir: false,
                kind: FileKind::Text,
                mime_hint: Some("text/plain".into()),
            },
        };

        cache.insert("a".into(), make("a", 40));
        cache.insert("b".into(), make("b", 40));
        assert_eq!(cache.total_bytes(), 80);
        assert!(cache.get("a").is_some()); // promotes "a"

        // Inserting 40 bytes evicts LRU ("b") to stay within 100 bytes
        cache.insert("c".into(), make("c", 40));
        assert!(cache.get("b").is_none());
        assert!(cache.get("a").is_some());
        assert!(cache.get("c").is_some());
        assert_eq!(cache.total_bytes(), 80);

        // Oversized item is skipped without corrupting existing entries
        cache.insert("huge".into(), make("huge", 200));
        assert!(cache.get("huge").is_none());
        assert_eq!(cache.total_bytes(), 80);

        cache.invalidate("a");
        assert_eq!(cache.total_bytes(), 40);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn protected_agy_internal_path_blocks_all_internal_variants_and_allows_workspace() {
        let home = Some("/Users/alice");
        assert!(is_protected_agy_internal_path(
            "/Users/alice/.gemini/antigravity-cli/brain/abc/plan.md",
            home
        ));
        assert!(is_protected_agy_internal_path(
            "~/.gemini/antigravity-cli/conversation_summaries.db",
            home
        ));
        assert!(is_protected_agy_internal_path(
            "/Users/alice/project/../.gemini/antigravity-cli/settings.json",
            home
        ));
        assert!(is_protected_agy_internal_path(
            "/home/ubuntu/.gemini/antigravity-cli/brain/id/notes.md",
            None
        ));
        assert!(!is_protected_agy_internal_path(
            "/Users/alice/project/README.md",
            home
        ));
        assert!(!is_protected_agy_internal_path(
            "/Users/alice/.gemini/other-tool/file.md",
            home
        ));
    }
}
