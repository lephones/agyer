use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;

/// Resolved target of a terminal or Markdown hyperlink (GEMINI.md §7.3 & §8.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HyperlinkTarget {
    WebUrl(String),
    File {
        path: String,
        line_start: Option<usize>,
        line_end: Option<usize>,
        col: Option<usize>,
    },
}

/// A hyperlink match found in a line of text with byte offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyperlinkMatch {
    pub start_byte: usize,
    pub end_byte: usize,
    pub raw_text: String,
    pub target: HyperlinkTarget,
}

/// Parses an OSC 8 URI (`http://`, `https://`, or `file:///path#L10-L20`).
pub fn parse_osc8_uri(uri: &str) -> Option<HyperlinkTarget> {
    let trimmed = uri.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let parsed = Url::parse(trimmed).ok()?;
        return Some(HyperlinkTarget::WebUrl(parsed.into()));
    }

    if trimmed.starts_with("file://") {
        let parsed = Url::parse(trimmed).ok()?;
        let fragment = parsed.fragment().map(str::to_string);
        let decoded_path = percent_decode_path(parsed.path());
        if decoded_path.is_empty() {
            return None;
        }
        let (clean_path, mut line_start, mut line_end, mut col) =
            split_path_and_location(&decoded_path);
        if let Some(frag) = fragment.as_deref() {
            if let Some((ls, le, frag_col)) = parse_hash_line_fragment(frag) {
                line_start = Some(ls);
                line_end = le;
                col = frag_col;
            }
        }
        return Some(HyperlinkTarget::File {
            path: clean_path,
            line_start,
            line_end,
            col,
        });
    }

    None
}

