//! One click: look at everything, fix what has one safe answer, and say what needs the user.

use crate::core::{self, count, Paths, PortFix, Res, System};
use crate::extra::{self, BadFile, Space};
use std::path::Path;

/// Below this, shrinking the database is not worth the wait.
const WORTH_SHRINKING: u64 = 100_000_000;

#[derive(Debug, PartialEq)]
enum Fix {
    Port(PortFix),
    File(BadFile),
    Hidden,
    Clean(Space),
}

#[derive(Debug, Default)]
pub struct Plan {
    fixes: Vec<(Fix, String)>,
    /// Problems with more than one answer, or that only the user can solve.
    pub needs_you: Vec<String>,
}

impl Plan {
    pub fn fixes(&self) -> impl Iterator<Item = &str> {
        self.fixes.iter().map(|(_, text)| text.as_str())
    }
}

fn file_name(f: &Path) -> String {
    f.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

pub fn examine(p: &Paths, sys: &dyn System, env: impl Fn(&str) -> Option<String>) -> Plan {
    let mut plan = Plan::default();
    match core::check_port(p, sys) {
        Ok(r) => {
            if let Some(fix) = r.fix.filter(|f| f.change_port) {
                plan.fixes.push((Fix::Port(fix), format!("Free OpenCode's local server from port {}, which blocks its start", r.port)));
            }
        }
        Err(e) => plan.needs_you.push(e),
    }
    for bad in extra::bad_files(p) {
        if bad.ours_to_fix {
            let text = format!("Repair the desktop app's damaged {}", file_name(&bad.file));
            plan.fixes.push((Fix::File(bad), text));
        } else {
            plan.needs_you.push(format!("{} has a mistake: {}. Correct it in a text editor.", bad.file.display(), bad.problem));
        }
    }
    if extra::proxy_problem(env) {
        plan.needs_you.push("Your proxy setting blocks OpenCode's own server. Add 127.0.0.1 and localhost to NO_PROXY.".into());
    }

    match extra::check_damage(p) {
        // Nothing that writes to a damaged database.
        Err(e) => plan.needs_you.push(e),
        Ok(_) => {
            if let Err(e) = examine_chats(p, &mut plan) {
                plan.needs_you.push(e);
            }
        }
    }
    let leftovers = extra::measure_one(p, Space::Leftovers);
    if leftovers > 0 {
        plan.fixes.push((Fix::Clean(Space::Leftovers), format!("Delete {} of leftover temporary files", extra::size_text(leftovers))));
    }
    plan
}

fn examine_chats(p: &Paths, plan: &mut Plan) -> Res<()> {
    let c = core::open_ro(p)?;
    let hidden = extra::hidden(&c)?;
    if !hidden.titles.is_empty() {
        plan.fixes.push((Fix::Hidden, format!("Bring back {} hidden since the update to OpenCode 2", count(hidden.titles.len(), "older chat"))));
    }
    if !hidden.waiting.is_empty() {
        plan.needs_you.push(format!("OpenCode 2 has not opened the repositories of {} yet. Open those folders once, then run this again.", count(hidden.waiting.len(), "hidden chat")));
    }
    for m in core::missing_folders(&c)? {
        let what = if m.drive_missing { "is on a drive that is not connected" } else { "was moved or deleted. Choose where it is on the Missing folders page" };
        plan.needs_you.push(format!("{} ({}) {what}.", m.directory, count(m.titles.len(), "chat")));
    }
    let now = chrono::Local::now().timestamp_millis();
    if core::free_limit(&c, now)? != core::Limit::None {
        plan.needs_you.push(if core::is_version_1(&c) {
            "OpenCode 1 no longer supports the free models. Update to OpenCode 2.".into()
        } else {
            "The free usage limit is reached. The Overview shows when it ends; until then, pick a model from another provider.".into()
        });
    }
    for t in crate::usage::read(&c, now).unwrap_or_default().troubles {
        // The limit has its own line above; older or solved errors are on the Activity page.
        if !t.over && now - t.last < 24 * 3_600_000 && t.title != "Free usage limit" {
            plan.needs_you.push(format!("{} ({}): {}", t.title, t.model, t.advice));
        }
    }
    let empty = extra::measure_one(p, Space::Empty);
    if empty >= WORTH_SHRINKING {
        plan.fixes.push((Fix::Clean(Space::Empty), format!("Shrink the chat database by about {}, without removing chats", extra::size_text(empty))));
    }
    Ok(())
}

/// Runs every fix, even when one fails, and reports each. The hidden-chats fix makes the safety copy of the database.
pub fn repair(p: &Paths, plan: &Plan) -> Vec<(String, Res<String>)> {
    plan.fixes
        .iter()
        .map(|(fix, text)| {
            let result = match fix {
                Fix::Port(f) => core::fix_port(p, f),
                Fix::File(f) => extra::fix_file(p, f),
                Fix::Hidden => extra::unhide(p),
                Fix::Clean(kind) => extra::clean(p, *kind),
            };
            (text.clone(), result)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tests::{chat, setup, Fake};
    use crate::core::PortUse;
    use std::collections::HashMap;
    use std::fs;

    #[test]
    fn fixes_the_clear_cases_and_leaves_choices_to_the_user() {
        let p = setup("doctor");
        let healthy = Fake(HashMap::new(), 7);
        let plan = examine(&p, &healthy, |_| None);
        assert!(plan.fixes.is_empty() && plan.needs_you.is_empty(), "{plan:?}");

        let root = p.data.parent().unwrap().to_path_buf();
        fs::create_dir_all(root.join("proj")).unwrap();
        fs::create_dir_all(&p.desktop).unwrap();
        fs::create_dir_all(&p.temp).unwrap();
        for (id, dir) in [("a", root.join("proj")), ("b", root.join("gone"))] {
            chat(&p, "session", id, &core::db_dir(&dir));
            chat(&p, "session_v2", id, &core::db_dir(&dir));
        }
        rusqlite::Connection::open(p.db()).unwrap().execute("UPDATE session_v2 SET project_id='global'", []).unwrap();
        fs::write(p.config.join("service.json"), r#"{"port":50000}"#).unwrap();
        fs::write(p.config.join("opencode.json"), "{oops").unwrap();
        fs::write(p.desktop.join("opencode.global.dat"), "{broken").unwrap();
        fs::write(p.temp.join("opencode-wal-1.db"), "x").unwrap();
        let blocked = Fake(HashMap::from([(50000, PortUse::Reserved)]), 7);

        let plan = examine(&p, &blocked, |n| (n == "HTTP_PROXY").then(|| "http://p".into()));
        assert_eq!(plan.fixes().count(), 4, "{plan:?}");
        assert_eq!(plan.needs_you.len(), 3, "{plan:?}"); // settings mistake, proxy, missing folder
        let done = repair(&p, &plan);
        assert!(done.iter().all(|(_, r)| r.is_ok()), "{done:?}");

        let again = examine(&p, &blocked, |_| None);
        assert_eq!(again.fixes().count(), 0, "{again:?}");
        assert_eq!(fs::read_to_string(p.config.join("opencode.json")).unwrap(), "{oops");
    }

    #[test]
    fn never_writes_to_a_damaged_database() {
        let p = setup("doctor-damaged");
        fs::write(p.db(), vec![7; 9000]).unwrap();
        let plan = examine(&p, &Fake(HashMap::new(), 7), |_| None);
        assert!(plan.fixes.is_empty() && plan.needs_you[0].contains("damaged"), "{plan:?}");
    }
}
