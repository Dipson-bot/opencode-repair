#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod core;
mod doctor;
mod extra;
mod look;
mod system;
mod window;

use crate::core::{count, Chat, Limit, MissingFolder, Paths, PortReport, PortUse, Res};
use crate::doctor::Plan;
use crate::extra::{size_text, BadFile, Backup, Hidden, Space};
use crate::look::{bullet, card, main_button, row, rows, GOOD, WARN};
use crate::system::{Os, Proc};
use chrono::{Local, TimeZone};
use egui::{Color32, RichText};
use std::path::PathBuf;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Work = Box<dyn FnOnce(&Paths) -> Res<String> + Send>;

enum Job {
    /// Look again at what may have changed.
    Refresh,
    Examine,
    Repair,
    Run(Work),
}

/// The "Find and fix problems" window.
#[derive(Default)]
enum Doctor {
    #[default]
    Closed,
    Looking,
    Found(Plan),
    Fixing(Plan),
    Done(Vec<(String, Res<String>)>, Vec<String>),
}

/// Everything the window shows, read in the background.
struct Snapshot {
    procs: Vec<Proc>,
    port: Res<PortReport>,
    data: Arc<Res<Data>>,
    bad_files: Vec<BadFile>,
    backups: Vec<Backup>,
    proxy: bool,
}

struct Data {
    limit: Limit,
    others: Vec<String>,
    chats: Vec<Chat>,
    missing: Vec<MissingFolder>,
    hidden: Hidden,
    version_1: bool,
}

fn now() -> i64 {
    Local::now().timestamp_millis()
}

fn read_data(p: &Paths) -> Res<Data> {
    let c = core::open_ro(p)?;
    Ok(Data {
        limit: core::free_limit(&c, now())?,
        others: core::other_providers(&c, now()),
        chats: core::chats(&c)?,
        missing: core::missing_folders(&c)?,
        hidden: extra::hidden(&c)?,
        version_1: core::is_version_1(&c),
    })
}

/// Changes when OpenCode saved something. Reading the chats again before that would only cost time.
fn db_stamp(p: &Paths) -> Vec<Option<(u64, std::time::SystemTime)>> {
    ["", "-wal"]
        .iter()
        .map(|tail| std::fs::metadata(format!("{}{tail}", p.db().display())).ok().and_then(|m| Some((m.len(), m.modified().ok()?))))
        .collect()
}

fn snapshot(p: &Paths, data: Arc<Res<Data>>) -> Snapshot {
    Snapshot {
        procs: system::running(),
        port: core::check_port(p, &Os),
        data,
        bad_files: extra::bad_files(p),
        backups: extra::backups(p),
        proxy: extra::proxy_problem(|n| std::env::var(n).ok()),
    }
}

#[derive(Default)]
struct Shared {
    snap: Option<Snapshot>,
    busy: bool,
    message: Option<Res<String>>,
    /// Counting files can take a while, so it happens only for the Storage page.
    space: Option<Vec<(Space, u64)>>,
    want_space: bool,
    doctor: Doctor,
    focused: bool,
}