/// Detects URLs and file paths (with optional `:line`, `:line:col`, `#L10`, `#L10-L20`) in a line.
pub fn detect_hyperlinks(line: &str) -> Vec<HyperlinkMatch> {
    static COMBINED_RE: OnceLock<Regex> = OnceLock::new();
    let re = COMBINED_RE.get_or_init(|| {
        Regex::new(
            r#"(?x)
            (?P<url>https?://[^\s<>"'`，。；：！？（）【】《》“”‘’、]+)
            |
            (?P<file_uri>file://[^\s<>"'`，。；：！？（）【】《》“”‘’、]+)
            |
            (?P<path>
                (?:
                    ~/[^\s:"'<>`\(\)\[\],;，。；：！？（）【】《》“”‘’、]+
                    |
                    \.\.?/[^\s:"'<>`\(\)\[\],;，。；：！？（）【】《》“”‘’、]+
                    |
                    /(?:[^\s:"'<>`\(\)\[\],;/，。；：！？（）【】《》“”‘’、]+/)*
                     (?:
                        [^\s:"'<>`\(\)\[\],;/，。；：！？（）【】《》“”‘’、]+\.[A-Za-z0-9_+-]{1,12}
                        |
                        (?:Makefile|Dockerfile|Justfile|README|LICENSE|Vagrantfile|Gemfile|Rakefile)
                     )
                    |
                    [A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)+\.[A-Za-z0-9_+-]{1,12}
                    |
                    [A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*/(?:Makefile|Dockerfile|Justfile|README|LICENSE)
                )
                (?:\#[Ll]\d+(?:-[Ll]?\d+)?|:\d+(?::\d+)?)?
                |
                (?:
                    /(?:[^\s:"'<>`\(\)\[\],;/，。；：！？（）【】《》“”‘’、]+/)+[^\s:"'<>`\(\)\[\],;/，。；：！？（）【】《》“”‘’、]+
                    |
                    [A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)+
                )
                (?:\#[Ll]\d+(?:-[Ll]?\d+)?|:\d+(?::\d+)?)
            )
            "#,
        )
        .expect("valid hyperlink detection regex")
    });

    let mut matches = Vec::new();
    for caps in re.captures_iter(line) {
        if let Some(m) = caps.name("url") {
            let trimmed = trim_balanced_trailing_punctuation(m.as_str());
            if !trimmed.is_empty() && Url::parse(trimmed).is_ok() {
                matches.push(HyperlinkMatch {
                    start_byte: m.start(),
                    end_byte: m.start() + trimmed.len(),
                    raw_text: trimmed.to_string(),
                    target: HyperlinkTarget::WebUrl(trimmed.to_string()),
                });
            }
        } else if let Some(m) = caps.name("file_uri") {
            let trimmed = trim_balanced_trailing_punctuation(m.as_str());
            if let Some(target) = parse_osc8_uri(trimmed) {
                matches.push(HyperlinkMatch {
                    start_byte: m.start(),
                    end_byte: m.start() + trimmed.len(),
                    raw_text: trimmed.to_string(),
                    target,
                });
            }
        } else if let Some(m) = caps.name("path") {
            let trimmed = trim_path_trailing_punctuation(m.as_str());
            if trimmed.is_empty() {
                continue;
            }
            let (path, line_start, line_end, col) = split_path_and_location(trimmed);
            if path.is_empty() {
                continue;
            }
            matches.push(HyperlinkMatch {
                start_byte: m.start(),
                end_byte: m.start() + trimmed.len(),
                raw_text: trimmed.to_string(),
                target: HyperlinkTarget::File {
                    path,
                    line_start,
                    line_end,
                    col,
                },
            });
        }
    }

    matches
}

/// Splits optional location suffixes (`#L10-L20`, `#L10-20`, `#L10`, `:42:10`, `:42`) off a file path.
pub fn split_path_and_location(
    raw: &str,
) -> (String, Option<usize>, Option<usize>, Option<usize>) {
    if let Some((base, frag)) = raw.rsplit_once('#') {
        if !base.is_empty() {
            if let Some((ls, le, col)) = parse_hash_line_fragment(frag) {
                return (base.to_string(), Some(ls), le, col);
            }
        }
    }

    static COLON_RE: OnceLock<Regex> = OnceLock::new();
    let re = COLON_RE.get_or_init(|| {
        Regex::new(r"^(?P<path>.+?):(?P<line>\d+)(?::(?P<col>\d+))?$").expect("valid colon regex")
    });
    if let Some(caps) = re.captures(raw) {
        let line = caps["line"].parse::<usize>().ok().filter(|&n| n > 0);
        let col = caps
            .name("col")
            .and_then(|m| m.as_str().parse::<usize>().ok())
            .filter(|&n| n > 0);
        if line.is_some() {
            return (caps["path"].to_string(), line, None, col);
        }
    }

    (raw.to_string(), None, None, None)
}

/// Resolves `~`, relative paths, and `.`/`..` segments into a normalized POSIX path.
/// Works identically for Local macOS paths and remote SSH POSIX paths.
pub fn resolve_file_path(
    raw_path: &str,
    base_dir: Option<&str>,
    home_dir: Option<&str>,
) -> String {
    let trimmed = raw_path.trim();
    let expanded = if trimmed == "~" {
        home_dir.unwrap_or("~").to_string()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        match home_dir.filter(|h| !h.is_empty()) {
            Some(home) => format!("{}/{}", home.trim_end_matches('/'), rest),
            None => trimmed.to_string(),
        }
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else if let Some(base) = base_dir.filter(|b| !b.is_empty()) {
        format!("{}/{}", base.trim_end_matches('/'), trimmed)
    } else {
        trimmed.to_string()
    };

    normalize_posix_path(&expanded)
}

fn parse_hash_line_fragment(frag: &str) -> Option<(usize, Option<usize>, Option<usize>)> {
    static FRAG_RE: OnceLock<Regex> = OnceLock::new();
    let re = FRAG_RE.get_or_init(|| {
        Regex::new(r"^[Ll](?P<start>\d+)(?:-[Ll]?(?P<end>\d+)|[:Cc](?P<col>\d+))?$")
            .expect("frag regex")
    });
    let caps = re.captures(frag)?;
    let start = caps["start"].parse::<usize>().ok().filter(|&n| n > 0)?;
    let end = caps
        .name("end")
        .and_then(|m| m.as_str().parse::<usize>().ok())
        .filter(|&n| n > 0);
    let col = caps
        .name("col")
        .and_then(|m| m.as_str().parse::<usize>().ok())
        .filter(|&n| n > 0);
    Some((start, end, col))
}

fn normalize_posix_path(path: &str) -> String {
    let is_abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                        continue;
                    }
                }
                if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if is_abs {
        format!("/{}", parts.join("/"))
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn percent_decode_path(input: &str) -> String {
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

/// Trims trailing punctuation from URLs / file URIs while preserving balanced parentheses or brackets
/// (e.g. `https://en.wikipedia.org/wiki/Rust_(programming_language)`).
fn trim_balanced_trailing_punctuation(mut s: &str) -> &str {
    while let Some(last) = s.chars().last() {
        let should_strip = match last {
            '.' | ',' | ';' | '!' | '?' | ':' => true,
            ')' => {
                let opens = s.chars().filter(|&c| c == '(').count();
                let closes = s.chars().filter(|&c| c == ')').count();
                closes > opens
            }
            ']' => {
                let opens = s.chars().filter(|&c| c == '[').count();
                let closes = s.chars().filter(|&c| c == ']').count();
                closes > opens
            }
            '}' => {
                let opens = s.chars().filter(|&c| c == '{').count();
                let closes = s.chars().filter(|&c| c == '}').count();
                closes > opens
            }
            _ => false,
        };
        if should_strip {
            s = &s[..s.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    s
}

fn trim_path_trailing_punctuation(s: &str) -> &str {
    s.trim_end_matches(['.', ',', ';', '!', '?', ':', ')', ']', '}'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc8_parses_file_uris_with_percent_encoding_cjk_hosts_and_ranges() {
        let t = parse_osc8_uri(
            "file:///Users/alice/my%20proj/%E8%AE%A1%E5%88%92.md#L10-L20",
        )
        .unwrap();
        assert_eq!(
            t,
            HyperlinkTarget::File {
                path: "/Users/alice/my proj/计划.md".into(),
                line_start: Some(10),
                line_end: Some(20),
                col: None,
            }
        );

        let remote = parse_osc8_uri("file://prod-gpu/home/ubuntu/app/main.rs#L42").unwrap();
        assert_eq!(
            remote,
            HyperlinkTarget::File {
                path: "/home/ubuntu/app/main.rs".into(),
                line_start: Some(42),
                line_end: None,
                col: None,
            }
        );

        let colon = parse_osc8_uri("file:///srv/work/lib.rs:12:5").unwrap();
        assert_eq!(
            colon,
            HyperlinkTarget::File {
                path: "/srv/work/lib.rs".into(),
                line_start: Some(12),
                line_end: None,
                col: Some(5),
            }
        );

        let web = parse_osc8_uri("https://docs.rs/tokio/latest/tokio/").unwrap();
        assert_eq!(
            web,
            HyperlinkTarget::WebUrl("https://docs.rs/tokio/latest/tokio/".into())
        );

        assert!(parse_osc8_uri("mailto:test@example.com").is_none());
    }

    #[test]
    fn detect_hyperlinks_preserves_balanced_url_parens_and_strips_noise() {
        let line = "See (https://en.wikipedia.org/wiki/Rust_(programming_language)), and [https://example.com/a].";
        let hits = detect_hyperlinks(line);
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0].target,
            HyperlinkTarget::WebUrl(
                "https://en.wikipedia.org/wiki/Rust_(programming_language)".into()
            )
        );
        assert_eq!(
            hits[1].target,
            HyperlinkTarget::WebUrl("https://example.com/a".into())
        );
    }

    #[test]
    fn detect_hyperlinks_handles_compiler_outputs_relative_home_and_cjk_sentences() {
        let rust_err = "   --> crates/agyer-core/src/lib.rs:42:10: expected `u32`";
        let hits = detect_hyperlinks(rust_err);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].target,
            HyperlinkTarget::File {
                path: "crates/agyer-core/src/lib.rs".into(),
                line_start: Some(42),
                line_end: None,
                col: Some(10),
            }
        );

        let mixed = "请查看 ~/notes/计划.md#L5-L12，或者 ./scripts/build.sh:8 和 /Users/alice/proj/Makefile！";
        let hits = detect_hyperlinks(mixed);
        assert_eq!(hits.len(), 3);
        assert_eq!(
            hits[0].target,
            HyperlinkTarget::File {
                path: "~/notes/计划.md".into(),
                line_start: Some(5),
                line_end: Some(12),
                col: None,
            }
        );
        assert_eq!(
            hits[1].target,
            HyperlinkTarget::File {
                path: "./scripts/build.sh".into(),
                line_start: Some(8),
                line_end: None,
                col: None,
            }
        );
        assert_eq!(
            hits[2].target,
            HyperlinkTarget::File {
                path: "/Users/alice/proj/Makefile".into(),
                line_start: None,
                line_end: None,
                col: None,
            }
        );

        let file_uri_line = "Artifact: file:///home/u/.gemini/antigravity-cli/brain/1234/plan.md#L3-L9.";
        let hits = detect_hyperlinks(file_uri_line);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].target,
            HyperlinkTarget::File {
                path: "/home/u/.gemini/antigravity-cli/brain/1234/plan.md".into(),
                line_start: Some(3),
                line_end: Some(9),
                col: None,
            }
        );
    }

    #[test]
    fn resolve_file_path_works_for_local_and_ssh_contexts() {
        assert_eq!(
            resolve_file_path("~", None, Some("/home/ubuntu")),
            "/home/ubuntu"
        );
        assert_eq!(
            resolve_file_path("~/work/../work/./src/main.rs", None, Some("/home/ubuntu/")),
            "/home/ubuntu/work/src/main.rs"
        );
        assert_eq!(
            resolve_file_path("./src/lib.rs", Some("/srv/proj/"), Some("/home/ubuntu")),
            "/srv/proj/src/lib.rs"
        );
        assert_eq!(
            resolve_file_path("../../etc/hosts", Some("/srv/proj"), Some("/home/ubuntu")),
            "/etc/hosts"
        );
        assert_eq!(
            resolve_file_path("/abs//path/./file.rs", Some("/srv/proj"), Some("/home/ubuntu")),
            "/abs/path/file.rs"
        );
        assert_eq!(resolve_file_path("/", None, None), "/");
    }

    #[test]
    fn split_path_and_location_supports_all_suffix_forms() {
        assert_eq!(
            split_path_and_location("a/b.rs#L10-L20"),
            ("a/b.rs".into(), Some(10), Some(20), None)
        );
        assert_eq!(
            split_path_and_location("a/b.rs#L10-20"),
            ("a/b.rs".into(), Some(10), Some(20), None)
        );
        assert_eq!(
            split_path_and_location("a/b.rs#L42"),
            ("a/b.rs".into(), Some(42), None, None)
        );
        assert_eq!(
            split_path_and_location("a/b.rs:42:10"),
            ("a/b.rs".into(), Some(42), None, Some(10))
        );
        assert_eq!(
            split_path_and_location("a/b.rs:42"),
            ("a/b.rs".into(), Some(42), None, None)
        );
        assert_eq!(
            split_path_and_location("a/b.rs"),
            ("a/b.rs".into(), None, None, None)
        );
    }
}
