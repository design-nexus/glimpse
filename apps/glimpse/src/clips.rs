//! The `cb` provider (Nyx Clipboard with Omarchy built-in clipboard fallback), for both panels:
//! rows from the Nyx Clipboard service (`Clipboard1`) when available, or from Omarchy's
//! `~/.local/state/omarchy/clipboard-history.json` and paste helpers otherwise.
//! Verification codes never come through here.

use gtk::{gio, glib, prelude::*};

const BUS: &str = "io.github.design_nexus.nyx.Clipboard1";
const PATH: &str = "/io/github/design_nexus/nyx/Clipboard1";
const IFACE: &str = "io.github.design_nexus.nyx.Clipboard1";

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Nyx,
    Omarchy { mime: String, path: String },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cb {
    Entry {
        id: i64,
        kind: String,
        pinned: bool,
        size: u64,
        app: String,
        source: Source,
    },
    /// Clipboard isn't installed or its service isn't answering.
    Unavailable,
    /// Guidance in place of results; Enter does nothing.
    Help,
}

/// What a row is asked to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    Paste,
    PastePlain,
    Copy,
    Pin,
    Delete,
    /// Open the Clipboard popup.
    Open,
}

impl Cb {
    pub fn key(&self) -> String {
        match self {
            Cb::Entry { id, source: Source::Omarchy { .. }, .. } => format!("cb:omarchy:{id}"),
            Cb::Entry { id, .. } => format!("cb:{id}"),
            other => format!("cb:{other:?}"),
        }
    }

    pub fn is_omarchy(&self) -> bool {
        matches!(self, Cb::Entry { source: Source::Omarchy { .. }, .. })
    }

    pub fn icon(&self) -> &'static str {
        match self {
            Cb::Entry { kind, .. } => match kind.as_str() {
                "image" => "image-x-generic-symbolic",
                "url" => "web-browser-symbolic",
                "files" => "folder-documents-symbolic",
                "code" => "applications-engineering-symbolic",
                "rich" | "html" => "text-html-symbolic",
                _ => "edit-paste-symbolic",
            },
            Cb::Unavailable => "dialog-warning-symbolic",
            Cb::Help => "system-search-symbolic",
        }
    }

    pub fn hints(&self) -> Vec<(&'static [&'static str], &'static str)> {
        match self {
            Cb::Entry { source: Source::Omarchy { .. }, .. } => {
                vec![(&["Enter"][..], "Paste"), (&["Alt", "Enter"][..], "Copy")]
            }
            Cb::Entry { kind, .. } => {
                let mut v = vec![(&["Enter"][..], "Paste")];
                if kind != "image" {
                    v.push((&["Ctrl", "Enter"][..], "Plain text"));
                }
                v.push((&["Alt", "Enter"][..], "Copy"));
                v
            }
            Cb::Unavailable | Cb::Help => vec![],
        }
    }

    pub fn details(&self) -> Vec<(String, String)> {
        match self {
            Cb::Entry { kind, pinned, size, app, source, .. } => {
                let mut d = vec![("Kind".to_string(), kind_name(kind).to_string())];
                if !app.is_empty() {
                    d.push(("Copied in".into(), app.clone()));
                }
                if *size > 0 || matches!(source, Source::Nyx) {
                    d.push(("Size".into(), human(*size)));
                }
                if *pinned {
                    d.push(("Pinned".into(), "Yes".into()));
                }
                if let Source::Omarchy { path, .. } = source {
                    d.push(("Source".into(), "Omarchy Clipboard".into()));
                    if kind == "image" && !path.is_empty() {
                        d.push(("File".into(), path.clone()));
                    }
                }
                d
            }
            _ => vec![],
        }
    }
}

fn kind_name(kind: &str) -> &'static str {
    match kind {
        "url" => "Link",
        "image" => "Image",
        "files" => "Files",
        "code" => "Code",
        "markdown" => "Markdown",
        "html" => "HTML",
        "rich" => "Formatted text",
        _ => "Text",
    }
}

fn human(b: u64) -> String {
    match b {
        b if b < 1024 => format!("{b} B"),
        b if b < 1024 * 1024 => format!("{:.1} KB", b as f64 / 1024.0),
        b => format!("{:.1} MB", b as f64 / 1_048_576.0),
    }
}