fn worker(paths: Paths, shared: Arc<Mutex<Shared>>, jobs: std::sync::mpsc::Receiver<Job>, ctx: egui::Context) {
    let mut limited_until: Option<i64> = None;
    let mut data = Arc::new(Err(String::new()));
    let mut stamp = None;
    let mut read_at = 0;
    let mut again = true;
    loop {
        let (new, limit_over) = (db_stamp(&paths), limited_until.is_some_and(|t| now() >= t));
        // Folders can be renamed without OpenCode saving anything, hence the time limit.
        if again || limit_over || stamp.as_ref() != Some(&new) || now() - read_at > 300_000 {
            data = Arc::new(read_data(&paths));
            stamp = Some(new);
            read_at = now();
        }
        again = false;
        let snap = snapshot(&paths, data.clone());
        if let Some(t) = limited_until.filter(|t| now() >= *t) {
            limited_until = None;
            let free = !matches!(&*snap.data, Ok(d) if matches!(d.limit, Limit::Until(n) if n > t));
            if free {
                let _ = notify_rust::Notification::new()
                    .summary("OpenCode is free to use again")
                    .body("The free usage limit has ended. Your chats are where you left them.")
                    .show();
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
            }
        }
        if let Ok(Data { limit: Limit::Until(t), .. }) = &*snap.data {
            limited_until = Some(*t);
        }
        {
            let mut s = shared.lock().unwrap();
            s.snap = Some(snap);
            s.busy = false;
        }
        ctx.request_repaint();
        if std::mem::take(&mut shared.lock().unwrap().want_space) {
            let space = extra::measure(&paths);
            shared.lock().unwrap().space = Some(space);
            ctx.request_repaint();
        }

        // Nobody is looking while another window is in front; coming back checks at once.
        let pause = if shared.lock().unwrap().focused { 30_000 } else { 300_000 };
        let wait = limited_until.map_or(pause, |t| (t - now()).clamp(0, pause)) as u64;
        match jobs.recv_timeout(Duration::from_millis(wait)) {
            Ok(Job::Refresh) => {}
            Ok(Job::Examine) => {
                shared.lock().unwrap().doctor = Doctor::Looking;
                ctx.request_repaint();
                let plan = doctor::examine(&paths, &Os, |n| std::env::var(n).ok());
                shared.lock().unwrap().doctor = Doctor::Found(plan);
            }
            Ok(Job::Repair) => {
                let Doctor::Fixing(plan) = std::mem::take(&mut shared.lock().unwrap().doctor) else { continue };
                shared.lock().unwrap().doctor = Doctor::Fixing(Plan::default());
                ctx.request_repaint();
                let closed = if system::running().is_empty() { Ok(String::new()) } else { system::close_opencode() };
                let done = match closed {
                    Ok(_) => doctor::repair(&paths, &plan),
                    Err(e) => vec![("Close OpenCode".into(), Err(e))],
                };
                let mut s = shared.lock().unwrap();
                s.doctor = Doctor::Done(done, plan.needs_you);
                s.want_space |= s.space.is_some();
                again = true;
            }
            Ok(Job::Run(job)) => {
                shared.lock().unwrap().busy = true;
                ctx.request_repaint();
                let result = job(&paths);
                again = true;
                let mut s = shared.lock().unwrap();
                s.message = Some(result);
                s.want_space |= s.space.is_some();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Overview,
    Folders,
    Chats,
    Storage,
    Backups,
}

struct Confirm {
    title: &'static str,
    text: String,
    button: &'static str,
    job: Work,
}

struct App {
    paths: Paths,
    shared: Arc<Mutex<Shared>>,
    jobs: Sender<Job>,
    tab: Tab,
    search: String,
    confirm: Option<Confirm>,
    asian: look::Asian,
    titles_of: usize,
}

fn wait_text(ms: i64) -> String {
    let min = (ms.max(0) + 59_999) / 60_000;
    if min >= 60 { format!("{} h {} min", min / 60, min % 60) } else { format!("{min} min") }
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        look::apply(ctx);
        let paths = Paths::detect();
        let shared = Arc::new(Mutex::new(Shared { busy: true, ..Default::default() }));
        let (jobs, rx) = channel();
        let (p, s, ctx) = (paths.clone(), shared.clone(), ctx.clone());
        std::thread::spawn(move || worker(p, s, rx, ctx));
        App { paths, shared, jobs, tab: Tab::Overview, search: String::new(), confirm: None, asian: Default::default(), titles_of: 0 }
    }

    fn run(&self, job: impl FnOnce(&Paths) -> Res<String> + Send + 'static) {
        let _ = self.jobs.send(Job::Run(Box::new(job)));
    }

    fn ask_close(&mut self) {
        self.confirm = Some(Confirm {
            title: "Close OpenCode?",
            text: "Any answer it is writing right now stops. Your saved chats are not affected.".into(),
            button: "Close OpenCode",
            job: Box::new(|_| system::close_opencode()),
        });
    }

    /// Problems first, then the things that are fine.
    fn overview(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let running = !snap.procs.is_empty();
        let port_bad = snap.port.as_ref().map_or(true, |r| r.fix.as_ref().is_some_and(|f| f.change_port));
        let limited = snap.data.as_ref().as_ref().is_ok_and(|d| d.limit != Limit::None);

        let found = snap.data.as_ref().as_ref().map_or(1, |d| [limited, !d.hidden.titles.is_empty() || !d.hidden.waiting.is_empty(), !d.missing.is_empty()].iter().filter(|x| **x).count())
            + snap.bad_files.len()
            + usize::from(port_bad)
            + usize::from(snap.proxy);
        ui.heading(match found {
            0 => "OpenCode looks healthy".to_string(),
            1 => "1 thing needs attention".to_string(),
            n => format!("{n} things need attention"),
        });
        ui.label(RichText::new("Something wrong and you don't know what? One click checks everything. You see the list before anything changes.").weak());
        if ui.add(main_button("Find and fix problems").min_size(egui::vec2(200.0, 38.0))).clicked() {
            let _ = self.jobs.send(Job::Examine);
        }
        ui.add_space(10.0);

        if port_bad {
            self.port_card(ui, &snap.port, running);
        }
        match &*snap.data {
            Err(err) => card(ui, WARN, "Your chats could not be read", |ui| {
                ui.label(err);
                ui.label("If OpenCode is installed and used on this computer, check the Backups page.");
            }),
            Ok(d) => {
                if limited {
                    self.limit_card(ui, d);
                }
                self.hidden_card(ui, &d.hidden, running);
                if !d.missing.is_empty() {
                    card(ui, WARN, "Some chats lost their folder", |ui| {
                        ui.label(format!("{} no longer where OpenCode expects {}.", if d.missing.len() == 1 { "1 project folder is".into() } else { format!("{} project folders are", d.missing.len()) }, if d.missing.len() == 1 { "it" } else { "them" }));
                        if ui.button("Fix them").clicked() {
                            self.tab = Tab::Folders;
                        }
                    });
                }
            }
        }
        for bad in &snap.bad_files {
            self.bad_file_card(ui, bad, running);
        }
        if snap.proxy {
            card(ui, WARN, "Your proxy setting can block OpenCode's own server", |ui| {
                ui.label("OpenCode then says its port is already in use, or never starts. Add 127.0.0.1 and localhost to the NO_PROXY environment variable, then sign in again. Ranges such as 127.0.0.1/8 do not work.");
            });
        }

        ui.label(RichText::new("Status").strong());
        rows(ui, |ui| {
            if running {
                let mb = snap.procs.iter().map(|p| p.memory).sum::<u64>() / 1_000_000;
                row(ui, GOOD, "OpenCode", &format!("Running, using {mb} MB of memory. Slow or frozen? Close and reopen it."), |ui| {
                    if ui.button("Close OpenCode").clicked() {
                        self.ask_close();
                    }
                });
            } else {
                row(ui, Color32::GRAY, "OpenCode", "Closed", |ui| {
                    if let Some(app) = system::desktop_app() {
                        if ui.button("Open OpenCode").clicked() {
                            self.run(move |_| system::open(&app).map(|_| "Starting OpenCode.".into()));
                        }
                    }
                });
            }
            if let (Ok(r), false) = (&snap.port, port_bad) {
                let state = if r.usage == PortUse::OpenCode { "in use by OpenCode" } else { "free" };
                row(ui, GOOD, "Local server", &format!("Port {} is {state}", r.port), |ui| {
                    if r.usage == PortUse::OpenCode && r.stale_record {
                        ui.label("Close and reopen OpenCode");
                    } else if let (Some(fix), false) = (&r.fix, running) {
                        let fix = fix.clone();
                        let hint = "Normal after closing OpenCode. Use this only if OpenCode won't start its local server.";
                        if ui.button("Clear old record").on_hover_text(hint).clicked() {
                            self.run(move |p| ensure_closed().and_then(|_| core::fix_port(p, &fix)));
                        }
                    }
                });
            }
            if let Ok(d) = &*snap.data {
                if !limited {
                    row(ui, GOOD, "Free models", "No usage limit right now. If you hit one, the time left shows here.", |_| {});
                }
                let size = size_text(std::fs::metadata(self.paths.db()).map_or(0, |m| m.len()));
                row(ui, Color32::GRAY, "Chats", &format!("{} saved, {size} on disk", d.chats.len()), |ui| {
                    if ui.button("Storage").clicked() {
                        self.tab = Tab::Storage;
                    }
                });
            }
        });
    }

    fn hidden_card(&mut self, ui: &mut egui::Ui, h: &Hidden, running: bool) {
        if h.titles.is_empty() && h.waiting.is_empty() {
            return;
        }
        card(ui, WARN, "Older chats are hidden from their project", |ui| {
            if !h.titles.is_empty() {
                ui.label(format!("{} from before OpenCode 2: saved, but missing from the project's list.", count(h.titles.len(), "chat")));
                ui.collapsing("See which", |ui| h.titles.iter().for_each(|t| drop(ui.label(t))));
                if self.fix_button(ui, running, "Bring them back") {
                    self.run(|p| ensure_closed().and_then(|_| extra::unhide(p)));
                }
            }
            if !h.waiting.is_empty() {
                ui.label(format!("OpenCode 2 has not opened the repositories of {} yet. Open those folders once in OpenCode, then check again.", count(h.waiting.len(), "chat")));
            }
        });
    }

    fn bad_file_card(&mut self, ui: &mut egui::Ui, bad: &BadFile, running: bool) {
        card(ui, WARN, "A settings file is damaged", |ui| {
            ui.label(bad.file.display().to_string());
            ui.label(format!("Problem: {}", bad.problem));
            if bad.ours_to_fix {
                ui.label("This can cause a white screen, or settings that never save.");
                let b = bad.clone();
                if self.fix_button(ui, running, "Repair it") {
                    self.run(move |p| ensure_closed().and_then(|_| extra::fix_file(p, &b)));
                }
            } else {
                ui.label("OpenCode may not start, or may ignore your settings. Usually a comma or quote is missing just before that line.");
                let dir = bad.file.parent().unwrap().to_path_buf();
                if ui.button("Open its folder").clicked() {
                    self.run(move |_| system::open(&dir).map(|_| "Folder opened.".into()));
                }
            }
        });
    }

    /// A button that needs OpenCode closed, and says so.
    fn fix_button(&self, ui: &mut egui::Ui, running: bool, text: &str) -> bool {
        if running {
            ui.label("Close OpenCode first.");
        }
        ui.add_enabled(!running, egui::Button::new(text)).clicked()
    }

    fn storage(&mut self, ui: &mut egui::Ui, space: &Option<Vec<(Space, u64)>>, running: bool) {
        ui.label("What OpenCode keeps on this computer that you can free up. Your chats are never deleted here.");
        let Some(space) = space else {
            ui.label(RichText::new("Please wait...").weak());
            return;
        };
        if space.iter().all(|s| s.1 == 0) {
            ui.label("Nothing to free up.");
        }
        for kind in Space::ALL {
            let bytes = space.iter().find(|s| s.0 == kind).map_or(0, |s| s.1);
            if bytes == 0 {
                continue;
            }
            let (title, about, action) = kind.text();
            let big = bytes > 200_000_000;
            card(ui, if big { WARN } else { Color32::GRAY }, &format!("{title}: {}", size_text(bytes)), |ui| {
                ui.label(about);
                if self.fix_button(ui, running, action) {
                    self.confirm = Some(Confirm {
                        title: "Free up space?",
                        text: format!("{title}, {}.\n\n{about}", size_text(bytes)),
                        button: action,
                        job: Box::new(move |p| ensure_closed().and_then(|_| extra::clean(p, kind))),
                    });
                }
            });
        }
    }

    fn backups(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let running = !snap.procs.is_empty();
        card(ui, Color32::GRAY, "Safety copy", |ui| {
            let size = std::fs::metadata(self.paths.db()).map_or(0, |m| m.len());
            ui.label(format!("Copies your chats, settings and logins ({}). Keep the copy private.", size_text(size)));
            ui.horizontal(|ui| {
                if ui.add(main_button("Back up now")).clicked() {
                    self.run(|p| core::backup(p).map(|d| format!("Backup saved: {}", d.display())));
                }
                if self.paths.output.is_dir() && ui.button("Open backups folder").clicked() {
                    self.run(|p| system::open(&p.output).map(|_| "Folder opened.".into()));
                }
            });
        });
        card(ui, Color32::GRAY, "Is my chat database damaged?", |ui| {
            ui.label("Worth a check after a crash or a full disk, or if you see \"database disk image is malformed\".");
            if ui.button("Check for damage").clicked() {
                self.run(extra::check_damage);
            }
        });
        if snap.backups.is_empty() {
            return;
        }
        ui.label("Restore a copy. Your current chats move to the backups folder first.");
        for b in &snap.backups {
            ui.horizontal(|ui| {
                if ui.add_enabled(!running, egui::Button::new("Restore")).clicked() {
                    let file = b.file.clone();
                    self.confirm = Some(Confirm {
                        title: "Restore this backup?",
                        text: format!("{}\n\nChats made after it was saved disappear from OpenCode. They stay in the backups folder.", b.name),
                        button: "Restore backup",
                        job: Box::new(move |p| ensure_closed().and_then(|_| extra::restore(p, &file))),
                    });
                }
                ui.label(format!("{}  ({})", b.name, size_text(b.bytes)));
            });
        }
        if running {
            ui.label("Close OpenCode to restore.");
        }
    }

    fn limit_card(&mut self, ui: &mut egui::Ui, d: &Data) {
        card(ui, WARN, "Free usage limit reached", |ui| {
            if let Limit::Until(t) = d.limit {
                ui.label(RichText::new(format!("Works again in {}", wait_text(t - now()))).size(26.0).strong());
                if let Some(at) = Local.timestamp_millis_opt(t).single() {
                    ui.label(format!("That is {}. Leave this window open or minimised to get a notification.", at.format("%A %H:%M")));
                }
                ui.ctx().request_repaint_after(Duration::from_secs(30));
            } else {
                ui.label("OpenCode did not say when it ends. It usually passes within a day.");
            }
            if d.version_1 {
                ui.label(RichText::new("You use OpenCode 1, which no longer supports the free models. Update to OpenCode 2 from opencode.ai.").strong());
            }
            ui.label("OpenCode counts this on its own servers, so no app on this computer can clear it early.");
            if !d.others.is_empty() {
                ui.label(format!("Keep working now: pick a model from {} in OpenCode. These answered recently.", d.others.join(", ")));
            } else {
                ui.label("Keep working now: connect another provider in OpenCode, or save the chat and continue it elsewhere.");
            }
            if ui.button("Save a chat to a file").clicked() {
                self.tab = Tab::Chats;
            }
        });
    }

    fn port_card(&mut self, ui: &mut egui::Ui, port: &Res<PortReport>, running: bool) {
        let r = match port {
            Ok(r) => r,
            Err(err) => {
                return card(ui, WARN, "Server settings could not be read", |ui| {
                    ui.label(err);
                })
            }
        };
        let Some(fix) = &r.fix else { return };
        card(ui, WARN, "OpenCode may fail to start its local server", |ui| {
            match &r.usage {
                PortUse::Reserved => ui.label(format!("Port {} is reserved by Windows, although nothing uses it.", r.port)),
                PortUse::Other(who) => ui.label(format!("Port {} is taken by {who}.", r.port)),
                _ => ui.label(format!("OpenCode is tied to the old port {}, which Windows often reserves after a restart.", r.port)),
            };
            ui.label(match fix.new_port {
                Some(n) => format!("The fix moves OpenCode to port {n}. Nothing else changes."),
                None => "The fix removes only the saved port. Your models, password and chats stay.".into(),
            });
            let fix = fix.clone();
            if self.fix_button(ui, running, "Fix the port problem") {
                self.run(move |p| ensure_closed().and_then(|_| core::fix_port(p, &fix)));
            }
        });
    }

    fn folders(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let Ok(d) = &*snap.data else { return };
        let running = !snap.procs.is_empty();
        if d.missing.is_empty() {
            card(ui, GOOD, "Every chat has its folder", |ui| {
                ui.label("If you rename or move a project folder, its chats show up here so you can reconnect them.");
            });
            return;
        }
        ui.label("OpenCode can't open these chats because their folder is gone. Choose where the project is now.");
        if running {
            ui.horizontal(|ui| {
                ui.colored_label(WARN, "Close OpenCode before fixing chats, or it may undo the change.");
                if ui.button("Close OpenCode").clicked() {
                    self.ask_close();
                }
            });
        }
        for m in &d.missing {
            card(ui, WARN, &m.directory, |ui| {
                let more = m.titles.len().saturating_sub(3);
                ui.label(format!(
                    "{}: {}{}",
                    count(m.titles.len(), "chat"),
                    m.titles[..m.titles.len().min(3)].join(", "),
                    if more > 0 { format!(" and {more} more") } else { String::new() }
                ));
                if m.drive_missing {
                    ui.label("The whole drive is missing. Connect it first; the chats then work without a fix.");
                }
                ui.add_enabled_ui(!running, |ui| {
                    for c in m.candidates.iter().take(5) {
                        if ui.button(format!("Use {}", c.display())).clicked() {
                            self.ask_repoint(&m.directory, c.clone());
                        }
                    }
                    if ui.button("Choose folder...").clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            self.ask_repoint(&m.directory, dir);
                        }
                    }
                });
            });
        }
    }

    fn ask_repoint(&mut self, old: &str, new: PathBuf) {
        let old = old.to_string();
        self.confirm = Some(Confirm {
            title: "Reconnect these chats?",
            text: format!("From: {old}\nTo: {}\n\nA safety copy is made first.", new.display()),
            button: "Reconnect",
            job: Box::new(move |p| ensure_closed().and_then(|_| core::repoint(p, &old, &new))),
        });
    }

    fn chat_list(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let Ok(d) = &*snap.data else { return };
        ui.label("Save a chat as a text file to read it or continue it in another assistant.");
        ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Search by title or folder").desired_width(f32::INFINITY));
        let find = self.search.to_lowercase();
        let mut shown = 0;
        egui::Grid::new("chats").striped(true).num_columns(3).min_col_width(60.0).show(ui, |ui| {
            for c in d.chats.iter().filter(|c| c.title.to_lowercase().contains(&find) || c.directory.to_lowercase().contains(&find)) {
                shown += 1;
                if ui.button("Save").clicked() {
                    let chat = c.clone();
                    self.run(move |p| core::export(p, &chat).map(|f| format!("Chat saved: {}", f.display())));
                }
                if c.archived && ui.add_enabled(snap.procs.is_empty(), egui::Button::new("Unarchive")).clicked() {
                    let id = c.id.clone();
                    self.run(move |p| ensure_closed().and_then(|_| extra::unarchive(p, &id)));
                } else if !c.archived {
                    ui.label(core::fmt_time(c.updated));
                }
                ui.vertical(|ui| {
                    let kind = if c.archived {
                        "  (archived)"
                    } else if c.subagent {
                        "  (helper sub-chat)"
                    } else {
                        ""
                    };
                    ui.add(egui::Label::new(RichText::new(format!("{}{kind}", c.title)).strong()).truncate());
                    ui.add(egui::Label::new(RichText::new(format!("{}  |  {}", c.directory, c.model)).small().weak()).truncate());
                });
                ui.end_row();
            }
        });
        if shown == 0 {
            ui.label("No chats match.");
        }
    }
}

