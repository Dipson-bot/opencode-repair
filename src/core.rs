//! Everything that reads or changes OpenCode's data. No UI code here.

use crate::extra;
use chrono::{Local, TimeZone};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

pub type Res<T> = Result<T, String>;

pub fn e(err: impl std::fmt::Display) -> String {
    err.to_string()
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// OpenCode uses the XDG folders on every system, Windows and macOS included.
#[derive(Clone)]
pub struct Paths {
    pub data: PathBuf,
    pub config: PathBuf,
    pub state: PathBuf,
    pub cache: PathBuf,
    /// The desktop app's own settings.
    pub desktop: PathBuf,
    pub temp: PathBuf,
    /// Backups and saved chats go here.
    pub output: PathBuf,
}

impl Paths {
    pub fn detect() -> Self {
        let home = std::env::home_dir().unwrap_or_default();
        let xdg = |var, rest: &str| env_dir(var).unwrap_or_else(|| home.join(rest)).join("opencode");
        Paths {
            data: xdg("XDG_DATA_HOME", ".local/share"),
            config: xdg("XDG_CONFIG_HOME", ".config"),
            state: xdg("XDG_STATE_HOME", ".local/state"),
            cache: xdg("XDG_CACHE_HOME", ".cache"),
            desktop: if cfg!(windows) {
                env_dir("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming"))
            } else if cfg!(target_os = "macos") {
                home.join("Library/Application Support")
            } else {
                env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"))
            }
            .join("ai.opencode.desktop"),
            temp: std::env::temp_dir(),
            output: env_dir("OPENCODE_REPAIR_OUTPUT").unwrap_or_else(|| home.join("OpenCode Repair")),
        }
    }
    /// OPENCODE_DB is OpenCode's own setting for another file name or place.
    pub fn db(&self) -> PathBuf {
        self.data.join(env_dir("OPENCODE_DB").unwrap_or_else(|| "opencode.db".into()))
    }
    fn service_config(&self) -> PathBuf {
        self.config.join("service.json")
    }
    fn service_state(&self) -> PathBuf {
        self.state.join("service.json")
    }
}

pub fn open_ro(p: &Paths) -> Res<Connection> {
    if !p.db().is_file() {
        return Err(format!("OpenCode's chat database was not found at {}", p.db().display()));
    }
    let c = Connection::open_with_flags(p.db(), OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(e)?;
    c.busy_timeout(Duration::from_secs(5)).map_err(e)?;
    Ok(c)
}

pub fn has_table(c: &Connection, name: &str) -> bool {
    c.query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?", [name], |_| Ok(())).is_ok()
}

/// OpenCode 1 keeps chats in `session`, OpenCode 2 in `session_v2`; an upgraded install has both.
fn session_tables(c: &Connection) -> Vec<&'static str> {
    ["session_v2", "session"].into_iter().filter(|t| has_table(c, t)).collect()
}

pub fn stamp() -> String {
    Local::now().format("%Y%m%d-%H%M%S-%3f").to_string()
}

pub fn fmt_time(ms: i64) -> String {
    match Local.timestamp_millis_opt(ms).single() {
        Some(t) if ms > 0 => t.format("%Y-%m-%d %H:%M").to_string(),
        _ => "-".into(),
    }
}

// ---------------------------------------------------------------- chats

#[derive(Clone, Debug)]
pub struct Chat {
    pub id: String,
    pub title: String,
    pub directory: String,
    pub model: String,
    pub created: i64,
    pub updated: i64,
    pub subagent: bool,
    pub archived: bool,
}

pub fn chats(c: &Connection) -> Res<Vec<Chat>> {
    let mut out: Vec<Chat> = vec![];
    for table in session_tables(c) {
        let mut q = c
            .prepare(&format!("SELECT id,title,directory,model,time_created,time_updated,parent_id,time_archived FROM {table}"))
            .map_err(e)?;
        let rows = q
            .query_map([], |r| {
                let model: Option<String> = r.get(3)?;
                let model = model.unwrap_or_default();
                let label = match serde_json::from_str::<Value>(&model) {
                    Ok(v) if v.is_object() => format!("{}/{}", s(&v["providerID"]), s(&v["id"])),
                    _ => model,
                };
                Ok(Chat {
                    id: r.get(0)?,
                    title: r.get::<_, Option<String>>(1)?.filter(|t| !t.is_empty()).unwrap_or_else(|| "(no title)".into()),
                    directory: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    model: label,
                    created: r.get(4)?,
                    updated: r.get(5)?,
                    subagent: r.get::<_, Option<String>>(6)?.is_some(),
                    archived: r.get::<_, Option<i64>>(7)?.is_some(),
                })
            })
            .map_err(e)?;
        for chat in rows {
            let chat = chat.map_err(e)?;
            if !out.iter().any(|o| o.id == chat.id) {
                out.push(chat);
            }
        }
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.updated));
    Ok(out)
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("?")
}

