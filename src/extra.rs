//! Fixes for problems OpenCode users report often: hidden chats, disk use, damaged files, lost databases.

use crate::core::{copy_db, count, db_dir, e, has_table, open_ro, private_dir, stamp, Paths, Res};
use rusqlite::{params, Connection, OpenFlags, Transaction};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

// ---------------------------------------------------------------- hidden chats

/// Where OpenCode 2 expects a chat to be filed. Its lists match both values exactly.
#[derive(Debug, PartialEq)]
pub struct Place {
    pub project: String,
    pub worktree: String,
    pub path: String,
    known: bool,
}

/// The real path without Windows' \\?\ prefix, the form OpenCode hashes.
pub fn resolve(dir: &Path) -> Option<PathBuf> {
    let real = fs::canonicalize(dir).ok()?;
    let text = real.to_string_lossy();
    Some(match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => PathBuf::from(format!(r"\\{rest}")),
        None => PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text)),
    })
}

/// Same rules as OpenCode 2 (packages/core/src/project.ts): the nearest repository decides, otherwise the folder itself
/// is the project. None when OpenCode has not seen the repository yet, because its id comes from git.
pub fn place(c: &Connection, dir: &Path) -> Option<Place> {
    let dir = resolve(dir)?;
    let repo = dir.ancestors().find(|a| a.join(".git").exists() || a.join(".hg").exists());
    let root = repo.unwrap_or(&dir).to_path_buf();
    let path = dir.strip_prefix(&root).ok()?.to_string_lossy().replace('\\', "/");
    let stored = db_dir(&root);
    if repo.is_none() {
        let id = sha1_smol::Sha1::from(format!("directory:{}", root.display())).digest().to_string();
        let known = c.query_row("SELECT 1 FROM project WHERE id=?", [&id], |_| Ok(())).is_ok();
        return Some(Place { project: id, worktree: stored, path, known });
    }
    let mut project: Option<String> = None;
    for (table, id, col) in [("worktree", "project_id", "directory"), ("project", "id", "worktree")] {
        if project.is_none() && has_table(c, table) {
            let sql = format!("SELECT {id} FROM {table} WHERE {col}=? AND {id}<>'global'");
            project = c.query_row(&sql, [&stored], |r| r.get(0)).ok();
        }
    }
    project.map(|project| Place { project, worktree: stored, path, known: true })
}

/// Files a chat's project under `place`, creating the project the way OpenCode would when it first opens the folder.
pub fn ensure_project(tx: &Transaction, place: &Place) -> Res<()> {
    if !place.known {
        let now = chrono::Local::now().timestamp_millis();
        tx.execute(
            "INSERT OR IGNORE INTO project(id,worktree,sandboxes,time_created,time_updated) VALUES(?1,?2,'[]',?3,?3)",
            params![place.project, place.worktree, now],
        )
        .map_err(e)?;
    }
    Ok(())
}

#[derive(Default, Debug)]
pub struct Hidden {
    pub titles: Vec<String>,
    /// Chats in repositories OpenCode 2 has not opened yet.
    pub waiting: Vec<String>,
    moves: Vec<(String, Place)>,
}

/// Chats from OpenCode 1 that the upgrade left where OpenCode 2's project lists cannot find them.
pub fn hidden(c: &Connection) -> Res<Hidden> {
    let mut out = Hidden::default();
    if !has_table(c, "session_v2") || !has_table(c, "session") {
        return Ok(out);
    }
    let mut q = c
        .prepare(
            "SELECT s.id, s.title, s.directory, s.project_id, s.path, s.parent_id IS NOT NULL FROM session_v2 s
             WHERE s.workspace_id IS NULL AND s.directory<>'' AND EXISTS(SELECT 1 FROM session WHERE id=s.id)",
        )
        .map_err(e)?;
    let rows = q
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, bool>(5)?,
            ))
        })
        .map_err(e)?;
    let mut seen = std::collections::HashMap::new();
    for row in rows {
        let (id, title, dir, project, path, sub) = row.map_err(e)?;
        // Missing folders have their own fix.
        let place = seen.entry(dir.clone()).or_insert_with(|| Path::new(&dir).is_dir().then(|| self::place(c, Path::new(&dir))));
        let title = title.unwrap_or_else(|| "(no title)".into());
        match place {
            Some(Some(p)) if project == "global" || (project == p.project && path.as_deref() != Some(&p.path)) => {
                out.moves.push((id, Place { project: p.project.clone(), worktree: p.worktree.clone(), path: p.path.clone(), known: p.known }));
                if !sub {
                    out.titles.push(title);
                }
            }
            Some(None) if project == "global" && !sub => out.waiting.push(title),
            _ => {}
        }
    }
    Ok(out)
}