impl App {
    fn doctor(&mut self, ui: &mut egui::Ui, state: &mut Doctor, running: bool) {
        if matches!(state, Doctor::Closed) {
            return;
        }
        let mut close = false;
        let mut start = false;
        // A box remembers its size, so each step gets its own; otherwise the short "Looking" box cuts off the result.
        let id = egui::Id::unique(("doctor", std::mem::discriminant(state)));
        look::dialog(ui.ctx(), id, 540.0, |ui| {
            // The buttons stay outside the scrolling part, so they are always in view.
            let list = |ui: &mut egui::Ui, body: &mut dyn FnMut(&mut egui::Ui)| {
                egui::ScrollArea::vertical().max_height(380.0).min_scrolled_height(380.0).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    body(ui);
                });
                ui.add_space(8.0);
            };
            match state {
                Doctor::Closed => {}
                Doctor::Looking => {
                    ui.heading("Looking for problems...");
                    ui.label(RichText::new("Checking chats, settings, the server port and disk space.").weak());
                }
                Doctor::Fixing(_) => {
                    ui.heading("Fixing...");
                    ui.label(RichText::new("A large chat database can take a minute. Please keep this window open.").weak());
                }
                Doctor::Found(plan) => {
                    let any = plan.fixes().next().is_some();
                    ui.heading(match (any, plan.needs_you.is_empty()) {
                        (true, _) => "This can be fixed now",
                        (false, true) => "No problems found",
                        (false, false) => "Nothing left to fix automatically",
                    });
                    list(ui, &mut |ui| {
                        plan.fixes().for_each(|t| bullet(ui, GOOD, t));
                        needs_you(ui, &plan.needs_you);
                    });
                    if any && running {
                        ui.label("OpenCode will be closed first. Any answer it is writing right now stops.");
                    }
                    ui.horizontal(|ui| {
                        if any {
                            start = ui.add(main_button(if running { "Close OpenCode and fix" } else { "Fix these" })).clicked();
                        }
                        close = ui.button(if any { "Not now" } else { "Done" }).clicked();
                    });
                }
                Doctor::Done(done, left) => {
                    ui.heading(if done.iter().all(|(_, r)| r.is_ok()) { "Done" } else { "Some fixes did not work" });
                    list(ui, &mut |ui| {
                        for (_, result) in done.iter() {
                            match result {
                                Ok(t) => bullet(ui, GOOD, t),
                                Err(t) => bullet(ui, WARN, t),
                            }
                        }
                        needs_you(ui, left);
                    });
                    ui.horizontal(|ui| {
                        if let Some(app) = system::desktop_app() {
                            if ui.add(main_button("Open OpenCode")).clicked() {
                                self.run(move |_| system::open(&app).map(|_| "Starting OpenCode.".into()));
                                close = true;
                            }
                        }
                        close |= ui.button("Close").clicked();
                    });
                }
            }
        });
        if start {
            if let Doctor::Found(plan) = std::mem::take(state) {
                *state = Doctor::Fixing(plan);
                let _ = self.jobs.send(Job::Repair);
            }
        } else if close {
            *state = Doctor::Closed;
        }
    }
}