async fn call(method: &str, args: Option<glib::Variant>) -> Result<glib::Variant, String> {
    let bus = gio::bus_get_future(gio::BusType::Session).await.map_err(|e| e.to_string())?;
    bus.call_future(Some(BUS), PATH, IFACE, method, args.as_ref(), None, gio::DBusCallFlags::NONE, 10_000).await.map_err(
        |mut e| {
            gio::DBusError::strip_remote_error(&mut e);
            e.message().to_string()
        },
    )
}

/// One row: title, second line, what it is.
pub type Row = (String, String, Cb);

fn ago(ts: f64) -> String {
    let now = glib::real_time() as f64 / 1e6;
    let s = (now - ts).max(0.0);
    match s {
        s if s < 60.0 => "now".into(),
        s if s < 3600.0 => format!("{} min ago", (s / 60.0) as i64),
        s if s < 86_400.0 => format!("{} h ago", (s / 3600.0) as i64),
        s => format!("{} days ago", (s / 86_400.0) as i64),
    }
}

fn omarchy_history_path() -> Option<std::path::PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/state")))?;
    Some(state.join("omarchy/clipboard-history.json"))
}

fn has_command(name: &str) -> bool {
    if std::path::Path::new("/usr/bin").join(name).is_file() {
        return true;
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

fn help_row(text: &str) -> Row {
    let help = if text.is_empty() {
        (
            "Nothing copied yet".to_string(),
            "cb finds what you copied · cb img: · cb url: · Super + Ctrl + V opens Clipboard".to_string(),
        )
    } else {
        (
            format!("Nothing copied matches “{text}”"),
            "Try fewer or other words, or a kind: cb img: · cb url: · cb code:".to_string(),
        )
    };
    (help.0, help.1, Cb::Help)
}

fn collapse_preview(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut in_ws = false;
    let mut count = 0;
    for ch in text.trim().chars() {
        if ch.is_whitespace() {
            if !in_ws {
                if count >= max_chars {
                    out.push('…');
                    return out;
                }
                out.push(' ');
                count += 1;
                in_ws = true;
            }
        } else {
            if count >= max_chars {
                out.push('…');
                return out;
            }
            out.push(ch);
            count += 1;
            in_ws = false;
        }
    }
    out
}

fn decode_file_uri(uri: &str) -> Option<String> {
    let v = uri.trim();
    let rest = v.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost/").map(|_| &rest[9..]).unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(b) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

fn file_paths(text: &str) -> Vec<String> {
    text.lines().filter_map(decode_file_uri).collect()
}

fn parse_kind_filter(text: &str) -> (Option<&'static str>, &str) {
    let trimmed = text.trim();
    for (prefix, kind) in [
        ("img:", "image"),
        ("image:", "image"),
        ("url:", "url"),
        ("link:", "url"),
        ("files:", "files"),
        ("file:", "files"),
        ("text:", "text"),
    ] {
        if trimmed.len() >= prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return (Some(kind), trimmed[prefix.len()..].trim());
        }
    }
    (None, trimmed)
}

fn search_omarchy_entries(entries: &[serde_json::Value], text: &str) -> Vec<Row> {
    let (kind_filter, needle_raw) = parse_kind_filter(text);
    let needle = needle_raw.to_lowercase();
    let mut rows = Vec::new();

    for (index, val) in entries.iter().enumerate() {
        let row = if val.is_object() && val["type"].as_str() == Some("image") {
            let path = val["path"].as_str().unwrap_or("");
            if path.is_empty() {
                continue;
            }
            let mime = val["mime"].as_str().unwrap_or("image/png");
            let captured = val["capturedAt"].as_str().unwrap_or("");
            let title = if !captured.is_empty() {
                if mime == "image/png" {
                    format!("Screenshot from {captured}")
                } else {
                    format!("Image from {captured}")
                }
            } else {
                "Image".to_string()
            };
            let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let searchable = format!("image screenshot {mime} {captured} {path}").to_lowercase();
            let second = if size > 0 {
                format!("Image · {}", human(size))
            } else {
                "Image".to_string()
            };
            (
                "image",
                searchable,
                (
                    title,
                    second,
                    Cb::Entry {
                        id: index as i64,
                        kind: "image".into(),
                        pinned: false,
                        size,
                        app: String::new(),
                        source: Source::Omarchy { mime: mime.into(), path: path.into() },
                    },
                ),
            )
        } else {
            let raw = if let Some(s) = val.as_str() {
                s
            } else if val.is_object() && val["type"].as_str() == Some("text") {
                val["text"].as_str().unwrap_or("")
            } else {
                continue;
            };
            if raw.trim().is_empty() {
                continue;
            }
            let paths = file_paths(raw);
            let (kind, title, searchable) = if !paths.is_empty() {
                let title = if paths.len() == 1 {
                    paths[0].rsplit('/').next().unwrap_or(&paths[0]).to_string()
                } else {
                    format!("{} files", paths.len())
                };
                let searchable = format!("{raw} {}", paths.join(" ")).to_lowercase();
                ("files", title, searchable)
            } else {
                let trimmed = raw.trim();
                let is_url = (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
                    && !trimmed.chars().any(char::is_whitespace);
                let kind = if is_url { "url" } else { "text" };
                let title = collapse_preview(raw, 120);
                (kind, title, raw.to_lowercase())
            };
            let size = raw.len() as u64;
            let second = format!("{} · {}", kind_name(kind), human(size));
            (
                kind,
                searchable,
                (
                    title,
                    second,
                    Cb::Entry {
                        id: index as i64,
                        kind: kind.into(),
                        pinned: false,
                        size,
                        app: String::new(),
                        source: Source::Omarchy { mime: "text/plain".into(), path: String::new() },
                    },
                ),
            )
        };

        if let Some(wanted) = kind_filter {
            if row.0 != wanted {
                continue;
            }
        }
        if !needle.is_empty() && !row.1.contains(&needle) {
            continue;
        }
        rows.push(row.2);
        if rows.len() >= 20 {
            break;
        }
    }

    if rows.is_empty() {
        rows.push(help_row(text));
    }
    rows
}

fn lookup_omarchy(text: &str) -> Option<Vec<Row>> {
    let history_path = omarchy_history_path()?;
    if !history_path.exists() && !has_command("omarchy-clipboard-paste-text") {
        return None;
    }
    let entries: Vec<serde_json::Value> = std::fs::read_to_string(&history_path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    Some(search_omarchy_entries(&entries, text))
}

/// The rows for a `cb` query.
pub async fn lookup(text: &str) -> (Vec<Row>, String) {
    let query = serde_json::json!({ "text": text, "limit": 20 }).to_string();
    let reply = match call("Search", Some((query,).to_variant())).await {
        Ok(v) => v,
        Err(e) => {
            if let Some(rows) = lookup_omarchy(text) {
                return (rows, String::new());
            }
            let row = ("Clipboard isn't answering".to_string(), e, Cb::Unavailable);
            return (vec![row], String::new());
        }
    };
    let json = reply.child_value(0).str().unwrap_or("[]").to_string();
    let entries: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap_or_default();
    let mut rows: Vec<Row> = entries
        .iter()
        .filter_map(|e| {
            let id = e["id"].as_i64()?;
            let kind = e["kind"].as_str().unwrap_or("text").to_string();
            let app = e["app"].as_str().unwrap_or("").to_string();
            let short_app = app.rsplit('.').next().unwrap_or(&app).to_string();
            let mut second = vec![kind_name(&kind).to_string(), ago(e["last_used"].as_f64().unwrap_or(0.0))];
            if !short_app.is_empty() {
                second.insert(1, short_app);
            }
            Some((
                e["preview"].as_str().unwrap_or("").to_string(),
                second.join(" · "),
                Cb::Entry {
                    id,
                    kind,
                    pinned: e["pinned"] == true,
                    size: e["size"].as_u64().unwrap_or(0),
                    app,
                    source: Source::Nyx,
                },
            ))
        })
        .collect();
    if rows.is_empty() {
        rows.push(help_row(text));
    }
    (rows, String::new())
}

/// Whether `how` hides the panel before it runs, so a paste reaches the window under it.
pub fn hides_first(how: How) -> bool {
    matches!(how, How::Paste | How::PastePlain | How::Copy | How::Open)
}

/// Acts on an entry in the service; what to say about it when the panel stays (Pin, Delete).
pub async fn perform(cb: &Cb, how: How) -> Result<&'static str, String> {
    let Cb::Entry { id, kind, pinned, source, .. } = cb else {
        return Err("Clipboard entry isn't available".to_string());
    };
    match source {
        Source::Nyx => match how {
            How::Paste | How::PastePlain => {
                call("Paste", Some((vec![*id], how == How::PastePlain).to_variant())).await.map(|_| "Pasted")
            }
            How::Copy => call("Copy", Some((*id, false).to_variant())).await.map(|_| "Copied"),
            How::Pin => {
                call("SetPinned", Some((*id, !*pinned).to_variant())).await.map(|_| if *pinned { "Unpinned" } else { "Pinned" })
            }
            How::Delete => call("Delete", Some((vec![*id],).to_variant())).await.map(|_| "Deleted"),
            How::Open => std::process::Command::new("nyx-clipboard")
                .arg("--show")
                .spawn()
                .map(|_| "Opened")
                .map_err(|_| "Couldn't open Clipboard".to_string()),
        },
        Source::Omarchy { mime, path } => match how {
            How::Paste | How::PastePlain => {
                let res = if kind == "image" {
                    std::process::Command::new("omarchy-clipboard-paste-file").args([mime.as_str(), path.as_str()]).spawn()
                } else {
                    std::process::Command::new("omarchy-clipboard-paste-text")
                        .args(["--shift-insert", "--history-index", &id.to_string()])
                        .spawn()
                };
                res.map(|_| "Pasted").map_err(|e| format!("Couldn't paste: {e}"))
            }
            How::Copy => {
                let res = if kind == "image" {
                    std::process::Command::new("omarchy-clipboard-paste-file")
                        .args(["--copy-only", mime.as_str(), path.as_str()])
                        .spawn()
                } else {
                    std::process::Command::new("omarchy-clipboard-paste-text")
                        .args(["--copy-only", "--history-index", &id.to_string()])
                        .spawn()
                };
                res.map(|_| "Copied").map_err(|e| format!("Couldn't copy: {e}"))
            }
            How::Open => std::process::Command::new("omarchy-shell")
                .args(["shell", "summon", "omarchy.clipboard"])
                .spawn()
                .map(|_| "Opened")
                .map_err(|e| format!("Couldn't open Clipboard: {e}")),
            How::Pin | How::Delete => Err("Open Clipboard (Super + Ctrl + V) to manage history".to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn omarchy_search_kinds_and_filters() {
        let entries = vec![
            json!({ "type": "text", "text": "hello\nworld" }),
            json!({ "type": "text", "text": "https://example.com/docs" }),
            json!({ "type": "text", "text": "file:///tmp/my%20file.txt" }),
            json!({ "type": "image", "path": "/tmp/nonexistent.png", "mime": "image/png", "capturedAt": "2027-01-01 12:00" }),
        ];

        let all = search_omarchy_entries(&entries, "");
        assert_eq!(all.len(), 4);
        assert_eq!(all[0].0, "hello world");
        assert!(all[0].2.is_omarchy());
        assert_eq!(all[1].0, "https://example.com/docs");
        assert_eq!(all[2].0, "my file.txt");
        assert_eq!(all[3].0, "Screenshot from 2027-01-01 12:00");

        let imgs = search_omarchy_entries(&entries, "img:");
        assert_eq!(imgs.len(), 1);
        assert!(matches!(&imgs[0].2, Cb::Entry { kind, id: 3, .. } if kind == "image"));

        let urls = search_omarchy_entries(&entries, "url: example");
        assert_eq!(urls.len(), 1);
        assert!(matches!(&urls[0].2, Cb::Entry { kind, id: 1, .. } if kind == "url"));

        let files = search_omarchy_entries(&entries, "files:");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "my file.txt");

        let none = search_omarchy_entries(&entries, "definitely-missing");
        assert_eq!(none.len(), 1);
        assert_eq!(none[0].2, Cb::Help);
    }

    #[test]
    fn omarchy_utf8_truncation_and_empty_help() {
        let long = "🦀".repeat(150);
        let entries = vec![json!({ "type": "text", "text": long })];
        let rows = search_omarchy_entries(&entries, "");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].0.ends_with('…'));
        assert_eq!(rows[0].0.chars().count(), 121);

        let empty = search_omarchy_entries(&[], "");
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].0, "Nothing copied yet");
        assert_eq!(empty[0].2, Cb::Help);
    }
}