pub fn unhide(p: &Paths) -> Res<String> {
    let found = hidden(&open_ro(p)?)?;
    let backup = p.output.join("backups").join(format!("before-unhide-{}.db", stamp()));
    copy_db(p, &backup)?;
    let mut c = open_rw(p)?;
    let tx = c.transaction().map_err(e)?;
    for (id, place) in &found.moves {
        ensure_project(&tx, place)?;
        tx.execute("UPDATE session_v2 SET project_id=?, path=? WHERE id=?", params![place.project, place.path, id]).map_err(e)?;
    }
    tx.commit().map_err(e)?;
    Ok(format!("Brought back {} to their project's list. Safety copy: {}", count(found.titles.len(), "chat"), backup.display()))
}

pub fn unarchive(p: &Paths, id: &str) -> Res<String> {
    let c = open_rw(p)?;
    for table in ["session_v2", "session"] {
        if has_table(&c, table) {
            c.execute(&format!("UPDATE {table} SET time_archived=NULL WHERE id=?"), [id]).map_err(e)?;
        }
    }
    Ok("The chat is back in OpenCode's list.".into())
}

fn open_rw(p: &Paths) -> Res<Connection> {
    let c = Connection::open_with_flags(p.db(), OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(e)?;
    c.busy_timeout(Duration::from_secs(10)).map_err(e)?;
    Ok(c)
}

// ---------------------------------------------------------------- damage and restore

fn intact(file: &Path) -> Res<()> {
    let c = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(e)?;
    let answer: String = c.query_row("PRAGMA quick_check(1)", [], |r| r.get(0)).map_err(e)?;
    if answer == "ok" { Ok(()) } else { Err(answer) }
}

pub fn check_damage(p: &Paths) -> Res<String> {
    open_ro(p)?;
    intact(&p.db())
        .map(|_| "Your chat database is healthy.".into())
        .map_err(|x| format!("Your chat database is damaged ({x}). Restore a backup from the Backups page. The damaged file is kept."))
}

#[derive(Clone, Debug)]
pub struct Backup {
    pub file: PathBuf,
    pub name: String,
    pub bytes: u64,
    pub saved: i64,
}

/// Every chat database copy this app made, newest first.
pub fn backups(p: &Paths) -> Vec<Backup> {
    let mut out: Vec<(std::time::SystemTime, Backup)> = fs::read_dir(p.output.join("backups"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|d| {
            let path = d.path();
            let file = if path.is_dir() { path.join("opencode.db") } else { path.clone() };
            let meta = fs::metadata(&file).ok().filter(|_| file.extension().is_some_and(|x| x == "db"))?;
            let name = path.file_stem()?.to_string_lossy().into_owned();
            let time = meta.modified().ok()?;
            let saved = chrono::DateTime::<chrono::Local>::from(time).timestamp_millis();
            Some((time, Backup { file, name, bytes: meta.len(), saved }))
        })
        .collect();
    out.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
    out.into_iter().map(|(_, b)| b).collect()
}

/// Puts a backup in place. The current database moves to the backups folder, damaged or not.
pub fn restore(p: &Paths, from: &Path) -> Res<String> {
    intact(from).map_err(|x| format!("That backup cannot be used: {x}"))?;
    // Copy next to the database first, so nothing is moved until the slow, failure-prone part is done.
    let new = p.data.join("opencode.db.restoring");
    fs::copy(from, &new).map_err(e)?;
    let old = p.output.join("backups").join(format!("replaced-{}", stamp()));
    private_dir(&old)?;
    let db = p.db();
    let mut moved: Vec<(PathBuf, PathBuf)> = vec![];
    for tail in ["", "-wal", "-shm"] {
        let part = PathBuf::from(format!("{}{tail}", db.display()));
        if part.is_file() {
            let to = old.join(format!("opencode.db{tail}"));
            if let Err(x) = move_file(&part, &to) {
                for (from, to) in moved {
                    let _ = move_file(&to, &from);
                }
                let _ = fs::remove_file(&new);
                return Err(format!("Nothing was changed: {x}"));
            }
            moved.push((part, to));
        }
    }
    fs::rename(&new, &db).map_err(|x| format!("{x}. Your previous chats are in {}", old.display()))?;
    Ok(format!("Backup restored. Your previous chats are kept in {}", old.display()))
}

/// Rename, or copy and delete when the two folders are on different drives.
fn move_file(from: &Path, to: &Path) -> Res<()> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to).map_err(e)?;
    fs::remove_file(from).map_err(e)
}