fn needs_you(ui: &mut egui::Ui, items: &[String]) {
    if !items.is_empty() {
        ui.add_space(6.0);
        ui.label(RichText::new("This needs you").strong());
        items.iter().for_each(|t| bullet(ui, WARN, t));
    }
}

/// The window can be up to 30 s behind, so writes check again.
fn ensure_closed() -> Res<()> {
    if system::running().is_empty() { Ok(()) } else { Err("OpenCode is running. Close it first; nothing was changed.".into()) }
}

impl window::App for App {
    fn ui(&mut self, ui: &mut egui::Ui) {
        let shared = self.shared.clone();
        let mut shared = shared.lock().unwrap();
        let focused = ui.input(|i| i.focused);
        if focused && !std::mem::replace(&mut shared.focused, focused) {
            let _ = self.jobs.send(Job::Refresh);
        }
        shared.focused = focused;

        if let Some(Ok(d)) = shared.snap.as_ref().map(|s| &*s.data) {
            // Looking through the titles is only needed when the chats were read again.
            if self.titles_of != d.chats.as_ptr() as usize {
                self.titles_of = d.chats.as_ptr() as usize;
                let asian = look::Asian::needed(d.chats.iter().flat_map(|c| [c.title.as_str(), c.directory.as_str()]));
                if asian != self.asian {
                    self.asian = asian;
                    look::fonts(ui.ctx(), asian);
                }
            }
        }

        egui::Panel::left("pages").exact_size(178.0).resizable(false).show(ui, |ui| {
            ui.add_space(14.0);
            ui.label(RichText::new("OpenCode Repair").size(17.0).strong());
            ui.add_space(12.0);
            let missing = shared.snap.as_ref().and_then(|s| s.data.as_ref().as_ref().ok()).map_or(0, |d| d.missing.len());
            ui.with_layout(egui::Layout::top_down_justified(egui::Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                for (tab, name) in [(Tab::Overview, "Overview"), (Tab::Chats, "Chats"), (Tab::Folders, "Missing folders"), (Tab::Storage, "Storage"), (Tab::Backups, "Backups")] {
                    let mut item = egui::Button::selectable(self.tab == tab, name).min_size(egui::vec2(0.0, 34.0));
                    if tab == Tab::Folders && missing > 0 {
                        item = item.right_text(RichText::new(missing.to_string()).color(WARN).strong());
                    }
                    if ui.add(item).clicked() {
                        self.tab = tab;
                    }
                }
            });
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.add_space(10.0);
                ui.label(RichText::new(concat!("Version ", env!("CARGO_PKG_VERSION"))).small().weak());
                if shared.busy {
                    ui.label(RichText::new("Checking...").weak());
                } else if ui.button("Check again").clicked() {
                    self.run(|_| Ok("Checked just now.".into()));
                }
            });
        });

        if self.tab == Tab::Storage && shared.space.is_none() && !shared.want_space && !shared.busy {
            shared.want_space = true;
            let _ = self.jobs.send(Job::Refresh);
        }

        let mut dismiss = false;
        if let Some(m) = &shared.message {
            egui::Panel::bottom("message").show(ui, |ui| {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    dismiss = ui.button("OK").clicked();
                    match m {
                        Ok(t) => ui.colored_label(GOOD, t),
                        Err(t) => ui.colored_label(WARN, t),
                    };
                });
                ui.add_space(6.0);
            });
        }
        if dismiss {
            shared.message = None;
        }

        let frame = egui::Frame::central_panel(ui.style()).inner_margin(egui::Margin::symmetric(24, 8));
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.add_space(8.0);
                // Long lines are hard to read on wide windows.
                ui.set_max_width(ui.available_width().min(760.0));
                if self.tab != Tab::Overview {
                    ui.heading(match self.tab {
                        Tab::Chats => "Chats",
                        Tab::Folders => "Missing folders",
                        Tab::Storage => "Storage",
                        _ => "Backups",
                    });
                }
                let busy = shared.busy;
                match &shared.snap {
                    None => {
                        ui.label("Looking at OpenCode...");
                    }
                    Some(snap) => {
                        ui.add_enabled_ui(!busy, |ui| match self.tab {
                            Tab::Overview => self.overview(ui, snap),
                            Tab::Folders => self.folders(ui, snap),
                            Tab::Chats => self.chat_list(ui, snap),
                            Tab::Storage => self.storage(ui, &shared.space, !snap.procs.is_empty()),
                            Tab::Backups => self.backups(ui, snap),
                        });
                    }
                }
            });
        });

        let running = shared.snap.as_ref().is_some_and(|s| !s.procs.is_empty());
        self.doctor(ui, &mut shared.doctor, running);

        if let Some(c) = self.confirm.take() {
            let mut choice = None;
            let modal = look::dialog(ui.ctx(), egui::Id::unique("confirm"), 440.0, |ui| {
                ui.heading(c.title);
                ui.label(&c.text);
                ui.horizontal(|ui| {
                    if ui.add(main_button(c.button)).clicked() {
                        choice = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        choice = Some(false);
                    }
                });
            });
            match choice {
                Some(true) => drop(self.jobs.send(Job::Run(c.job))),
                Some(false) => {}
                None if modal.should_close() => {}
                None => self.confirm = Some(c),
            }
        }
    }
}