// ---------------------------------------------------------------- repair

#[derive(Clone, Debug)]
pub struct MissingFolder {
    pub directory: String,
    pub titles: Vec<String>,
    pub candidates: Vec<PathBuf>,
    /// The whole drive is absent, so the folder is probably unplugged rather than moved.
    pub drive_missing: bool,
}

pub fn missing_folders(c: &Connection) -> Res<Vec<MissingFolder>> {
    let mut dirs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // Both tables can disagree about a chat's folder, so look at every row, not the merged list.
    for table in session_tables(c) {
        let mut q = c.prepare(&format!("SELECT DISTINCT directory, id, title FROM {table}")).map_err(e)?;
        let rows = q
            .query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(2)?)))
            .map_err(e)?;
        for row in rows {
            let (dir, title) = row.map_err(e)?;
            let Some(dir) = dir.filter(|d| !d.is_empty()) else { continue };
            if Path::new(&dir).is_dir() {
                continue;
            }
            let title = title.unwrap_or_else(|| "(no title)".into());
            let list = dirs.entry(dir).or_default();
            if !list.contains(&title) {
                list.push(title);
            }
        }
    }
    Ok(dirs
        .into_iter()
        .map(|(directory, titles)| MissingFolder {
            candidates: candidates(&directory),
            drive_missing: Path::new(&directory).ancestors().last().is_some_and(|root| !root.exists()),
            directory,
            titles,
        })
        .collect())
}

/// Existing sibling folders that look like the renamed one, best match first.
fn candidates(missing: &str) -> Vec<PathBuf> {
    let missing = Path::new(missing);
    let (Some(parent), Some(base)) = (missing.parent(), missing.file_name()) else { return vec![] };
    let base = base.to_string_lossy().to_lowercase();
    let stem = base.split(" - ").next().unwrap_or("").split(" (").next().unwrap_or("").to_string();
    let Ok(entries) = fs::read_dir(parent) else { return vec![] };
    let mut found: Vec<(bool, PathBuf)> = entries
        .flatten()
        .filter(|d| d.path().is_dir())
        .filter_map(|d| {
            let name = d.file_name().to_string_lossy().to_lowercase();
            let exact = name == base;
            (exact || (!stem.is_empty() && name.starts_with(&stem))).then(|| (!exact, d.path()))
        })
        .collect();
    found.sort();
    // Going through components() gives one kind of slash; the database uses / on Windows too.
    found.into_iter().map(|(_, p)| p.components().collect()).collect()
}

/// Points every chat of `old` at `new`. A backup is made first; the change is all or nothing.
pub fn repoint(p: &Paths, old: &str, new: &Path) -> Res<String> {
    if !new.is_dir() {
        return Err(format!("That folder does not exist: {}", new.display()));
    }
    let backup = p.output.join("backups").join(format!("before-repair-{}.db", stamp()));
    copy_db(p, &backup)?;

    let dir = db_dir(new);
    let path = db_path(&dir);
    let mut c = Connection::open(p.db()).map_err(e)?;
    c.busy_timeout(Duration::from_secs(10)).map_err(e)?;
    let tx = c.transaction().map_err(e)?;
    // OpenCode 2 lists a chat only when both its project and its path inside the project are right.
    let place = extra::place(&tx, new);
    if let (Some(place), true) = (&place, has_table(&tx, "session_v2")) {
        extra::ensure_project(&tx, place)?;
    }
    let mut ids = std::collections::BTreeSet::new();
    for table in session_tables(&tx) {
        let mut q = tx.prepare(&format!("SELECT id FROM {table} WHERE directory=?")).map_err(e)?;
        for id in q.query_map([old], |r| r.get::<_, String>(0)).map_err(e)? {
            ids.insert(id.map_err(e)?);
        }
        // Unknown repository: keep the project. A moved repository keeps its id, and OpenCode works it out again.
        let (project, path) = match &place {
            Some(p) if table == "session_v2" => (Some(p.project.as_str()), p.path.as_str()),
            _ if table == "session_v2" => (None, ""),
            _ => (None, path.as_str()),
        };
        tx.execute(
            &format!("UPDATE {table} SET directory=?1, path=?2, project_id=coalesce(?3, project_id) WHERE directory=?4"),
            params![dir, path, project, old],
        )
        .map_err(e)?;
    }
    tx.commit().map_err(e)?;
    Ok(format!("Reconnected {} to {dir}. Safety copy: {}", count(ids.len(), "chat"), backup.display()))
}

/// OpenCode stores forward slashes on Windows too: "C:/Users/me/proj".
pub fn db_dir(p: &Path) -> String {
    let t = p.to_string_lossy();
    let t = if cfg!(windows) { t.replace('\\', "/") } else { t.into_owned() };
    let trimmed = t.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.ends_with(':') { t } else { trimmed.to_string() }
}

