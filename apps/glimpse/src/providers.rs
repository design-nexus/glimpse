//! Local provider contract. Discovery returns data; only the dispatcher executes an Effect.
use crate::{
    config::{Config, Paths},
    learning::{Profile, Rank},
    plugins,
    query::Matcher,
};
use anyhow::{Result, bail};
use std::collections::BTreeMap;
#[derive(Clone, Debug)]
pub enum Target {
    App(String),
    File(std::path::PathBuf),
    System(String),
    Omarchy(String),
    Service(String),
    Window(String),
    SecurityTool(String, Option<String>),
    Calendar(Option<String>),
    Mail(MailAction),
    FillQuery(String),
    Plugin(String, String, plugins::Action),
    /// An action a Nyx app offers through Nyx AI Core's shared registry.
    Shared(String),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MailAction {
    Open,
    Compose(Option<String>),
    Folder(String),
}
#[derive(Clone, Debug)]
pub struct Candidate {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub keywords: String,
    pub target: Target,
}
#[derive(Clone, Debug)]
pub struct ContextAction {
    pub id: String,
    pub title: String,
}
pub struct SearchContext<'a> {
    pub paths: &'a Paths,
    pub config: &'a Config,
    pub query: &'a str,
    pub cancelled: &'a dyn Fn() -> bool,
}
pub trait Provider: Send {
    fn id(&self) -> &str;
    fn discover(&mut self, context: &SearchContext<'_>) -> Result<Vec<Candidate>>;
    fn actions(&self, target: &Target) -> Vec<ContextAction> {
        actions(target)
    }
    fn resolve(&self, context: &SearchContext<'_>, target: &Target, action: &str) -> Result<Effect> {
        resolve(context.paths, target, action)
    }
}
#[derive(Default)]
pub struct Registry {
    providers: BTreeMap<String, Box<dyn Provider>>,
}
impl Registry {
    pub fn register(&mut self, provider: impl Provider + 'static) -> Result<()> {
        let id = provider.id().to_string();
        if id.is_empty() || self.providers.contains_key(&id) {
            bail!("Duplicate or empty provider ID: {id}");
        }
        self.providers.insert(id, Box::new(provider));
        Ok(())
    }
    pub fn search(&mut self, context: &SearchContext<'_>, profile: &Profile) -> (Vec<(Rank, Candidate)>, Vec<String>) {
        let matcher = Matcher::new(context.query);
        let mut found = Vec::new();
        let mut errors = Vec::new();
        for (id, provider) in &mut self.providers {
            if (context.cancelled)() {
                break;
            }
            match provider.discover(context) {
                Ok(candidates) => {
                    for candidate in candidates {
                        if let Some(rank) = profile.rank(
                            context.config,
                            &matcher,
                            context.query,
                            &candidate.id,
                            &candidate.title,
                            &candidate.keywords,
                        ) {
                            found.push((rank, candidate));
                        }
                    }
                }
                Err(e) => errors.push(format!("{id}: {e}")),
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.title.cmp(&b.1.title)).then(a.1.id.cmp(&b.1.id)));
        (found, errors)
    }
}
pub struct Applications(pub Vec<(String, String, String)>);
impl Provider for Applications {
    fn id(&self) -> &str {
        "applications"
    }
    fn discover(&mut self, _: &SearchContext<'_>) -> Result<Vec<Candidate>> {
        Ok(self
            .0
            .iter()
            .map(|(id, title, keywords)| Candidate {
                id: format!("app:{id}"),
                title: title.clone(),
                subtitle: String::new(),
                keywords: keywords.clone(),
                target: Target::App(id.clone()),
            })
            .collect())
    }
}
/// A filename-only fallback cache; refreshed on SQLite data_version or scope changes.
#[derive(Default)]
pub struct Files {
    conn: Option<rusqlite::Connection>,
    version: Option<i64>,
    scope: String,
    entries: Vec<Candidate>,
}
impl Provider for Files {
    fn id(&self) -> &str {
        "files"
    }
    fn discover(&mut self, ctx: &SearchContext<'_>) -> Result<Vec<Candidate>> {
        if self.conn.is_none() {
            self.conn = Some(crate::index::open(ctx.paths)?);
        }
        let conn = self.conn.as_ref().unwrap();
        let stamp = format!("{:?}:{:?}", ctx.config.roots, ctx.config.excluded);
        let count: i64 = conn.query_row("PRAGMA data_version", [], |r| r.get(0))?;
        if self.version != Some(count) || self.scope != stamp {
            let mut stmt = conn.prepare("SELECT path,name FROM files")?;
            self.entries.clear();
            for item in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                if (ctx.cancelled)() {
                    self.version = None;
                    return Ok(vec![]);
                }
                let (path, name) = item?;
                let path = std::path::PathBuf::from(path);
                if !crate::config::forbidden(&path)
                    && ctx.config.roots.iter().any(|root| path.starts_with(root))
                    && !ctx.config.excluded.iter().any(|root| path.starts_with(root))
                {
                    self.entries.push(Candidate {
                        id: format!("file:{}", path.display()),
                        title: name,
                        subtitle: path.parent().unwrap_or(&path).display().to_string(),
                        keywords: String::new(),
                        target: Target::File(path),
                    });
                }
            }
            self.scope = stamp;
            self.version = Some(count);
        }
        let matcher = Matcher::new(ctx.query);
        // Avoid cloning a large catalogue. The registry applies the same ranker after this filter.
        let learned = Profile::load(ctx.paths, ctx.config).unwrap_or_default();
        let mut matched: Vec<_> = self
            .entries
            .iter()
            .take_while(|_| !(ctx.cancelled)())
            .filter_map(|c| learned.rank(ctx.config, &matcher, ctx.query, &c.id, &c.title, "").map(|rank| (rank, c)))
            .collect();
        matched.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.title.cmp(&b.1.title)));
        Ok(matched
            .into_iter()
            .filter(|(_, c)| match &c.target {
                Target::File(path) => crate::config::allowed(ctx.config, path),
                _ => false,
            })
            .take(30)
            .map(|(_, c)| c.clone())
            .collect())
    }
}
/// Read only the currently running, explicitly supported desktop service owners.
/// No activation or method invocation occurs during discovery.
pub struct DesktopServices;
impl Provider for DesktopServices {
    fn id(&self) -> &str {
        "desktop-services"
    }
    fn discover(&mut self, ctx: &SearchContext<'_>) -> Result<Vec<Candidate>> {
        let Some(rest) = ctx.query.strip_prefix("service ") else {
            return Ok(vec![]);
        };
        if rest.trim().is_empty() {
            return Ok(vec![]);
        }
        let mut cmd = std::process::Command::new("systemctl");
        cmd.args(["--user", "list-units", "--type=service", "--all", "--no-pager", "--plain", "--no-legend"]);
        let output = crate::process::capture_cancel(cmd, vec![], std::time::Duration::from_secs(2), 1024 * 1024, ctx.cancelled)?;
        Ok(String::from_utf8(output)?
            .lines()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                let unit = words.next()?;
                if !unit.ends_with(".service") || !unit.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.@:".contains(&b)) {
                    return None;
                }
                Some(Candidate {
                    id: format!("service:{unit}"),
                    title: format!("Service {unit}"),
                    subtitle: words.collect::<Vec<_>>().join(" "),
                    keywords: String::new(),
                    target: Target::Service(unit.into()),
                })
            })
            .collect())
    }
}