/// `opencode-repair --check` prints what the window would show, for support and automated tests.
fn print_check(p: &Paths) {
    let s = snapshot(p, Arc::new(read_data(p)));
    println!("running parts: {}", s.procs.len());
    match s.port {
        Ok(r) => println!("port: {} {:?}, fix: {:?}", r.port, r.usage, r.fix),
        Err(e) => println!("port: {e}"),
    }
    match &*s.data {
        Ok(d) => {
            println!("limit: {:?}, other providers: {}", d.limit, d.others.join(", "));
            println!("chats: {}, missing folders: {}", d.chats.len(), d.missing.len());
            println!("hidden: {}, waiting: {}", d.hidden.titles.len(), d.hidden.waiting.len());
        }
        Err(e) => println!("chats: {e}"),
    }
    println!("damaged settings: {:?}, proxy problem: {}, backups: {}", s.bad_files, s.proxy, s.backups.len());
    for (kind, bytes) in extra::measure(p) {
        println!("{}: {}", kind.text().0, size_text(bytes));
    }
}

/// `opencode-repair --fix` does what the "Find and fix problems" button does, for computers without a desktop.
fn fix_from_terminal(p: &Paths) -> Res<()> {
    ensure_closed()?;
    let plan = doctor::examine(p, &Os, |n| std::env::var(n).ok());
    let done = doctor::repair(p, &plan);
    let mut failed = 0;
    for (what, result) in &done {
        match result {
            Ok(t) => println!("fixed: {t}"),
            Err(e) => {
                println!("FAILED: {what}: {e}");
                failed += 1;
            }
        }
    }
    plan.needs_you.iter().for_each(|t| println!("needs you: {t}"));
    if done.is_empty() && plan.needs_you.is_empty() {
        println!("No problems found.");
    }
    if failed == 0 { Ok(()) } else { Err(format!("{} did not work", count(failed, "fix").replace("fixs", "fixes"))) }
}

fn main() -> Res<()> {
    if std::env::args().any(|a| a == "--check") {
        print_check(&Paths::detect());
        return Ok(());
    }
    if std::env::args().any(|a| a == "--fix") {
        return fix_from_terminal(&Paths::detect());
    }
    let icon = egui::IconData { rgba: include_bytes!("../assets/icon-64.rgba").to_vec(), width: 64, height: 64 };
    let view = egui::ViewportBuilder::default()
        .with_title("OpenCode Repair")
        .with_inner_size([860.0, 700.0])
        .with_min_inner_size([560.0, 400.0])
        .with_icon(icon);
    window::run(view, App::new)
}