/// ...and the same path without drive and leading slash: "Users/me/proj".
fn db_path(dir: &str) -> String {
    let b = dir.as_bytes();
    let rest = if cfg!(windows) && b.len() > 1 && b[1] == b':' { &dir[2..] } else { dir };
    rest.trim_start_matches('/').to_string()
}

// ---------------------------------------------------------------- backup

/// "1 chat", "12 chats".
pub fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// Backups hold logins, so on shared systems only the owner may read them.
pub fn private_dir(dir: &Path) -> Res<()> {
    fs::create_dir_all(dir).map_err(e)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(e)?;
    }
    Ok(())
}

/// Consistent copy of the live database, including changes not yet flushed to the main file.
pub fn copy_db(p: &Paths, dest: &Path) -> Res<()> {
    private_dir(dest.parent().unwrap())?;
    let src = open_ro(p)?;
    src.backup("main", dest, None::<fn(rusqlite::backup::Progress)>).map_err(e)?;
    // One self-contained file: otherwise every later look at the copy leaves -wal and -shm files beside it.
    // OpenCode turns its own mode back on when it opens a restored copy.
    Connection::open(dest).and_then(|c| c.pragma_update(None, "journal_mode", "DELETE")).map_err(e)
}

pub fn backup(p: &Paths) -> Res<PathBuf> {
    let dest = p.output.join("backups").join(format!("opencode-backup-{}", stamp()));
    private_dir(&p.output.join("backups"))?;
    copy_db(p, &dest.join("opencode.db"))?;
    for (dir, name) in [
        (&p.data, "auth.json"),
        (&p.config, "opencode.jsonc"),
        (&p.config, "opencode.json"),
        (&p.config, "service.json"),
        (&p.config, "AGENTS.md"),
    ] {
        if dir.join(name).is_file() {
            fs::copy(dir.join(name), dest.join(name)).map_err(e)?;
        }
    }
    Ok(dest)
}

// ---------------------------------------------------------------- export

const SUMMARY: &str = "## Summary of the earlier conversation";

fn quote(text: &str) -> String {
    text.replace('\n', "\n> ")
}