// ---------------------------------------------------------------- disk space

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Space {
    Empty,
    Leftovers,
    Cache,
    Logs,
    Undo,
}

impl Space {
    pub const ALL: [Space; 5] = [Space::Empty, Space::Leftovers, Space::Cache, Space::Logs, Space::Undo];

    pub fn text(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Space::Empty => ("Empty space in the chat database", "OpenCode never shrinks this file. No chat is removed.", "Shrink database"),
            Space::Leftovers => ("Leftover temporary files", "Unfinished snapshots, old installers and stray database files that OpenCode forgot.", "Delete leftovers"),
            Space::Cache => ("Download cache", "Also the official fix for a stuck start or plugin errors. OpenCode downloads what it needs again.", "Clear cache"),
            Space::Logs => ("Logs", "Only needed if you are about to report a bug.", "Delete logs"),
            Space::Undo => ("Undo history", "Copies of your files that let OpenCode undo its edits. After this, older edits can't be undone. Chats stay.", "Delete undo history"),
        }
    }
}

fn walk(dir: &Path, f: &mut dyn FnMut(&Path, u64)) {
    for d in fs::read_dir(dir).into_iter().flatten().flatten() {
        // DirEntry metadata does not follow links, so a link never leads the scan elsewhere.
        match d.metadata() {
            Ok(m) if m.is_dir() => walk(&d.path(), f),
            Ok(m) if m.is_file() => f(&d.path(), m.len()),
            _ => {}
        }
    }
}

fn leftovers(p: &Paths) -> Vec<(PathBuf, u64)> {
    let mut out = vec![];
    walk(&p.data.join("snapshot"), &mut |f, n| {
        if f.file_name().is_some_and(|x| x.to_string_lossy().starts_with("tmp_pack_")) {
            out.push((f.to_path_buf(), n));
        }
    });
    for d in fs::read_dir(&p.temp).into_iter().flatten().flatten() {
        let name = d.file_name().to_string_lossy().into_owned();
        let stray = name.starts_with("opencode-wal-") && name.contains(".db");
        let installer = name.starts_with("opencode-desktop-") && [".exe", ".dmg", ".AppImage", ".deb", ".rpm", ".zip"].iter().any(|x| name.ends_with(x));
        if let Some(m) = d.metadata().ok().filter(|m| m.is_file() && (stray || installer)) {
            out.push((d.path(), m.len()));
        }
    }
    out
}

pub fn measure(p: &Paths) -> Vec<(Space, u64)> {
    Space::ALL.into_iter().map(|kind| (kind, measure_one(p, kind))).collect()
}

pub fn measure_one(p: &Paths, kind: Space) -> u64 {
    let size = |dir: &Path| {
        let mut n = 0;
        walk(dir, &mut |_, b| n += b);
        n
    };
    match kind {
        Space::Empty => open_ro(p)
            .and_then(|c| {
                let get = |name: &str| c.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0)).map_err(e);
                Ok((get("freelist_count")? * get("page_size")?) as u64)
            })
            .unwrap_or(0),
        Space::Leftovers => leftovers(p).iter().map(|(_, n)| n).sum(),
        Space::Cache => size(&p.cache),
        Space::Logs => size(&p.data.join("log")),
        Space::Undo => size(&p.data.join("snapshot")),
    }
}

pub fn size_text(bytes: u64) -> String {
    if bytes >= 1_000_000_000 { format!("{:.1} GB", bytes as f64 / 1e9) } else { format!("{:.0} MB", (bytes as f64 / 1e6).ceil()) }
}