#[derive(Clone, Debug)]
pub enum Effect {
    LaunchApp(String, Option<String>),
    OpenFile(std::path::PathBuf, bool),
    Copy(String),
    Command(Vec<String>, bool),
    Plugin(plugins::Action),
}

fn valid_window_addr(addr: &str) -> bool {
    addr.starts_with("0x") && addr.len() > 2 && addr[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_sec_tool_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

/// Lists open Hyprland windows when the query is `win` or `win <filter>`.
pub struct Windows;
impl Provider for Windows {
    fn id(&self) -> &str {
        "windows"
    }
    fn discover(&mut self, ctx: &SearchContext<'_>) -> Result<Vec<Candidate>> {
        let q = ctx.query.trim();
        let lower = q.to_ascii_lowercase();
        if lower != "win" && !lower.starts_with("win ") {
            return Ok(vec![]);
        }
        let mut cmd = std::process::Command::new("hyprctl");
        cmd.args(["clients", "-j"]);
        let output = crate::process::capture_cancel(cmd, vec![], std::time::Duration::from_secs(2), 1024 * 1024, ctx.cancelled)?;
        let clients: serde_json::Value = serde_json::from_slice(&output)?;
        let Some(arr) = clients.as_array() else {
            return Ok(vec![]);
        };
        Ok(arr
            .iter()
            .filter_map(|c| {
                if c.get("mapped").and_then(|v| v.as_bool()) == Some(false)
                    || c.get("hidden").and_then(|v| v.as_bool()) == Some(true)
                {
                    return None;
                }
                let addr = c.get("address").and_then(|v| v.as_str())?;
                if !valid_window_addr(addr) {
                    return None;
                }
                let class = c.get("class").and_then(|v| v.as_str()).unwrap_or("");
                let raw_title = c.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let title = if raw_title.is_empty() { class } else { raw_title };
                if title.is_empty() {
                    return None;
                }
                let ws = c
                    .get("workspace")
                    .and_then(|w| {
                        w.get("name")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .or_else(|| w.get("id").and_then(|v| v.as_i64()).map(|n| n.to_string()))
                    })
                    .unwrap_or_default();
                Some(Candidate {
                    id: format!("win:{addr}"),
                    title: title.to_string(),
                    subtitle: if ws.is_empty() { class.to_string() } else { format!("{class} · Workspace {ws}") },
                    keywords: format!("win {class} {title} ws{ws}"),
                    target: Target::Window(addr.to_string()),
                })
            })
            .collect())
    }
}

/// Lists curated NyxOS security tools from `/var/lib/nyx/security-tools.json` when querying `sec` or `sec <filter>`.
pub struct SecurityTools;
impl Provider for SecurityTools {
    fn id(&self) -> &str {
        "security-tools"
    }
    fn discover(&mut self, ctx: &SearchContext<'_>) -> Result<Vec<Candidate>> {
        let q = ctx.query.trim();
        let lower = q.to_ascii_lowercase();
        if lower != "sec" && !lower.starts_with("sec ") {
            return Ok(vec![]);
        }
        let Ok(raw) = std::fs::read_to_string("/var/lib/nyx/security-tools.json") else {
            return Ok(vec![]);
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Ok(vec![]);
        };
        let Some(tools) = parsed.get("tools").and_then(|v| v.as_array()) else {
            return Ok(vec![]);
        };
        Ok(tools
            .iter()
            .filter_map(|t| {
                let name = t.get("name").and_then(|v| v.as_str())?;
                if !valid_sec_tool_name(name) {
                    return None;
                }
                let desktop_id = t
                    .get("desktop_files")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                    .and_then(|v| v.as_str())
                    .and_then(|p| std::path::Path::new(p).file_name())
                    .and_then(|s| s.to_str())
                    .map(str::to_string);
                let display_name = desktop_id
                    .as_deref()
                    .and_then(gio_unix::DesktopAppInfo::new)
                    .map(|app| {
                        use gio_unix::prelude::AppInfoExt;
                        app.name().to_string()
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| name.to_string());
                let cats = t
                    .get("categories")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|c| c.as_str()).collect::<Vec<_>>().join(", "))
                    .unwrap_or_default();
                let ltype = t.get("launch_type").and_then(|v| v.as_str()).unwrap_or("cli").to_ascii_uppercase();
                let desc = t.get("description").and_then(|v| v.as_str()).unwrap_or("");
                let subtitle = if cats.is_empty() {
                    format!("[{ltype}] {desc}")
                } else {
                    format!("[{ltype}] {cats} — {desc}")
                };
                Some(Candidate {
                    id: format!("sec:{name}"),
                    title: display_name.clone(),
                    subtitle,
                    keywords: format!("sec {display_name} {name} {cats} {desc}"),
                    target: Target::SecurityTool(name.to_string(), desktop_id),
                })
            })
            .collect())
    }
}

pub struct Help;
impl Provider for Help {
    fn id(&self) -> &str {
        "help"
    }
    fn discover(&mut self, ctx: &SearchContext<'_>) -> Result<Vec<Candidate>> {
        let q = ctx.query.trim();
        let lower = q.to_ascii_lowercase();
        let filter = if lower == "?" || lower == "help" {
            ""
        } else if let Some(rest) = lower.strip_prefix("? ") {
            rest.trim()
        } else if let Some(rest) = lower.strip_prefix("help ") {
            rest.trim()
        } else {
            return Ok(vec![]);
        };
        const COMMANDS: &[(&str, &str, &str, &str)] = &[
            ("sec ", "sec <tool>", "Launch curated security tools (CLI & GUI)", "security pentest tools"),
            ("win ", "win [query]", "Switch to an open window", "window focus hyprland"),
            ("cb ", "cb [query]", "Search clipboard history", "clipboard copy paste"),
            ("pw ", "pw [query]", "Search saved passwords", "passwords vault"),
            ("cal ", "cal [query]", "View agenda or search OmaCal events", "calendar omacal meeting"),
            ("mail ", "mail [query|email]", "Compose email or jump to unread Sealwax folders", "email sealwax inbox"),
            (
                "revshell 10.10.14.1 4444",
                "revshell [ip] [port]",
                "Reverse shell one-liners (Bash, Python, nc, socat, PHP, PS)",
                "rev payload shell",
            ),
            ("tty", "tty", "Interactive TTY shell upgrade commands", "pty stabilize payload"),
            ("xfer 8000", "xfer [port]", "File transfer one-liners (HTTP, curl, wget, nc)", "transfer payload"),
            ("sqli", "sqli", "Quick SQL injection test probes", "sql payload"),
            ("xss", "xss", "Quick XSS test probes", "payload"),
            ("b64 ", "b64 <text>", "Base64 encode", "codec encode"),
            ("b64d ", "b64d <base64>", "Base64 decode", "codec decode"),
            ("url ", "url <text>", "URL encode", "codec encode"),
            ("urld ", "urld <encoded>", "URL decode", "codec decode"),
            ("hex ", "hex <text>", "Hex encode", "codec encode"),
            ("hexd ", "hexd <hex>", "Hex decode", "codec decode"),
            ("jwt ", "jwt <token>", "Decode JWT header, payload & expiry", "codec token"),
            ("hash ", "hash <text>", "Hash text (MD5, SHA-1, SHA-256, SHA-512, NTLM)", "codec digest"),
            ("cidr ", "cidr <ip/prefix>", "CIDR subnet calculator", "codec network ip"),
        ];
        Ok(COMMANDS
            .iter()
            .enumerate()
            .filter(|(_, (_, title, subtitle, keywords))| {
                filter.is_empty()
                    || title.to_ascii_lowercase().contains(filter)
                    || subtitle.to_ascii_lowercase().contains(filter)
                    || keywords.to_ascii_lowercase().contains(filter)
            })
            .map(|(i, (prefix, title, subtitle, keywords))| Candidate {
                id: format!("help:{i}"),
                title: (*title).into(),
                subtitle: (*subtitle).into(),
                keywords: format!("? help {title} {subtitle} {keywords}"),
                target: Target::FillQuery((*prefix).into()),
            })
            .collect())
    }
}

pub struct Calendar;

fn omacal_bin() -> String {
    if let Some(home) = std::env::var_os("HOME") {
        let local = std::path::PathBuf::from(home).join(".local/bin/omacal");
        if local.is_file() {
            return local.display().to_string();
        }
    }
    "omacal".to_string()
}

fn valid_http_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && url.len() <= 2048
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn valid_mail_folder(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_email_addr(addr: &str) -> bool {
    let Some((local, domain)) = addr.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && domain.contains('.')
        && !domain.contains('@')
        && addr.len() <= 254
        && addr.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-@".contains(&b))
}

fn extract_meeting_url(event: &serde_json::Value) -> Option<String> {
    for key in ["meeting_url", "meetingUrl", "conference_url", "conferenceUrl", "hangoutLink", "url", "location"] {
        if let Some(s) = event.get(key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if valid_http_url(trimmed) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_omacal_events(raw: &[u8]) -> Vec<serde_json::Value> {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(raw) else {
        return vec![];
    };
    if val.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        return vec![];
    }
    if let Some(arr) = val.as_array() {
        return arr.clone();
    }
    for key in ["events", "agenda", "results", "items"] {
        if let Some(arr) = val.get(key).and_then(|v| v.as_array()) {
            return arr.clone();
        }
        if let Some(arr) = val.get("data").and_then(|d| d.get(key)).and_then(|v| v.as_array()) {
            return arr.clone();
        }
    }
    if let Some(arr) = val.get("data").and_then(|v| v.as_array()) {
        return arr.clone();
    }
    vec![]
}

impl Provider for Calendar {
    fn id(&self) -> &str {
        "calendar"
    }
    fn discover(&mut self, ctx: &SearchContext<'_>) -> Result<Vec<Candidate>> {
        let q = ctx.query.trim();
        let lower = q.to_ascii_lowercase();
        let term = if lower == "cal" {
            ""
        } else if let Some(rest) = lower.strip_prefix("cal ") {
            q[q.len() - rest.len()..].trim()
        } else {
            return Ok(vec![]);
        };
        let mut out = Vec::new();
        let mut cmd = std::process::Command::new(omacal_bin());
        if term.is_empty() {
            cmd.args(["agenda", "--json"]);
        } else {
            cmd.args(["search", term, "--json"]);
        }
        if let Ok(raw) = crate::process::capture_cancel(
            cmd,
            vec![],
            std::time::Duration::from_millis(1500),
            256 * 1024,
            ctx.cancelled,
        ) {
            for (i, ev) in parse_omacal_events(&raw).into_iter().take(12).enumerate() {
                let title = ev
                    .get("title")
                    .or_else(|| ev.get("summary"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Untitled event");
                let start = ev
                    .get("start")
                    .or_else(|| ev.get("start_time"))
                    .or_else(|| ev.get("startTime"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let cal_name = ev
                    .get("calendar")
                    .or_else(|| ev.get("calendar_name"))
                    .or_else(|| ev.get("calendarName"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let meeting = extract_meeting_url(&ev);
                let mut parts = Vec::new();
                if !start.is_empty() {
                    parts.push(start.to_string());
                }
                if !cal_name.is_empty() {
                    parts.push(cal_name.to_string());
                }
                if meeting.is_some() {
                    parts.push("Join meeting".to_string());
                }
                let subtitle = if parts.is_empty() { "OmaCal event".into() } else { parts.join(" · ") };
                let id = ev.get("id").and_then(|v| v.as_str()).map(|s| format!("cal:{s}")).unwrap_or_else(|| format!("cal:{i}"));
                out.push(Candidate {
                    id,
                    title: title.to_string(),
                    subtitle,
                    keywords: format!("cal omacal {title}"),
                    target: Target::Calendar(meeting),
                });
            }
        }
        out.push(Candidate {
            id: "cal:open".into(),
            title: "Open OmaCal".into(),
            subtitle: if term.is_empty() {
                "Launch OmaCal calendar".into()
            } else {
                format!("Open OmaCal (searched \"{term}\")")
            },
            keywords: "cal omacal calendar".into(),
            target: Target::Calendar(None),
        });
        Ok(out)
    }
}

pub struct Mail;

fn sealwax_unread_path() -> Option<std::path::PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let base = std::path::PathBuf::from(runtime);
    let native = base.join("sealwax/unread.json");
    if native.is_file() {
        return Some(native);
    }
    let flatpak = base.join("app/io.github.pixdevsapps.Sealwax/unread.json");
    if flatpak.is_file() {
        return Some(flatpak);
    }
    None
}

fn parse_sealwax_unread(raw: &str) -> Vec<(String, String, u64)> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return vec![];
    };
    if val.get("version").and_then(|v| v.as_u64()) != Some(1) {
        return vec![];
    }
    let mut out = Vec::new();
    let Some(accounts) = val.get("accounts").and_then(|v| v.as_array()) else {
        return out;
    };
    for acc in accounts {
        let acc_name = acc.get("name").and_then(|v| v.as_str()).unwrap_or("Account");
        let Some(folders) = acc.get("folders").and_then(|v| v.as_array()) else {
            continue;
        };
        for f in folders {
            let unread = f.get("unread").and_then(|v| v.as_u64()).unwrap_or(0);
            if unread == 0 {
                continue;
            }
            let key = f.get("key").and_then(|v| v.as_str()).unwrap_or("");
            if !valid_mail_folder(key) {
                continue;
            }
            let name = f.get("name").and_then(|v| v.as_str()).unwrap_or("Inbox");
            let parent = f.get("parent").and_then(|v| v.as_str()).unwrap_or("");
            let label = if parent.is_empty() {
                format!("{acc_name} · {name}")
            } else {
                format!("{acc_name} · {parent}/{name}")
            };
            out.push((key.to_string(), label, unread));
        }
    }
    out
}

impl Provider for Mail {
    fn id(&self) -> &str {
        "mail"
    }
    fn discover(&mut self, ctx: &SearchContext<'_>) -> Result<Vec<Candidate>> {
        let q = ctx.query.trim();
        let lower = q.to_ascii_lowercase();
        let term = if lower == "mail" {
            ""
        } else if let Some(rest) = lower.strip_prefix("mail ") {
            q[q.len() - rest.len()..].trim()
        } else {
            return Ok(vec![]);
        };
        let filter = term.to_ascii_lowercase();
        let mut out = Vec::new();
        if valid_email_addr(term) {
            out.push(Candidate {
                id: format!("mail:compose:{term}"),
                title: format!("Compose to {term}"),
                subtitle: "New email in Sealwax".into(),
                keywords: format!("mail sealwax compose {term}"),
                target: Target::Mail(MailAction::Compose(Some(term.to_string()))),
            });
        }
        if let Some(path) = sealwax_unread_path()
            && let Ok(raw) = std::fs::read_to_string(path)
        {
            for (key, label, unread) in parse_sealwax_unread(&raw) {
                if filter.is_empty() || label.to_ascii_lowercase().contains(&filter) {
                    out.push(Candidate {
                        id: format!("mail:folder:{key}"),
                        title: label,
                        subtitle: if unread == 1 {
                            "1 unread message · Sealwax".into()
                        } else {
                            format!("{unread} unread messages · Sealwax")
                        },
                        keywords: "mail sealwax unread folder".into(),
                        target: Target::Mail(MailAction::Folder(key)),
                    });
                }
            }
        }
        out.push(Candidate {
            id: "mail:compose".into(),
            title: "Compose new email".into(),
            subtitle: "Open Sealwax composer".into(),
            keywords: "mail sealwax compose new".into(),
            target: Target::Mail(MailAction::Compose(None)),
        });
        out.push(Candidate {
            id: "mail:all-inboxes".into(),
            title: "Open All Inboxes".into(),
            subtitle: "Open Sealwax".into(),
            keywords: "mail sealwax inbox".into(),
            target: Target::Mail(MailAction::Folder("all-inboxes".into())),
        });
        Ok(out)
    }
}

pub fn actions(target: &Target) -> Vec<ContextAction> {
    let entries: &[(&str, &str)] = match target {
        Target::File(_) => &[("open", "Open"), ("reveal", "Reveal in Files"), ("copy-path", "Copy path")],
        Target::App(_) => &[("open", "Open")],
        Target::Omarchy(_) => &[("execute", "Execute"), ("details", "View details")],
        Target::Service(_) => &[("details", "View status")],
        Target::Window(_) => &[("focus", "Focus window")],
        Target::SecurityTool(_, _) => &[("launch", "Launch tool")],
        Target::Calendar(Some(_)) => &[("open", "Join meeting")],
        Target::Calendar(None) => &[("open", "Open OmaCal")],
        Target::Mail(MailAction::Compose(_)) => &[("open", "Compose")],
        Target::Mail(_) => &[("open", "Open in Sealwax")],
        Target::FillQuery(_) => &[("fill", "Use command")],
        Target::Plugin(_, _, _) => &[("open", "Open")],
        _ => &[],
    };
    entries.iter().map(|(id, title)| ContextAction { id: (*id).into(), title: (*title).into() }).collect()
}
/// Resolve an explicit request into an effect; discovery itself cannot execute it.
/// The host performs GTK/clipboard effects on the main thread.
pub fn resolve(paths: &Paths, target: &Target, action: &str) -> Result<Effect> {
    match target {
        Target::File(path) => {
            if !crate::config::allowed(&paths.load()?, path) {
                bail!("Source permission revoked");
            }
            match action {
                "open" => Ok(Effect::OpenFile(path.clone(), false)),
                "reveal" => Ok(Effect::OpenFile(path.clone(), true)),
                "copy-path" => Ok(Effect::Copy(path.display().to_string())),
                _ => bail!("Unsupported file action"),
            }
        }
        Target::App(id) => {
            let app = gio_unix::DesktopAppInfo::new(id).ok_or_else(|| anyhow::anyhow!("Application unavailable"))?;
            if action == "open" {
                return Ok(Effect::LaunchApp(id.clone(), None));
            }
            let desktop = action.strip_prefix("desktop:").ok_or_else(|| anyhow::anyhow!("Unsupported app action"))?;
            if !app.list_actions().iter().any(|a| a == desktop) {
                bail!("Desktop action unavailable");
            }
            Ok(Effect::LaunchApp(id.clone(), Some(desktop.into())))
        }
        Target::Omarchy(id) if action == "execute" => {
            let entry = crate::omarchy::Omarchy::resolve(id)?;
            Ok(match entry.argv {
                Some(args) => Effect::Command(args, entry.confirm),
                None => Effect::Command(vec!["omarchy".into(), "menu".into(), "summon".into(), entry.menu], false),
            })
        }
        Target::Window(addr) if action == "focus" || action == "execute" => {
            if !valid_window_addr(addr) {
                bail!("Invalid window address");
            }
            Ok(Effect::Command(
                vec!["hyprctl".into(), "dispatch".into(), format!("hl.dsp.focus({{ window = \"address:{addr}\" }})")],
                false,
            ))
        }
        Target::SecurityTool(name, _) if action == "launch" || action == "execute" => {
            if !valid_sec_tool_name(name) {
                bail!("Invalid security tool name");
            }
            Ok(Effect::Command(vec!["/usr/local/lib/nyx/nyx-sec-launch".into(), name.clone()], false))
        }
        Target::Calendar(Some(url)) if action == "open" || action == "execute" => {
            if !valid_http_url(url) {
                bail!("Invalid meeting URL");
            }
            Ok(Effect::Command(vec!["xdg-open".into(), url.clone()], false))
        }
        Target::Calendar(None) if action == "open" || action == "execute" => {
            Ok(Effect::Command(vec![omacal_bin()], false))
        }
        Target::Mail(MailAction::Open) if action == "open" || action == "execute" => {
            Ok(Effect::Command(vec!["sealwax".into()], false))
        }
        Target::Mail(MailAction::Compose(None)) if action == "open" || action == "execute" => {
            Ok(Effect::Command(vec!["sealwax".into(), "--compose".into()], false))
        }
        Target::Mail(MailAction::Compose(Some(addr))) if action == "open" || action == "execute" => {
            if !valid_email_addr(addr) {
                bail!("Invalid email address");
            }
            Ok(Effect::Command(vec!["sealwax".into(), format!("mailto:{addr}")], false))
        }
        Target::Mail(MailAction::Folder(key)) if action == "open" || action == "execute" => {
            if !valid_mail_folder(key) {
                bail!("Invalid mail folder key");
            }
            Ok(Effect::Command(vec!["sealwax".into(), "--folder".into(), key.clone()], false))
        }
        Target::Plugin(id, result_id, _) if action.starts_with("context:") => {
            Ok(Effect::Plugin(plugins::contextual_activate(paths, id, result_id, &action[8..])?))
        }
        _ => bail!("Unsupported provider action"),
    }
}
pub struct Extensions;
impl Provider for Extensions {
    fn id(&self) -> &str {
        "plugins"
    }
    fn discover(&mut self, ctx: &SearchContext<'_>) -> Result<Vec<Candidate>> {
        let mut hits = plugins::search_cancel(ctx.paths, ctx.query, ctx.cancelled);
        // Explicit aliases retain the query used to find a plugin result, never its action token.
        // Resolve fresh results from that plugin so expiry and permissions remain effective.
        for (target, alias) in &ctx.config.aliases {
            if alias.to_lowercase() != ctx.query.trim().to_lowercase() {
                continue;
            }
            let Some(rest) = target.strip_prefix("plugin:") else {
                continue;
            };
            let Some((id, hit_id)) = rest.split_once(':') else {
                continue;
            };
            let Some(query) = ctx.config.alias_queries.get(target) else {
                continue;
            };
            if (ctx.cancelled)() {
                break;
            }
            for hit in plugins::search_one(ctx.paths, id, query, ctx.cancelled) {
                if hit.id == hit_id && !hits.iter().any(|(plugin, hit)| plugin == id && hit.id == hit_id) {
                    hits.push((id.into(), hit));
                }
            }
        }
        Ok(hits
            .into_iter()
            .map(|(id, hit)| Candidate {
                id: format!("plugin:{id}:{}", hit.id),
                title: hit.title,
                subtitle: hit.subtitle,
                keywords: String::new(),
                target: Target::Plugin(id, hit.id, hit.action),
            })
            .collect())
    }
}

/// Actions Nyx apps offer through Nyx AI Core's shared registry, the same ones the
/// Assistant uses. Only actions that need no arguments are offered here; AI Core and
/// the owning app check every call, and actions that ask first wait for a second Enter.
#[derive(Default)]
pub struct SharedActions {
    cached: Option<(std::time::Instant, Vec<nyx_ai_client::proto::ActionInfo>)>,
}
impl SharedActions {
    fn list(&mut self, cancelled: &dyn Fn() -> bool) -> Result<&[nyx_ai_client::proto::ActionInfo]> {
        if self.cached.as_ref().is_none_or(|(at, _)| at.elapsed() > std::time::Duration::from_secs(30)) {
            let core = crate::aicore::Core::new()?;
            let actions = if core.available() { core.actions(cancelled)? } else { Vec::new() };
            self.cached = Some((std::time::Instant::now(), actions));
        }
        Ok(&self.cached.as_ref().unwrap().1)
    }
}
/// An action's first sentence, as a title.
pub fn action_title(description: &str, id: &str) -> String {
    let first = description.split(['.', ';', '(']).next().unwrap_or("").trim();
    if first.is_empty() { id.to_string() } else { first.chars().take(70).collect() }
}
/// Whether an action can run from a search result: available, and no required arguments.
pub fn runnable(action: &nyx_ai_client::proto::ActionInfo) -> bool {
    action.available
        && action.owner != "nyx-glimpse"
        && action.spec.input_schema.get("required").and_then(|r| r.as_array()).is_none_or(|r| r.is_empty())
}
impl Provider for SharedActions {
    fn id(&self) -> &str {
        "actions"
    }
    fn discover(&mut self, ctx: &SearchContext<'_>) -> Result<Vec<Candidate>> {
        if ctx.query.trim().chars().count() < 2 {
            return Ok(vec![]);
        }
        Ok(self
            .list(ctx.cancelled)?
            .iter()
            .filter(|a| runnable(a))
            .map(|a| {
                let app = a.spec.id.split('.').next().unwrap_or("");
                Candidate {
                    id: format!("action:{}", a.spec.id),
                    title: action_title(&a.spec.description, &a.spec.id),
                    subtitle: format!("{} action", capitalized(app)),
                    keywords: format!("{} {} {}", app, a.spec.id.replace(['.', '_'], " "), a.spec.description),
                    target: Target::Shared(a.spec.id.clone()),
                }
            })
            .collect())
    }
}
fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}
/// What running a shared action gave, as one line for the status bar.
pub fn summary(value: &serde_json::Value) -> String {
    let text = match value {
        serde_json::Value::Null => return String::new(),
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(o) if o.len() == 1 && o.values().next().is_some_and(|v| v.is_string()) => {
            o.values().next().and_then(|v| v.as_str()).unwrap_or_default().to_string()
        }
        other => other.to_string(),
    };
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > 160 { format!("{}…", line.chars().take(159).collect::<String>()) } else { line }
}

#[cfg(test)]
mod shared_tests {
    use super::*;

    fn action(id: &str, owner: &str, schema: serde_json::Value) -> nyx_ai_client::proto::ActionInfo {
        serde_json::from_value(serde_json::json!({"id": id, "description": "What Theater is playing: title, position. More.",
            "input_schema": schema, "owner": owner, "source": "dbus", "available": true}))
        .unwrap()
    }

    #[test]
    fn only_actions_without_arguments_run_from_a_result() {
        assert!(runnable(&action(
            "theater.now_playing",
            "io.github.design_nexus.nyx.Theater",
            serde_json::json!({"type": "object"})
        )));
        assert!(!runnable(&action("theater.play", "x", serde_json::json!({"type": "object", "required": ["id"]}))));
        assert!(!runnable(&action("glimpse.search", "nyx-glimpse", serde_json::json!({"type": "object"}))));
        assert_eq!(
            action_title("What Theater is playing: title, position. More.", "t.n"),
            "What Theater is playing: title, position"
        );
        assert_eq!(summary(&serde_json::json!({"text": "Paused at\n12:04"})), "Paused at 12:04");
        assert_eq!(summary(&serde_json::Value::Null), "");
    }

    #[test]
    fn window_and_security_tool_validation_and_resolve() {
        let paths = Paths::discover();
        assert!(valid_window_addr("0x55a1b2c3"));
        assert!(!valid_window_addr("55a1b2c3"));
        assert!(!valid_window_addr("0x;rm -rf /"));
        match resolve(&paths, &Target::Window("0x55a1b2c3".into()), "focus").unwrap() {
            Effect::Command(argv, false) => {
                assert_eq!(argv, vec!["hyprctl", "dispatch", "hl.dsp.focus({ window = \"address:0x55a1b2c3\" })"]);
            }
            other => panic!("unexpected effect: {other:?}"),
        }
        assert!(resolve(&paths, &Target::Window("bad".into()), "focus").is_err());

        assert!(valid_sec_tool_name("caido-desktop"));
        assert!(valid_sec_tool_name("nmap"));
        assert!(!valid_sec_tool_name(""));
        assert!(!valid_sec_tool_name("nmap;id"));
        match resolve(&paths, &Target::SecurityTool("nuclei".into(), None), "launch").unwrap() {
            Effect::Command(argv, false) => {
                assert_eq!(argv, vec!["/usr/local/lib/nyx/nyx-sec-launch", "nuclei"]);
            }
            other => panic!("unexpected effect: {other:?}"),
        }
        assert!(resolve(&paths, &Target::SecurityTool("bad/name".into(), None), "launch").is_err());
    }

    #[test]
    fn help_lists_and_filters_commands() {
        let paths = Paths::discover();
        let config = Config::default();
        let never = || false;
        let all_q = Help.discover(&SearchContext { paths: &paths, config: &config, query: "?", cancelled: &never }).unwrap();
        assert_eq!(all_q.len(), 20);
        let all_help =
            Help.discover(&SearchContext { paths: &paths, config: &config, query: "help", cancelled: &never }).unwrap();
        assert_eq!(all_help.len(), 20);
        let filtered =
            Help.discover(&SearchContext { paths: &paths, config: &config, query: "? cidr", cancelled: &never }).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].title, "cidr <ip/prefix>");
        let none =
            Help.discover(&SearchContext { paths: &paths, config: &config, query: "firefox", cancelled: &never }).unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn calendar_and_mail_validation_and_parsing() {
        let paths = Paths::discover();
        match resolve(&paths, &Target::Calendar(Some("https://meet.example.com/abc".into())), "open").unwrap() {
            Effect::Command(argv, false) => assert_eq!(argv, vec!["xdg-open", "https://meet.example.com/abc"]),
            other => panic!("unexpected effect: {other:?}"),
        }
        assert!(resolve(&paths, &Target::Calendar(Some("javascript:alert(1)".into())), "open").is_err());

        match resolve(&paths, &Target::Mail(MailAction::Compose(Some("alice@example.com".into()))), "open").unwrap() {
            Effect::Command(argv, false) => assert_eq!(argv, vec!["sealwax", "mailto:alice@example.com"]),
            other => panic!("unexpected effect: {other:?}"),
        }
        assert!(resolve(&paths, &Target::Mail(MailAction::Compose(Some("bad addr".into()))), "open").is_err());
        match resolve(&paths, &Target::Mail(MailAction::Folder("folder-42".into())), "open").unwrap() {
            Effect::Command(argv, false) => assert_eq!(argv, vec!["sealwax", "--folder", "folder-42"]),
            other => panic!("unexpected effect: {other:?}"),
        }
        assert!(resolve(&paths, &Target::Mail(MailAction::Folder("../etc".into())), "open").is_err());

        let sample = r#"{"version":1,"pid":42,"unread":5,"accounts":[{"name":"Work","unread":5,"folders":[{"key":"folder-3","name":"Inbox","parent":"","unread":3},{"key":"folder-9","name":"Alerts","parent":"Inbox","unread":2},{"key":"folder-0","name":"Empty","parent":"","unread":0}]}]}"#;
        let parsed = parse_sealwax_unread(sample);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], ("folder-3".into(), "Work · Inbox".into(), 3));
        assert_eq!(parsed[1], ("folder-9".into(), "Work · Inbox/Alerts".into(), 2));
    }
}