fn html(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// `full` includes the model's reasoning.
fn part_md(part: &Value, full: bool) -> String {
    let text = part["text"].as_str().unwrap_or("").trim();
    match part["type"].as_str().unwrap_or("") {
        "text" if part["ignored"] != true && !text.is_empty() => format!("\n\n{text}"),
        "reasoning" if full && !text.is_empty() => {
            let first: String = text.lines().next().unwrap_or("").chars().take(120).collect();
            format!("\n\n<details><summary>reasoning: {}</summary>\n\n> {}\n\n</details>", html(&first), quote(text))
        }
        "tool" => {
            let name = part["tool"].as_str().or(part["name"].as_str()).unwrap_or("?");
            let input: String = part["state"]["input"].to_string().chars().take(200).collect();
            format!("\n\n**[tool: {name} | {}]** `{}`", s(&part["state"]["status"]), input.replace('`', "'"))
        }
        "file" => format!("\n\n*[file: {}]*", part["filename"].as_str().unwrap_or("attachment")),
        _ => String::new(),
    }
}

fn heading(user: bool, provider: &Value, model: &Value) -> String {
    match (user, provider.as_str(), model.as_str()) {
        (true, ..) => "## You".into(),
        (_, Some(p), Some(m)) => format!("## Assistant  (`{p}/{m}`)"),
        _ => "## Assistant".into(),
    }
}

fn messages_v2(c: &Connection, id: &str, full: bool) -> Res<Vec<String>> {
    let mut out = vec![];
    let mut q = c.prepare("SELECT type, data FROM session_message WHERE session_id=? ORDER BY seq").map_err(e)?;
    let rows = q.query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(e)?;
    for row in rows {
        let (kind, data) = row.map_err(e)?;
        let Ok(d) = serde_json::from_str::<Value>(&data) else { continue };
        let mut body = String::new();
        match kind.as_str() {
            "user" => {
                let text = d["text"].as_str().unwrap_or("").trim();
                if !text.is_empty() {
                    body = format!("\n\n{text}");
                }
                for f in d["files"].as_array().into_iter().flatten() {
                    body += &format!("\n\n*[file: {}]*", f["name"].as_str().unwrap_or("attachment"));
                }
            }
            "assistant" => body = d["content"].as_array().into_iter().flatten().map(|x| part_md(x, full)).collect(),
            "compaction" => {
                if let Some(t) = d["summary"].as_str().filter(|t| !t.trim().is_empty()) {
                    out.push(format!("{SUMMARY}\n\n{}\n", t.trim()));
                }
            }
            _ => {}
        }
        if !body.is_empty() {
            out.push(heading(kind == "user", &d["model"]["providerID"], &d["model"]["id"]) + &body + "\n");
        }
    }
    Ok(out)
}

fn messages_v1(c: &Connection, id: &str, full: bool) -> Res<Vec<String>> {
    let mut parts: BTreeMap<String, String> = BTreeMap::new();
    let mut q = c.prepare("SELECT message_id, data FROM part WHERE session_id=? ORDER BY time_created, id").map_err(e)?;
    let rows = q.query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(e)?;
    for row in rows {
        let (msg, data) = row.map_err(e)?;
        if let Ok(d) = serde_json::from_str::<Value>(&data) {
            *parts.entry(msg).or_default() += &part_md(&d, full);
        }
    }
    let mut out = vec![];
    let mut q = c.prepare("SELECT id, data FROM message WHERE session_id=? ORDER BY time_created, id").map_err(e)?;
    let rows = q.query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(e)?;
    for row in rows {
        let (msg, data) = row.map_err(e)?;
        let d: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
        if let Some(body) = parts.get(&msg).filter(|b| !b.is_empty()) {
            out.push(heading(d["role"] == "user", &d["providerID"], &d["modelID"]) + body + "\n");
        }
    }
    Ok(out)
}

fn messages(p: &Paths, chat: &Chat, full: bool) -> Res<Vec<String>> {
    let c = open_ro(p)?;
    let mut msgs = if has_table(&c, "session_message") { messages_v2(&c, &chat.id, full)? } else { vec![] };
    if msgs.is_empty() && has_table(&c, "message") {
        msgs = messages_v1(&c, &chat.id, full)?;
    }
    if msgs.is_empty() { Err("That chat has no messages.".into()) } else { Ok(msgs) }
}

/// The chat as one message for another assistant: how it began, any summary, and as much of the end as fits.
pub fn handoff(p: &Paths, chat: &Chat, room: usize) -> Res<String> {
    let mut msgs = messages(p, chat, false)?;
    let mut size = 0;
    let fits = msgs.iter().rev().take_while(|m| { size += m.len(); size <= room }).count().max(1);
    let late = msgs.split_off(msgs.len() - fits);
    let mut text = format!(
        "Continue this conversation, which started in another coding assistant. Read it, look at the current files, and carry on where it stopped.\n\nProject folder: {}\nTitle: {}\n",
        chat.directory, chat.title
    );
    if let Some(first) = msgs.first() {
        let summary = msgs.iter().skip(1).rfind(|m| m.starts_with(SUMMARY));
        for m in [Some(first), summary].into_iter().flatten() {
            text += "\n";
            text.extend(m.chars().take(room / 4));
        }
        text += &format!("\n[{} left out here]\n", count(msgs.len(), "earlier message"));
    }
    for m in late {
        text += "\n";
        // Only a single huge message can be longer than the room; its end matters most.
        text.extend(m.chars().skip(m.chars().count().saturating_sub(room)));
    }
    Ok(text)
}

pub fn export(p: &Paths, chat: &Chat) -> Res<PathBuf> {
    let msgs = messages(p, chat, true)?;
    let text = format!(
        "# {}\n\n- Folder: `{}`\n- Model: `{}`\n- Created: {}  |  Updated: {}\n\n{}",
        chat.title,
        chat.directory,
        chat.model,
        fmt_time(chat.created),
        fmt_time(chat.updated),
        msgs.join("\n")
    );
    let dir = p.output.join("chats");
    private_dir(&dir)?;
    let clean: String = chat.title.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).take(60).collect();
    let tail: String = chat.id.chars().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect();
    let file = dir.join(format!("{}-{tail}.md", clean.trim_matches([' ', '.'])));
    fs::write(&file, text).map_err(e)?;
    Ok(file)
}