pub fn clean(p: &Paths, what: Space) -> Res<String> {
    let empty_dir = |dir: &Path| -> Res<()> {
        for d in fs::read_dir(dir).into_iter().flatten().flatten() {
            let is_dir = d.file_type().map_err(e)?.is_dir();
            let done = if is_dir { fs::remove_dir_all(d.path()) } else { fs::remove_file(d.path()) };
            done.map_err(|x| format!("Could not delete {}: {x}", d.path().display()))?;
        }
        Ok(())
    };
    match what {
        Space::Empty => {
            let before = fs::metadata(p.db()).map_err(e)?.len();
            // SQLite writes a full copy before it swaps, and never leaves a half-shrunk file.
            if let Some(free) = crate::system::free_space(&p.data).filter(|f| *f < before + before / 10) {
                return Err(format!("Shrinking needs {} of free disk space for a moment; only {} is free.", size_text(before), size_text(free)));
            }
            intact(&p.db()).map_err(|x| format!("The chat database is damaged, so it was left alone: {x}"))?;
            open_rw(p)?.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);").map_err(e)?;
            intact(&p.db())?;
            let after = fs::metadata(p.db()).map_err(e)?.len();
            Ok(format!("The chat database went from {} to {}. No chat was removed.", size_text(before), size_text(after)))
        }
        Space::Leftovers => {
            let mut freed = 0;
            for (f, n) in leftovers(p) {
                fs::remove_file(&f).map_err(|x| format!("Could not delete {}: {x}", f.display()))?;
                freed += n;
            }
            Ok(format!("Deleted {} of leftover files.", size_text(freed)))
        }
        Space::Cache => empty_dir(&p.cache).map(|_| "Cache cleared. The next start can take a little longer.".into()),
        Space::Logs => empty_dir(&p.data.join("log")).map(|_| "Logs deleted.".into()),
        Space::Undo => empty_dir(&p.data.join("snapshot")).map(|_| "Undo history deleted. Your chats and files are unchanged.".into()),
    }
}

// ---------------------------------------------------------------- settings files

#[derive(Clone, Debug, PartialEq)]
pub struct BadFile {
    pub file: PathBuf,
    pub problem: String,
    /// Written by the desktop app itself, so it can be replaced; settings the user wrote are only pointed at.
    pub ours_to_fix: bool,
}

/// Turns JSON with comments and trailing commas into plain JSON of the same length, so error positions stay right.
fn plain_json(text: &str) -> String {
    let mut out: Vec<char> = text.chars().collect();
    let (mut i, mut comma) = (0, None);
    while i < out.len() {
        match (out[i], out.get(i + 1)) {
            ('"', _) => {
                comma = None;
                i += 1;
                while i < out.len() && out[i] != '"' {
                    i += if out[i] == '\\' { 2 } else { 1 };
                }
            }
            ('/', Some('/')) => {
                while i < out.len() && out[i] != '\n' {
                    out[i] = ' ';
                    i += 1;
                }
                continue;
            }
            ('/', Some('*')) => {
                let end = (i + 2..out.len()).find(|n| out[*n] == '*' && out.get(n + 1) == Some(&'/')).map_or(out.len(), |n| n + 2);
                out[i..end].iter_mut().filter(|c| **c != '\n').for_each(|c| *c = ' ');
                i = end;
                continue;
            }
            (',', _) => comma = Some(i),
            ('}' | ']', _) => {
                if let Some(n) = comma.take() {
                    out[n] = ' ';
                }
            }
            (c, _) if !c.is_whitespace() => comma = None,
            _ => {}
        }
        i += 1;
    }
    out.into_iter().collect()
}

pub fn bad_files(p: &Paths) -> Vec<BadFile> {
    let mut out = vec![];
    for name in ["opencode.json", "opencode.jsonc", "tui.json", "tui.jsonc"] {
        let file = p.config.join(name);
        let Ok(text) = fs::read_to_string(&file) else { continue };
        let text = text.trim_start_matches('\u{feff}');
        // An empty file is fine for OpenCode.
        if !text.trim().is_empty() {
            if let Err(x) = serde_json::from_str::<Value>(&plain_json(text)) {
                out.push(BadFile { file, problem: x.to_string(), ours_to_fix: false });
            }
        }
    }
    for name in ["opencode.settings", "opencode.global.dat"] {
        let file = p.desktop.join(name);
        let Ok(bytes) = fs::read(&file) else { continue };
        if let Err(x) = serde_json::from_slice::<Value>(&bytes) {
            out.push(BadFile { file, problem: x.to_string(), ours_to_fix: true });
        }
    }
    out
}

/// A byte order mark is removed; anything worse moves aside and the desktop app writes a fresh file.
pub fn fix_file(p: &Paths, bad: &BadFile) -> Res<String> {
    let keep = p.output.join("backups").join(format!("desktop-settings-{}", stamp()));
    private_dir(&keep)?;
    fs::copy(&bad.file, keep.join(bad.file.file_name().unwrap())).map_err(e)?;
    let bytes = fs::read(&bad.file).map_err(e)?;
    match bytes.strip_prefix(b"\xef\xbb\xbf") {
        Some(rest) if serde_json::from_slice::<Value>(rest).is_ok() => {
            fs::write(&bad.file, rest).map_err(e)?;
            Ok("The desktop app's settings can be read again. Nothing in them was lost.".into())
        }
        _ => {
            fs::remove_file(&bad.file).map_err(e)?;
            Ok(format!("The desktop app will start with fresh window settings. The damaged file is kept in {}", keep.display()))
        }
    }
}

/// A proxy that also catches local addresses makes OpenCode lose contact with its own server.
pub fn proxy_problem(get: impl Fn(&str) -> Option<String>) -> bool {
    let any = |names: [&str; 2]| names.iter().find_map(|n| get(n).filter(|v| !v.trim().is_empty()));
    let proxied = any(["HTTP_PROXY", "http_proxy"]).is_some();
    // OpenCode does not understand ranges such as 127.0.0.1/8, so only an exact entry counts.
    let excluded = any(["NO_PROXY", "no_proxy"]).is_some_and(|v| v.split(',').any(|x| matches!(x.trim(), "127.0.0.1" | "*")));
    proxied && !excluded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tests::{chat, setup};

    #[test]
    fn hidden_chats_get_opencodes_own_project_and_path() {
        let p = setup("hidden");
        let root = p.data.parent().unwrap().to_path_buf();
        for d in ["plain", "repo/pkg/a", "repo/.git", "new-repo/.git"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let dir = |d: &str| db_dir(&resolve(&root.join(d)).unwrap());
        let c = Connection::open(p.db()).unwrap();
        c.execute("INSERT INTO project(id,worktree) VALUES('global','/')", []).unwrap();
        c.execute("INSERT INTO project(id,worktree) VALUES('gitid',?)", [dir("repo")]).unwrap();
        for (id, d) in [("plain", "plain"), ("sub", "repo/pkg/a"), ("unknown", "new-repo"), ("fine", "repo")] {
            chat(&p, "session", id, &dir(d));
            chat(&p, "session_v2", id, &dir(d));
        }
        chat(&p, "session_v2", "native", &dir("plain"));
        c.execute("UPDATE session_v2 SET project_id='global'", []).unwrap();
        c.execute("UPDATE session_v2 SET project_id='gitid', path='' WHERE id='fine'", []).unwrap();

        let h = hidden(&c).unwrap();
        assert_eq!((h.titles.len(), h.waiting.len()), (2, 1));
        unhide(&p).unwrap();
        let row = |id: &str| -> (String, String) {
            c.query_row("SELECT project_id, coalesce(path,'NULL') FROM session_v2 WHERE id=?", [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
        };
        let native_path = resolve(&root.join("plain")).unwrap();
        let id = sha1_smol::Sha1::from(format!("directory:{}", native_path.display())).digest().to_string();
        assert_eq!(row("plain"), (id.clone(), "".into()));
        assert_eq!(row("sub"), ("gitid".into(), "pkg/a".into()));
        assert_eq!(row("unknown").0, "global");
        assert_eq!(row("native").0, "global"); // not from OpenCode 1: left alone
        assert_eq!(c.query_row("SELECT worktree FROM project WHERE id=?", [id], |r| r.get::<_, String>(0)).unwrap(), dir("plain"));
        assert_eq!(c.query_row("SELECT project_id FROM session WHERE id='plain'", [], |r| r.get::<_, String>(0)).unwrap(), "old");

        // The older path style in the right project is hidden too, and a second look finds nothing left.
        c.execute("UPDATE session_v2 SET path='Users/me/repo' WHERE id='fine'", []).unwrap();
        assert_eq!(hidden(&c).unwrap().titles.len(), 1);
        unhide(&p).unwrap();
        assert_eq!(hidden(&c).unwrap().titles.len(), 0);
    }

    #[test]
    fn restore_swaps_and_keeps_the_old_file() {
        let p = setup("restore");
        chat(&p, "session", "a", "/x");
        crate::core::backup(&p).unwrap();
        chat(&p, "session", "b", "/x");
        let b = backups(&p);
        assert_eq!(b.len(), 1);
        restore(&p, &b[0].file).unwrap();
        let chats_in = |f: &Path| Connection::open(f).unwrap().query_row("SELECT count(*) FROM session", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(chats_in(&p.db()), 1);
        let kept = backups(&p).into_iter().find(|b| b.name.starts_with("replaced")).unwrap();
        assert_eq!(chats_in(&kept.file), 2);

        // A damaged backup is refused before anything moves.
        let bad = p.output.join("backups/bad.db");
        fs::write(&bad, vec![7; 9000]).unwrap();
        assert!(restore(&p, &bad).is_err());
        assert_eq!(chats_in(&p.db()), 1);
        fs::write(p.db(), vec![7; 9000]).unwrap();
        assert!(check_damage(&p).unwrap_err().contains("damaged"));
    }

    #[test]
    fn cleaning_touches_only_its_own_files() {
        let p = setup("clean");
        let write = |f: PathBuf| {
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, vec![1; 1000]).unwrap();
        };
        let pack = p.data.join("snapshot/x/objects/pack");
        for f in [pack.join("tmp_pack_1"), pack.join("real.pack"), p.temp.join("opencode-wal-1.db"), p.temp.join("opencode-desktop-win-x64-1.exe"), p.temp.join("mine.db"), p.cache.join("bin/rg"), p.data.join("log/opencode.log")] {
            write(f);
        }
        let get = |s: Space| measure(&p).into_iter().find(|x| x.0 == s).unwrap().1;
        assert_eq!((get(Space::Leftovers), get(Space::Undo), get(Space::Cache), get(Space::Logs)), (3000, 2000, 1000, 1000));
        clean(&p, Space::Leftovers).unwrap();
        assert!(pack.join("real.pack").exists() && p.temp.join("mine.db").exists() && !pack.join("tmp_pack_1").exists());
        for s in [Space::Cache, Space::Logs, Space::Undo] {
            clean(&p, s).unwrap();
            assert_eq!(get(s), 0);
        }

        let c = Connection::open(p.db()).unwrap();
        c.execute_batch("CREATE TABLE big(x); WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<500) INSERT INTO big SELECT randomblob(4000) FROM n; DROP TABLE big;").unwrap();
        drop(c);
        chat(&p, "session", "a", "/x");
        assert!(get(Space::Empty) > 1_000_000);
        clean(&p, Space::Empty).unwrap();
        assert_eq!(get(Space::Empty), 0);
        assert_eq!(crate::core::chats(&open_ro(&p).unwrap()).unwrap().len(), 1);
    }

    #[test]
    fn settings_check_accepts_what_opencode_accepts() {
        let p = setup("settings");
        let cfg = p.config.join("opencode.jsonc");
        fs::write(&cfg, "{\n // note, with \"quotes\"\n \"url\": \"http://x/*y*/,}\", /* a\n b */ \"plugin\": [\"a\",],\n}").unwrap();
        assert_eq!(bad_files(&p), vec![]);
        fs::write(&cfg, "{\n \"a\": 1\n \"b\": 2\n}").unwrap();
        assert!(bad_files(&p)[0].problem.contains("line 3") && !bad_files(&p)[0].ours_to_fix);
        fs::remove_file(&cfg).unwrap();

        let dat = p.desktop.join("opencode.global.dat");
        fs::create_dir_all(&p.desktop).unwrap();
        fs::write(&dat, b"\xef\xbb\xbf{\"keep\":1}").unwrap();
        fix_file(&p, &bad_files(&p)[0]).unwrap();
        assert_eq!(fs::read(&dat).unwrap(), b"{\"keep\":1}");
        fs::write(&dat, "{\"a\":\"line\nbreak\"}").unwrap();
        fix_file(&p, &bad_files(&p)[0]).unwrap();
        assert!(!dat.exists() && bad_files(&p).is_empty());
    }

    #[test]
    fn proxy_warning_needs_an_exact_local_exception() {
        let env = |pairs: &'static [(&str, &str)]| move |n: &str| pairs.iter().find(|p| p.0 == n).map(|p| p.1.to_string());
        assert!(!proxy_problem(env(&[])));
        assert!(proxy_problem(env(&[("HTTP_PROXY", "http://p")])));
        assert!(proxy_problem(env(&[("http_proxy", "http://p"), ("NO_PROXY", "127.0.0.1/8")])));
        assert!(!proxy_problem(env(&[("HTTP_PROXY", "http://p"), ("no_proxy", "localhost, 127.0.0.1")])));
    }
}