/// Chats whose messages contain the text, each with the words around it.
pub fn search(p: &Paths, find: &str) -> Res<HashMap<String, String>> {
    // One letter for one letter, so positions stay the same as in the original.
    let lower = |t: &str| t.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect::<String>();
    let find = lower(find.trim());
    let mut out = HashMap::new();
    if find.is_empty() {
        return Ok(out);
    }
    // The database can rule out most messages by one plain word; quotes and accents are stored in other ways.
    let word = find.split(|c: char| !c.is_ascii_alphanumeric()).max_by_key(|w| w.len()).unwrap_or("");
    let like = format!("%{word}%");
    let c = open_ro(p)?;
    for (table, sql) in [
        ("session_message", "SELECT session_id, data FROM session_message WHERE type IN ('user','assistant','compaction') AND data LIKE ? ORDER BY time_created DESC"),
        ("part", "SELECT session_id, data FROM part WHERE data LIKE ? ORDER BY time_created DESC"),
    ] {
        if !has_table(&c, table) {
            continue;
        }
        let mut q = c.prepare(sql).map_err(e)?;
        let mut rows = q.query([&like]).map_err(e)?;
        while let Some(r) = rows.next().map_err(e)? {
            let id: String = r.get(0).map_err(e)?;
            if out.contains_key(&id) {
                continue;
            }
            let Ok(d) = serde_json::from_str::<Value>(r.get_ref(1).map_err(e)?.as_str().map_err(e)?) else { continue };
            let inner = d["content"].as_array().into_iter().flatten().filter(|x| x["type"] == "text").map(|x| &x["text"]);
            let own = [&d["text"], &d["summary"]].into_iter().filter(|_| d["type"].is_null() || d["type"] == "text");
            for text in own.chain(inner).filter_map(Value::as_str) {
                let low = lower(text);
                if let Some(at) = low.find(&find) {
                    let at = low[..at].chars().count();
                    let near: String = text.chars().skip(at.saturating_sub(40)).take(200).collect();
                    out.insert(id, near.split_whitespace().collect::<Vec<_>>().join(" "));
                    break;
                }
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- free usage limit

#[derive(Clone, Debug, PartialEq)]
pub enum Limit {
    None,
    /// Until this time (ms), as reported by OpenCode's server.
    Until(i64),
    /// Limited, but the server did not say for how long.
    Unknown,
}

/// The newest free-limit error, unless OpenCode's own provider answered after it.
pub fn free_limit(c: &Connection, now: i64) -> Res<Limit> {
    // Waits last hours, not weeks; skipping older rows keeps this quick on big databases.
    let since = now - 7 * 86_400_000;
    let mut hit: Option<(i64, Option<i64>)> = None;
    let mut last_ok = 0;
    if has_table(c, "session_message") {
        hit = c
            .query_row(
                "SELECT time_updated, json_extract(data,'$.error.retryAfterMs') FROM session_message
                 WHERE time_updated>? AND json_extract(data,'$.error.type')='provider.free-limit'
                 ORDER BY time_updated DESC LIMIT 1",
                [since],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
    }
    if let Some((at, _)) = hit {
        last_ok = c
            .query_row(
                "SELECT coalesce(max(time_created),0) FROM session_message WHERE type='assistant' AND time_created>?
                 AND json_extract(data,'$.model.providerID')='opencode' AND json_extract(data,'$.error') IS NULL
                 AND json_array_length(data,'$.content')>0",
                [at],
                |r| r.get(0),
            )
            .map_err(e)?;
    }
    // OpenCode 1 only recorded the raw response.
    if hit.is_none() && has_table(c, "message") {
        hit = c
            .query_row(
                "SELECT time_updated, json_extract(data,'$.error.data.responseHeaders.\"retry-after\"') FROM message
                 WHERE time_updated>? AND json_extract(data,'$.error.data.responseBody') LIKE '%FreeUsageLimitError%'
                 ORDER BY time_updated DESC LIMIT 1",
                [since],
                |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.and_then(|t| t.parse::<i64>().ok()).map(|t| t * 1000))),
            )
            .ok();
    }
    Ok(match hit {
        Some((at, _)) if last_ok > at => Limit::None,
        Some((at, Some(wait))) if at + wait > now => Limit::Until(at + wait),
        // Without a stated wait, an old error says nothing about today.
        Some((at, None)) if now - at < 24 * 3_600_000 => Limit::Unknown,
        _ => Limit::None,
    })
}

/// OpenCode 1 lost access to the free models, so waiting does not help there.
pub fn is_version_1(c: &Connection) -> bool {
    let newest = |t: &str| c.query_row(&format!("SELECT version FROM {t} ORDER BY time_updated DESC LIMIT 1"), [], |r| r.get::<_, String>(0)).ok();
    session_tables(c).first().and_then(|t| newest(t)).is_some_and(|v| v.starts_with("0.") || v.starts_with("1."))
}

/// Providers other than OpenCode's own that answered in the last 14 days, newest first.
pub fn other_providers(c: &Connection, now: i64) -> Vec<String> {
    if !has_table(c, "session_message") {
        return vec![];
    }
    let run = || -> rusqlite::Result<Vec<String>> {
        c.prepare(
            "SELECT json_extract(data,'$.model.providerID') p FROM session_message
             WHERE type='assistant' AND time_created>? AND json_extract(data,'$.error') IS NULL
             AND p IS NOT NULL AND p<>'opencode' GROUP BY p ORDER BY max(time_created) DESC",
        )?
        .query_map([now - 14 * 86_400_000], |r| r.get(0))?
        .collect()
    };
    run().unwrap_or_default()
}

// ---------------------------------------------------------------- local server port

pub const OLD_PORT: u16 = 49374;

/// OpenCode 2 moved its Windows default out of the range Hyper-V and WSL like to reserve.
fn default_port() -> u16 {
    if cfg!(windows) { 28894 } else { OLD_PORT }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PortUse {
    Free,
    OpenCode,
    Other(String),
    /// Nothing listens, but the system refuses the port (Windows reserves ranges at start-up).
    Reserved,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PortReport {
    pub port: u16,
    pub saved: Option<u16>,
    pub usage: PortUse,
    pub stale_record: bool,
    pub fix: Option<PortFix>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PortFix {
    /// None removes the saved port, so OpenCode picks its default.
    pub new_port: Option<u16>,
    pub change_port: bool,
    pub drop_record: bool,
}

/// How the port check sees the rest of the system; faked in tests.
pub trait System {
    fn port_usage(&self, port: u16) -> PortUse;
    fn is_opencode_pid(&self, pid: u32) -> bool;
}

pub fn can_bind(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Ok(None) when the file is absent; an unreadable file is an error, so it is never overwritten.
fn read_json(file: &Path) -> Res<Option<Value>> {
    match fs::read_to_string(file) {
        Ok(t) => serde_json::from_str(&t).map(Some).map_err(|x| format!("{} is damaged: {x}", file.display())),
        Err(x) if x.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(x) => Err(e(x)),
    }
}

pub fn check_port(p: &Paths, sys: &dyn System) -> Res<PortReport> {
    let saved = read_json(&p.service_config())?.and_then(|c| c["port"].as_u64()).and_then(|n| u16::try_from(n).ok());
    let record = p.service_state().is_file();
    // A damaged record is as useless as a leftover one: OpenCode writes a new one.
    let pid = read_json(&p.service_state()).ok().flatten().and_then(|r| r["pid"].as_u64());
    let stale_record = record && !pid.is_some_and(|pid| sys.is_opencode_pid(pid as u32));

    let port = saved.unwrap_or_else(default_port);
    let usage = sys.port_usage(port);
    let unusable = |u: &PortUse| matches!(u, PortUse::Other(_) | PortUse::Reserved);
    // The old port can be free now and reserved after the next restart, so never keep it on Windows.
    let bad = unusable(&usage) || (cfg!(windows) && saved == Some(OLD_PORT) && usage != PortUse::OpenCode);
    let fix = (bad || stale_record).then(|| {
        let default_ok = !unusable(&sys.port_usage(default_port()));
        let new_port = (!default_ok).then(|| (38380..38480).find(|n| sys.port_usage(*n) == PortUse::Free)).flatten();
        PortFix { new_port: if bad { new_port } else { saved }, change_port: bad, drop_record: stale_record }
    });
    Ok(PortReport { port, saved, usage, stale_record, fix })
}

pub fn fix_port(p: &Paths, fix: &PortFix) -> Res<String> {
    let dest = p.output.join("backups").join(format!("service-before-port-fix-{}", stamp()));
    private_dir(&dest)?;
    for (file, name) in [(p.service_config(), "config-service.json"), (p.service_state(), "state-service.json")] {
        if file.is_file() {
            fs::copy(&file, dest.join(name)).map_err(e)?;
        }
    }
    if fix.change_port {
        let mut cfg = read_json(&p.service_config())?.unwrap_or_else(|| serde_json::json!({}));
        let map = cfg.as_object_mut().ok_or("service.json does not hold settings")?;
        match fix.new_port {
            Some(n) => drop(map.insert("port".into(), n.into())),
            None => drop(map.shift_remove("port")),
        }
        fs::create_dir_all(&p.config).map_err(e)?;
        // Write next to the file and swap, so a crash cannot leave half a settings file.
        let tmp = p.config.join("service.json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(&cfg).map_err(e)?).map_err(e)?;
        if p.service_config().is_file() {
            fs::set_permissions(&tmp, fs::metadata(p.service_config()).map_err(e)?.permissions()).map_err(e)?;
        }
        fs::rename(&tmp, p.service_config()).map_err(e)?;
    }
    if fix.drop_record && p.service_state().is_file() {
        fs::remove_file(p.service_state()).map_err(e)?;
    }
    let what = match (fix.change_port, fix.new_port) {
        (true, Some(n)) => format!("OpenCode will now use port {n}."),
        (true, None) => "The saved port is gone, so OpenCode will use its default.".into(),
        _ => "The leftover server record is gone.".into(),
    };
    Ok(format!("{what} Your chats, models and password were not touched. Safety copy: {}", dest.display()))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub struct Fake(pub HashMap<u16, PortUse>, pub u32);
    impl System for Fake {
        fn port_usage(&self, port: u16) -> PortUse {
            self.0.get(&port).cloned().unwrap_or(PortUse::Free)
        }
        fn is_opencode_pid(&self, pid: u32) -> bool {
            pid == self.1
        }
    }

    pub fn setup(name: &str) -> Paths {
        let root = std::env::temp_dir().join(format!("opencode-repair-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let p = Paths { data: root.join("data"), config: root.join("config"), state: root.join("state"), cache: root.join("cache"), desktop: root.join("desktop"), temp: root.join("temp"), output: root.join("out") };
        for d in [&p.data, &p.config, &p.state] {
            fs::create_dir_all(d).unwrap();
        }
        let c = Connection::open(p.db()).unwrap();
        for t in ["session", "session_v2"] {
            c.execute_batch(&format!(
                "CREATE TABLE {t}(id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, directory TEXT, path TEXT, title TEXT,
                 model TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, workspace_id TEXT)"
            ))
            .unwrap();
        }
        c.execute_batch(
            "CREATE TABLE project(id TEXT PRIMARY KEY, worktree TEXT NOT NULL, sandboxes TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE message(id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
             CREATE TABLE part(id TEXT, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE session_message(id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .unwrap();
        p
    }

    pub fn chat(p: &Paths, table: &str, id: &str, dir: &str) {
        Connection::open(p.db())
            .unwrap()
            .execute(&format!("INSERT INTO {table} VALUES(?,'old',NULL,?,'x','My: chat','{{\"id\":\"m\",\"providerID\":\"p\"}}',1,2,NULL,NULL)"), [id, dir])
            .unwrap();
    }

    pub fn msg(p: &Paths, kind: &str, at: i64, data: &str) {
        Connection::open(p.db())
            .unwrap()
            .execute("INSERT INTO session_message VALUES('m','s2',?1,?2,?2,?2,?3)", params![kind, at, data])
            .unwrap();
    }

    #[test]
    fn repair_covers_old_and_new_chats_and_only_the_chosen_folder() {
        let p = setup("repair");
        let root = p.data.parent().unwrap().to_path_buf();
        let old = db_dir(&root.join("proj"));
        let new = root.join("proj - renamed");
        fs::create_dir_all(new.join(".git")).unwrap();
        chat(&p, "session", "s1", &old);
        chat(&p, "session_v2", "s1", &old);
        chat(&p, "session_v2", "s2", &old);
        chat(&p, "session_v2", "s3", &db_dir(&root.join("other-gone")));
        Connection::open(p.db()).unwrap().execute("INSERT INTO project(id,worktree) VALUES('newproj',?)", [db_dir(&extra::resolve(&new).unwrap())]).unwrap();

        let c = open_ro(&p).unwrap();
        let broken = missing_folders(&c).unwrap();
        assert_eq!(broken.len(), 2);
        let b = broken.iter().find(|b| b.directory == old).unwrap();
        assert_eq!(b.candidates, vec![new.clone()]);
        assert!(!b.drive_missing);

        let m = repoint(&p, &old, &new).unwrap();
        assert!(m.starts_with("Reconnected 2 chats to"), "{m}");
        for (t, id) in [("session", "s1"), ("session_v2", "s1"), ("session_v2", "s2")] {
            let row: (String, String, String) = c
                .query_row(&format!("SELECT directory,path,project_id FROM {t} WHERE id=?"), [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap();
            let want = if t == "session" { (db_path(&db_dir(&new)), "old") } else { (String::new(), "newproj") };
            assert_eq!(row, (db_dir(&new), want.0, want.1.into()));
        }
        assert_eq!(missing_folders(&c).unwrap().len(), 1);
        // The safety copy still has the old folder.
        let copy = fs::read_dir(p.output.join("backups")).unwrap().next().unwrap().unwrap().path();
        let n: i64 = Connection::open(copy).unwrap().query_row("SELECT count(*) FROM session_v2 WHERE directory=?", [&old], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        assert!(repoint(&p, &old, &root.join("nope")).is_err());
    }

    #[test]
    fn export_reads_both_formats() {
        let p = setup("export");
        chat(&p, "session", "s1", "/x");
        chat(&p, "session_v2", "s2", "/x");
        msg(&p, "user", 1, r#"{"text":"hello there","files":[{"name":"a.png","data":"SECRETBASE64"}]}"#);
        msg(&p, "assistant", 2, r#"{"model":{"id":"m","providerID":"p"},"content":[{"type":"text","text":"hi"},{"type":"tool","name":"glob","state":{"status":"ok","input":{}}}]}"#);
        let c = Connection::open(p.db()).unwrap();
        c.execute_batch(
            r#"INSERT INTO message VALUES('a','s1',1,1,'{"role":"user"}'); INSERT INTO part VALUES('p','a','s1',1,'{"type":"text","text":"old chat"}');"#,
        )
        .unwrap();
        let all = chats(&c).unwrap();
        let get = |id: &str| fs::read_to_string(export(&p, all.iter().find(|c| c.id == id).unwrap()).unwrap()).unwrap();
        let v2 = get("s2");
        assert!(v2.contains("## You\n\nhello there\n\n*[file: a.png]*") && v2.contains("## Assistant  (`p/m`)\n\nhi") && v2.contains("tool: glob"));
        assert!(!v2.contains("SECRETBASE64"));
        assert!(get("s1").contains("## You\n\nold chat"));

        // Both formats are searched, in the text only.
        let found = |t: &str| search(&p, t).unwrap();
        assert_eq!(found("HELLO there")["s2"], "hello there");
        assert_eq!(found("old").keys().collect::<Vec<_>>(), ["s1"]);
        assert!(found("SECRETBASE64").is_empty() && found("providerID").is_empty() && found(" ").is_empty());
        msg(&p, "user", 3, r#"{"text":"Größe \"ÜBER\" alles 修复"}"#);
        assert_eq!(found("\"über\"").len() + found("修复").len(), 2);
    }

    #[test]
    fn handoff_keeps_the_start_the_summary_and_the_end() {
        let p = setup("handoff");
        chat(&p, "session_v2", "s2", "/x");
        msg(&p, "user", 1, r#"{"text":"build a shop"}"#);
        msg(&p, "assistant", 2, r#"{"content":[{"type":"reasoning","text":"secret thoughts"},{"type":"text","text":"middle part"}]}"#);
        msg(&p, "compaction", 3, r#"{"summary":"cart is done"}"#);
        msg(&p, "user", 4, &serde_json::json!({ "text": "z".repeat(300) }).to_string());
        let c = &chats(&open_ro(&p).unwrap()).unwrap()[0];
        let all = handoff(&p, c, 10_000).unwrap();
        assert!(all.contains("middle part") && !all.contains("secret thoughts") && !all.contains("left out"));
        let short = handoff(&p, c, 320).unwrap();
        assert!(short.contains("build a shop") && short.contains("cart is done") && short.contains("zzz") && !short.contains("middle part"), "{short}");
        assert!(short.contains("3 earlier messages left out"));
        assert!(handoff(&p, c, 100).unwrap().matches('z').count() < 101);
    }

    #[test]
    fn limit_counts_down_and_clears() {
        let p = setup("limit");
        let c = open_ro(&p).unwrap();
        let now = 1_000_000_000;
        assert_eq!(free_limit(&c, now).unwrap(), Limit::None);
        msg(&p, "idle", now - 1000, r#"{"error":{"type":"provider.free-limit","retryAfterMs":5000}}"#);
        assert_eq!(free_limit(&c, now).unwrap(), Limit::Until(now + 4000));
        assert_eq!(free_limit(&c, now + 4001).unwrap(), Limit::None);
        // Another provider answering does not lift OpenCode's limit; OpenCode's own answer does.
        msg(&p, "assistant", now - 500, r#"{"model":{"providerID":"nvidia"},"content":[{"type":"text"}]}"#);
        assert_eq!(free_limit(&c, now).unwrap(), Limit::Until(now + 4000));
        assert_eq!(other_providers(&c, now), vec!["nvidia"]);
        msg(&p, "assistant", now - 400, r#"{"model":{"providerID":"opencode"},"content":[{"type":"text"}]}"#);
        assert_eq!(free_limit(&c, now).unwrap(), Limit::None);
        msg(&p, "idle", now - 100, r#"{"error":{"type":"provider.free-limit"}}"#);
        assert_eq!(free_limit(&c, now).unwrap(), Limit::Unknown);
    }

    #[test]
    fn port_fix_changes_only_what_is_broken() {
        let p = setup("port");
        let cfg = |t: &str| fs::write(p.service_config(), t).unwrap();
        let read = || read_json(&p.service_config()).unwrap().unwrap();

        // Healthy: nothing saved, nothing running.
        assert_eq!(check_port(&p, &Fake(HashMap::new(), 7)).unwrap().fix, None);

        // Saved port is blocked and the default works: drop only the port, keep the password.
        cfg(r#"{"port":50000,"password":"keep"}"#);
        fs::write(p.service_state(), r#"{"pid":999}"#).unwrap();
        let sys = Fake(HashMap::from([(50000, PortUse::Reserved)]), 7);
        let r = check_port(&p, &sys).unwrap();
        assert_eq!(r.fix, Some(PortFix { new_port: None, change_port: true, drop_record: true }));
        fix_port(&p, &r.fix.unwrap()).unwrap();
        assert_eq!(read(), serde_json::json!({"password":"keep"}));
        assert!(!p.service_state().exists());
        assert_eq!(check_port(&p, &sys).unwrap().fix, None);

        // The default itself is taken by another program: move to a free port.
        let sys = Fake(HashMap::from([(default_port(), PortUse::Other("x".into())), (38380, PortUse::Reserved)]), 7);
        let r = check_port(&p, &sys).unwrap();
        fix_port(&p, &r.fix.unwrap()).unwrap();
        assert_eq!(read(), serde_json::json!({"password":"keep","port":38381}));

        // A working custom port with a live server is left alone.
        fs::write(p.service_state(), r#"{"pid":7}"#).unwrap();
        assert_eq!(check_port(&p, &Fake(HashMap::from([(38381, PortUse::OpenCode)]), 7)).unwrap().fix, None);

        // A leftover record alone must not change the saved port.
        fs::write(p.service_state(), r#"{"pid":8}"#).unwrap();
        fix_port(&p, &check_port(&p, &Fake(HashMap::new(), 7)).unwrap().fix.unwrap()).unwrap();
        assert_eq!(read()["port"], 38381);

        // A damaged settings file is reported, never overwritten.
        cfg("{oops");
        assert!(check_port(&p, &sys).is_err());
        assert_eq!(fs::read_to_string(p.service_config()).unwrap(), "{oops");
    }
}
