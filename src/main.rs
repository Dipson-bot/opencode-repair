#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod core;
mod doctor;
mod extra;
mod look;
mod system;
mod usage;
mod window;

use crate::core::{count, Chat, Limit, MissingFolder, Paths, PortReport, PortUse, Res};
use crate::doctor::Plan;
use crate::extra::{size_text, BadFile, Backup, Hidden, Space};
use crate::look::{bullet, card, halves, main_button, row, BRAND, GOOD, WARN};
use crate::system::{Os, Proc};
use crate::usage::{Free, Usage};
use chrono::{Local, TimeZone};
use egui::{Color32, RichText};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How much of a chat to copy: about 15,000 tokens, which every current assistant accepts.
const HANDOFF: usize = 60_000;

type Work = Box<dyn FnOnce(&Paths) -> Res<String> + Send>;

enum Job {
    /// Look again at what may have changed.
    Refresh,
    Examine,
    Repair,
    Run(Work),
    /// Look for this text inside the chats.
    Find(String),
    /// Put the chat on the clipboard, for another assistant.
    Copy(Chat),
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
    usage: Usage,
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
        // Only statistics: an unknown database version must not hide the chats and repairs.
        usage: usage::read(&c, now()).unwrap_or_default(),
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
    /// The searched text, and where it was found.
    found: Option<(String, HashMap<String, String>)>,
    copy: Option<String>,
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
            Ok(Job::Find(text)) => {
                let result = core::search(&paths, &text);
                let mut s = shared.lock().unwrap();
                match result {
                    Ok(hits) => s.found = Some((text, hits)),
                    Err(e) => s.message = Some(Err(e)),
                }
            }
            Ok(Job::Copy(chat)) => {
                let result = core::handoff(&paths, &chat, HANDOFF);
                let mut s = shared.lock().unwrap();
                s.message = Some(result.map(|text| {
                    s.copy = Some(text);
                    format!("\"{}\" is copied. Paste it into any other assistant to carry on there.", chat.title)
                }));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Overview,
    Activity,
    Chats,
    Folders,
    Storage,
    Backups,
}

impl Tab {
    const ALL: [(Tab, &'static str); 6] =
        [(Tab::Overview, "Overview"), (Tab::Chats, "Chats"), (Tab::Activity, "Activity"), (Tab::Folders, "Missing folders"), (Tab::Storage, "Storage"), (Tab::Backups, "Backups")];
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
    /// When the search text last changed.
    typed: Option<Instant>,
    helpers: bool,
    confirm: Option<Confirm>,
    asian: look::Asian,
    titles_of: usize,
}

fn ago(at: i64) -> String {
    match (now() - at) / 60_000 {
        m if m < 2 => "just now".into(),
        m if m < 60 => format!("{m} minutes ago"),
        m if m < 48 * 60 => format!("{} ago", count(m as usize / 60, "hour")),
        m => format!("{} days ago", m / 1440),
    }
}

/// The last two parts of a folder say which project it is.
fn short(dir: &str) -> String {
    let parts: Vec<&str> = dir.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    if parts.len() > 2 { format!(".../{}", parts[parts.len() - 2..].join("/")) } else { dir.into() }
}

fn wait_text(ms: i64) -> String {
    let min = (ms.max(0) + 59_999) / 60_000;
    if min >= 60 { format!("{} h {} min", min / 60, min % 60) } else { format!("{min} min") }
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let paths = Paths::detect();
        let shared = Arc::new(Mutex::new(Shared { busy: true, ..Default::default() }));
        let (jobs, rx) = channel();
        let (p, s, ctx) = (paths.clone(), shared.clone(), ctx.clone());
        look::apply(&ctx);
        std::thread::spawn(move || worker(p, s, rx, ctx));
        App::with(paths, shared, jobs)
    }

    fn with(paths: Paths, shared: Arc<Mutex<Shared>>, jobs: Sender<Job>) -> Self {
        App { paths, shared, jobs, tab: Tab::Overview, search: String::new(), typed: None, helpers: false, confirm: None, asian: Default::default(), titles_of: 0 }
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
        let port_bad = snap.port.as_ref().map_or(true, |r| r.fix.as_ref().is_some_and(|f| f.change_port));
        let limited = snap.data.as_ref().as_ref().is_ok_and(|d| d.limit != Limit::None);

        let found = snap.data.as_ref().as_ref().map_or(1, |d| [limited, !d.hidden.titles.is_empty() || !d.hidden.waiting.is_empty(), !d.missing.is_empty()].iter().filter(|x| **x).count())
            + snap.bad_files.len()
            + usize::from(port_bad)
            + usize::from(snap.proxy);
        let title = match found {
            0 => "OpenCode looks healthy".to_string(),
            1 => "1 thing needs attention".to_string(),
            n => format!("{n} things need attention"),
        };
        if look::hero(ui, &title, "One click checks everything. You see the list before anything changes.", "Find and fix problems") {
            let _ = self.jobs.send(Job::Examine);
        }

        // Problems on the left, facts on the right. Without problems, the facts take both sides.
        halves(ui, |ui, half| match (half, found) {
            (0, 0) => self.status(ui, snap, port_bad, limited),
            (0, _) => self.problems(ui, snap, port_bad, limited),
            _ => {
                if let (Ok(d), false) = (&*snap.data, limited) {
                    self.free_card(ui, &d.usage.free);
                }
                if found > 0 {
                    self.status(ui, snap, port_bad, limited);
                }
                self.recent(ui, snap);
            }
        });
    }

    fn problems(&mut self, ui: &mut egui::Ui, snap: &Snapshot, port_bad: bool, limited: bool) {
        let running = !snap.procs.is_empty();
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

    }

    fn status(&mut self, ui: &mut egui::Ui, snap: &Snapshot, port_bad: bool, limited: bool) {
        let running = !snap.procs.is_empty();
        card(ui, Color32::GRAY, "Status", |ui| {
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
                    row(ui, GOOD, "Free models", "No usage limit right now.", |_| {});
                }
                let size = size_text(std::fs::metadata(self.paths.db()).map_or(0, |m| m.len()));
                row(ui, Color32::GRAY, "Chats", &format!("{} saved, {size} on disk", d.chats.len()), |ui| {
                    if ui.button("Storage").clicked() {
                        self.tab = Tab::Storage;
                    }
                });
                let last = snap.backups.first().map(|b| b.saved);
                let old = last.is_none_or(|t| now() - t > 14 * 86_400_000);
                row(ui, if old { WARN } else { GOOD }, "Last backup", &last.map_or("None yet".into(), ago), |ui| {
                    if ui.button("Back up now").clicked() {
                        self.run(save_backup);
                    }
                });
            }
        });
    }

    fn free_card(&mut self, ui: &mut egui::Ui, free: &Free) {
        if free.today == 0 && free.range.is_none() {
            return;
        }
        card(ui, Color32::GRAY, "Free models today", |ui| {
            ui.label(RichText::new(count(free.today, "answer")).size(24.0).strong());
            if let Some((low, high, times)) = free.range {
                let near = free.today >= low;
                look::meter(ui, free.today as f32 / high as f32, if near { WARN } else { BRAND });
                ui.label(format!("The last {times} times, the free limit came after {low} to {high} answers. OpenCode does not publish the exact number."));
                if near {
                    ui.label("You have reached that range, so it can come at any moment.");
                }
            }
            if let Some(at) = free.refill.and_then(|t| Local.timestamp_millis_opt(t).single()) {
                ui.label(RichText::new(format!("Starts again at {}.", at.format("%H:%M"))).weak());
            }
        });
    }

    /// The newest chats, one click away from another assistant.
    fn recent(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let Ok(d) = &*snap.data else { return };
        card(ui, Color32::GRAY, "Latest chats", |ui| {
            for c in d.chats.iter().filter(|c| !c.subagent && !c.archived).take(5) {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        self.copy_button(ui, c);
                        ui.label(RichText::new(ago(c.updated)).weak());
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(egui::Label::new(&c.title).truncate());
                        });
                    });
                });
            }
        });
    }

    fn copy_button(&self, ui: &mut egui::Ui, chat: &Chat) {
        if ui.button("Copy").on_hover_text("Copy this chat to carry on in another assistant").clicked() {
            let _ = self.jobs.send(Job::Copy(chat.clone()));
        }
    }

    fn activity(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let Ok(d) = &*snap.data else { return };
        let u = &d.usage;
        ui.label("Counted from the chats on this computer, with what helps when a model fails.");
        halves(ui, |ui, half| {
            if half == 0 {
                let total: usize = u.days.iter().map(|d| d.1).sum();
                card(ui, Color32::GRAY, &format!("{} in the last {} days", count(total, "answer"), usage::DAYS), |ui| {
                    let days: Vec<_> = u.days.iter().map(|(d, n)| (d.format("%-d").to_string(), format!("{}: {}", d.format("%A %-d %B"), count(*n, "answer")), *n)).collect();
                    look::bars(ui, &days);
                });
                self.free_card(ui, &u.free);
                if !u.models.is_empty() {
                    card(ui, Color32::GRAY, "Models you used", |ui| {
                        for m in u.models.iter().take(8) {
                            ui.horizontal(|ui| {
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if m.failed > 0 {
                                        ui.label(RichText::new(format!("{} failed", m.failed)).color(WARN));
                                    }
                                    ui.label(count(m.answers, "answer"));
                                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                        ui.add(egui::Label::new(RichText::new(&m.name).weak()).truncate());
                                    });
                                });
                            });
                        }
                    });
                }
            } else if u.troubles.is_empty() {
                card(ui, GOOD, "No errors", |ui| {
                    ui.label(format!("Every model answered without an error in the last {} days.", usage::DAYS));
                });
            } else {
                for t in &u.troubles {
                    card(ui, if t.over { Color32::GRAY } else { WARN }, t.title, |ui| {
                        let times = if t.count == 1 { "Once".into() } else { format!("{} times, last", t.count) };
                        ui.label(RichText::new(format!("{}. {times} {}.", t.model, ago(t.last))).weak());
                        ui.label(if t.over { "Solved: this model has answered since." } else { t.advice });
                    });
                }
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
        let found: Vec<_> = Space::ALL.into_iter().filter_map(|k| space.iter().find(|s| s.0 == k && s.1 > 0)).collect();
        halves(ui, |ui, half| {
            for &&(kind, bytes) in found.iter().skip(half).step_by(2) {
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
        });
    }

    fn backups(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let running = !snap.procs.is_empty();
        halves(ui, |ui, half| {
            if half == 0 {
                card(ui, Color32::GRAY, "Safety copy", |ui| {
                    let size = std::fs::metadata(self.paths.db()).map_or(0, |m| m.len());
                    ui.label(format!("Copies your chats, settings and logins ({}). Keep the copy private.", size_text(size)));
                    ui.horizontal_wrapped(|ui| {
                        if ui.add(main_button("Back up now")).clicked() {
                            self.run(save_backup);
                        }
                        if self.paths.output.is_dir() && ui.button("Open backups folder").clicked() {
                            self.run(|p| system::open(&p.output).map(|_| "Folder opened.".into()));
                        }
                    });
                });
            } else {
                card(ui, Color32::GRAY, "Is my chat database damaged?", |ui| {
                    ui.label("Worth a check after a crash or a full disk, or if you see \"database disk image is malformed\".");
                    if ui.button("Check for damage").clicked() {
                        self.run(extra::check_damage);
                    }
                });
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
                ui.add(egui::Label::new(format!("{}  ({}, {})", b.name, size_text(b.bytes), ago(b.saved))).truncate());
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
                ui.label("Keep working now: connect another provider in OpenCode, or copy the chat and continue it in another assistant.");
            }
            if ui.button("Carry on with a chat elsewhere").clicked() {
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
            ui.horizontal_wrapped(|ui| {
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
                        if ui.add(egui::Button::new(format!("Use {}", c.display())).wrap()).clicked() {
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

    fn chat_list(&mut self, ui: &mut egui::Ui, snap: &Snapshot, found: &Option<(String, HashMap<String, String>)>) {
        let Ok(d) = &*snap.data else { return };
        ui.label("Copy a chat to carry on in another assistant, or save it as a text file.");
        let find = self.search.trim().to_string();
        let field = egui::TextEdit::singleline(&mut self.search).hint_text("Search titles, folders and everything said in a chat").desired_width(f32::INFINITY);
        if ui.add(field.margin(egui::vec2(10.0, 8.0))).changed() {
            self.typed = Some(Instant::now());
        }
        // Reading every chat waits until the typing stops.
        if let Some(at) = self.typed {
            let rest = Duration::from_millis(400).saturating_sub(at.elapsed());
            if rest.is_zero() {
                self.typed = None;
                if find.chars().count() > 1 {
                    let _ = self.jobs.send(Job::Find(find.clone()));
                }
            } else {
                ui.ctx().request_repaint_after(rest);
            }
        }
        let inside = found.as_ref().filter(|f| f.0 == find).map(|f| &f.1);
        let small = find.to_lowercase();
        let named = |c: &Chat| c.title.to_lowercase().contains(&small) || c.directory.to_lowercase().contains(&small);
        let fits: Vec<&Chat> = d.chats.iter().filter(|c| named(c) || inside.is_some_and(|i| i.contains_key(&c.id))).collect();
        let helpers = fits.iter().filter(|c| c.subagent).count();
        let shown: Vec<&Chat> = fits.into_iter().filter(|c| self.helpers || !c.subagent).collect();
        ui.horizontal_wrapped(|ui| {
            let searching = find.chars().count() > 1 && inside.is_none();
            ui.label(RichText::new(format!("{}{}", count(shown.len(), "chat"), if searching { ", still searching..." } else { "" })).weak());
            if helpers > 0 {
                ui.checkbox(&mut self.helpers, format!("Show {} OpenCode started itself", count(helpers, "helper chat")));
            }
        });

        let width = ui.available_width();
        for (n, c) in shown.into_iter().enumerate() {
            let (area, _) = ui.allocate_exact_size(egui::vec2(width, 54.0), egui::Sense::hover());
            // Only the lines in view cost time, however long the list is.
            if !ui.is_rect_visible(area) {
                continue;
            }
            if n % 2 == 0 {
                ui.painter().rect_filled(area, 8, ui.visuals().faint_bg_color);
            }
            let inner = egui::UiBuilder::new().id_salt(&c.id).max_rect(area.shrink2(egui::vec2(12.0, 4.0))).layout(egui::Layout::right_to_left(egui::Align::Center));
            let mut line = ui.new_child(inner);
            if line.button("Save").on_hover_text("Save this chat as a text file").clicked() {
                let chat = c.clone();
                self.run(move |p| core::export(p, &chat).map(|f| format!("Chat saved: {}", f.display())));
            }
            self.copy_button(&mut line, c);
            if c.archived && line.add_enabled(snap.procs.is_empty(), egui::Button::new("Unarchive")).clicked() {
                let id = c.id.clone();
                self.run(move |p| ensure_closed().and_then(|_| extra::unarchive(p, &id)));
            }
            let kind = if c.archived {
                "  (archived)"
            } else if c.subagent {
                "  (helper)"
            } else {
                ""
            };
            let title = RichText::new(format!("{}{kind}", c.title)).strong();
            let quote = inside.and_then(|i| i.get(&c.id));
            let column = |ui: &mut egui::Ui, wide: f32, top: RichText, below: String| {
                ui.allocate_ui_with_layout(egui::vec2(wide, 44.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.set_width(wide);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.add(egui::Label::new(top).truncate());
                    ui.add(egui::Label::new(RichText::new(below).small().weak()).truncate());
                });
            };
            let room = line.available_width();
            line.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let when = core::fmt_time(c.updated);
                if room > 800.0 {
                    column(ui, room * 0.55 - 8.0, title, quote.cloned().unwrap_or_else(|| when.clone()));
                    column(ui, room * 0.45 - 8.0, RichText::new(short(&c.directory)), format!("{}{}", c.model, if quote.is_some() { format!("  |  {when}") } else { String::new() }));
                } else {
                    column(ui, room - 8.0, title, quote.cloned().unwrap_or_else(|| format!("{when}  |  {}", short(&c.directory))));
                }
            });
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
        let tall = (ui.ctx().content_rect().height() - 230.0).clamp(80.0, 520.0);
        // A box remembers its size, so each step gets its own; otherwise the short "Looking" box cuts off the result.
        let id = egui::Id::unique(("doctor", std::mem::discriminant(state)));
        look::dialog(ui.ctx(), id, 540.0, |ui| {
            // The buttons stay outside the scrolling part, so they are always in view.
            let list = |ui: &mut egui::Ui, body: &mut dyn FnMut(&mut egui::Ui)| {
                egui::ScrollArea::vertical().max_height(tall).min_scrolled_height(tall).show(ui, |ui| {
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
                    ui.horizontal_wrapped(|ui| {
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

fn save_backup(p: &Paths) -> Res<String> {
    core::backup(p).map(|d| format!("Backup saved: {}", d.display()))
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

        if let Some(text) = shared.copy.take() {
            ui.ctx().copy_text(text);
        }

        let missing = shared.snap.as_ref().and_then(|s| s.data.as_ref().as_ref().ok()).map_or(0, |d| d.missing.len());
        let pages = |ui: &mut egui::Ui, current: &mut Tab| {
            for (tab, name) in Tab::ALL {
                let mut item = egui::Button::selectable(*current == tab, name).min_size(egui::vec2(0.0, 34.0));
                if tab == Tab::Folders && missing > 0 {
                    item = item.right_text(RichText::new(missing.to_string()).color(WARN).strong());
                }
                if ui.add(item).clicked() {
                    *current = tab;
                }
            }
        };
        // A side bar would take a third of a narrow window, so the pages move to the top.
        if ui.available_width() < 720.0 {
            egui::Panel::top("pages-top").show(ui, |ui| {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    pages(ui, &mut self.tab);
                    if ui.add_enabled(!shared.busy, egui::Button::new("Check again")).clicked() {
                        self.run(|_| Ok("Checked just now.".into()));
                    }
                });
                ui.add_space(6.0);
            });
        } else {
            egui::Panel::left("pages").exact_size(190.0).resizable(false).show(ui, |ui| {
                ui.add_space(14.0);
                ui.label(RichText::new("OpenCode Repair").size(17.0).strong());
                ui.add_space(12.0);
                ui.with_layout(egui::Layout::top_down_justified(egui::Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    pages(ui, &mut self.tab);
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
        }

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

        let frame = egui::Frame::central_panel(ui.style()).inner_margin(egui::Margin::symmetric(if ui.available_width() < 600.0 { 12 } else { 24 }, 8));
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.add_space(8.0);
                // Fills the window. Only on very wide screens do the edges stay free, so lines remain readable.
                let spare = (ui.available_width() - 2000.0).max(0.0) / 2.0;
                let area = ui.available_rect_before_wrap().shrink2(egui::vec2(spare, 0.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
                if self.tab != Tab::Overview {
                    ui.heading(Tab::ALL.iter().find(|t| t.0 == self.tab).unwrap().1);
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
                            Tab::Chats => self.chat_list(ui, snap, &shared.found),
                            Tab::Activity => self.activity(ui, snap),
                            Tab::Storage => self.storage(ui, &shared.space, !snap.procs.is_empty()),
                            Tab::Backups => self.backups(ui, snap),
                        });
                    }
                }
                });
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
            println!("free models: {:?}", d.usage.free);
            d.usage.troubles.iter().filter(|t| !t.over).for_each(|t| println!("trouble: {} ({}, {} times)", t.title, t.model, t.count));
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
        .with_min_inner_size([420.0, 360.0])
        .with_icon(icon);
    window::run(view, App::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tests::{chat, msg, setup};
    use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};

    const SIZES: [(f32, f32); 9] = [(420.0, 360.0), (560.0, 700.0), (719.0, 500.0), (860.0, 700.0), (1100.0, 700.0), (1366.0, 720.0), (1902.0, 1142.0), (2560.0, 1400.0), (3840.0, 2100.0)];

    /// Text that sticks out of the area it is drawn in.
    fn cut_off(shape: &egui::Shape, clip: egui::Rect, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Vec(all) => all.iter().for_each(|s| cut_off(s, clip, out)),
            egui::Shape::Text(t) => {
                let r = t.visual_bounding_rect();
                if r.is_positive() && (r.right() > clip.right() + 1.0 || r.left() < clip.left() - 1.0) {
                    out.push(t.galley.text().to_string());
                }
            }
            _ => {}
        }
    }

    fn sample(name: &str, trouble: bool) -> App {
        let paths = setup(name);
        let root = paths.data.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(root.join("shop")).unwrap();
        let db = rusqlite::Connection::open(paths.db()).unwrap();
        let titles = ["Add a cart page", "Fix the login form", "Write the release notes for the next version, with every change since spring and a long title that does not fit", "Translate the settings page"];
        for n in 0..40 {
            let dir = root.join(if trouble && n % 9 == 8 { "a-project-with-a-long-name/that/was/moved/somewhere-else" } else { "shop" });
            chat(&paths, "session_v2", &format!("c{n}"), &core::db_dir(&dir));
            db.execute("UPDATE session_v2 SET title=?, time_updated=?, parent_id=?, path='' WHERE id=?", rusqlite::params![titles[n % 4], now() - n as i64 * 7_000_000, (n % 7 == 6).then_some("c0"), format!("c{n}")]).unwrap();
        }
        for n in 0..150i64 {
            let model = ["opencode/example-free", "example/some-provider/a-very-long-model-name-with-120b-parameters:free"][(n % 4 == 3) as usize].split_once('/').unwrap();
            let error = if trouble && n % 30 == 1 { r#","error":{"type":"provider.transport"}"# } else { "" };
            msg(&paths, "assistant", now() - n * n * 45_000, &format!(r#"{{"model":{{"providerID":"{}","id":"{}"}},"content":[]{error}}}"#, model.0, model.1));
        }
        for day in 1..4 {
            let end = now() / 86_400_000 * 86_400_000 - day * 86_400_000;
            msg(&paths, "assistant", end - 7_200_000, &format!(r#"{{"model":{{"providerID":"opencode","id":"example-free"}},"error":{{"type":"provider.free-limit","retryAfterMs":7200000}}}}"#));
        }
        if trouble {
            db.execute("UPDATE session_v2 SET project_id='global', path='x' WHERE id<'c2'", []).unwrap();
            std::fs::write(paths.config.join("opencode.json"), "{oops").unwrap();
        }
        let mut snap = snapshot(&paths, Arc::new(read_data(&paths)));
        snap.procs.clear();
        snap.proxy = trouble;
        if let Ok(p) = &mut snap.port {
            (p.usage, p.fix) = (PortUse::Free, None);
        }
        for n in 0..3 {
            snap.backups.push(Backup { file: "x.db".into(), name: format!("opencode-backup-20261224-12131{n}-716"), bytes: 188_000_000, saved: now() - 90_000_000 });
        }
        let space = Space::ALL.into_iter().zip([446_000_000, 5_000_000, 310_000_000, 0, 72_000_000]).collect();
        let shared = Shared { snap: Some(snap), space: Some(space), ..Default::default() };
        App::with(paths, Arc::new(Mutex::new(shared)), channel().0)
    }

    /// Draws the window without opening one. OPENCODE_REPAIR_PICTURES names a folder to keep the pictures in.
    fn draw(app: &mut App, name: &str, size: (f32, f32), theme: egui::Theme) -> Vec<String> {
        let ctx = egui::Context::default();
        look::apply(&ctx);
        ctx.set_theme(theme);
        let mut render = EguiSoftwareRender::new(ColorFieldOrder::Bgra).with_caching(false);
        let (w, h) = (size.0 as usize, size.1 as usize);
        let mut pixels = vec![[0u8; 4]; w * h];
        let mut cut = vec![];
        for pass in 0..3 {
            let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size.into())), focused: true, ..Default::default() };
            let mut out = ctx.run_ui(input, |ui| window::App::ui(app, ui));
            cut.clear();
            out.shapes.iter().for_each(|s| cut_off(&s.shape, s.clip_rect, &mut cut));
            pixels.fill([0; 4]);
            // Only the last pass is looked at; the others settle the layout.
            let shapes = if pass == 2 { ctx.tessellate(out.shapes, 1.0) } else { vec![] };
            render.render(&mut BufferMutRef::new(&mut pixels, w, h), &shapes, &out.textures_delta, 1.0);
            out.textures_delta.clear();
        }
        if let Ok(dir) = std::env::var("OPENCODE_REPAIR_PICTURES") {
            let mut file = format!("P6 {w} {h} 255\n").into_bytes();
            file.extend(pixels.iter().flat_map(|p| [p[2], p[1], p[0]]));
            std::fs::write(PathBuf::from(dir).join(format!("{name}-{w}.ppm")), file).unwrap();
        }
        cut.into_iter().map(|t| format!("{name} at {w}x{h}: {t}")).collect()
    }

    fn draw_all(name: &str, trouble: bool) {
        let mut app = sample(name, trouble);
        let mut cut = vec![];
        for size in SIZES {
            for (tab, name) in Tab::ALL {
                app.tab = tab;
                cut.extend(draw(&mut app, &format!("{name}-{trouble}"), size, egui::Theme::Dark));
            }
        }
        assert!(cut.is_empty(), "{cut:#?}");
    }

    #[test]
    fn every_page_fits_every_window_with_problems() {
        draw_all("pages-trouble", true);
    }

    #[test]
    fn every_page_fits_every_window_without_problems() {
        draw_all("pages-fine", false);
    }

    #[test]
    fn finds_and_copies_chats_in_the_background() {
        let app = sample("worker", false);
        msg(&app.paths, "user", now(), r#"{"text":"where is the blue whale"}"#);
        let (jobs, rx) = channel();
        let (p, s) = (app.paths.clone(), app.shared.clone());
        s.lock().unwrap().snap = None;
        std::thread::spawn(move || worker(p, s, rx, egui::Context::default()));
        let wait = |ready: &dyn Fn(&Shared) -> bool| {
            let start = Instant::now();
            while !ready(&app.shared.lock().unwrap()) {
                assert!(start.elapsed() < Duration::from_secs(20), "the background thread did not answer");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait(&|s| s.snap.is_some());
        jobs.send(Job::Find("Blue Whale".into())).unwrap();
        wait(&|s| s.found.is_some());
        assert_eq!(app.shared.lock().unwrap().found.as_ref().unwrap().1["s2"], "where is the blue whale");
        let c = rusqlite::Connection::open(app.paths.db()).unwrap();
        c.execute("UPDATE session_message SET session_id='c0'", []).unwrap();
        let Ok(d) = read_data(&app.paths) else { panic!() };
        jobs.send(Job::Copy(d.chats.iter().find(|c| c.id == "c0").unwrap().clone())).unwrap();
        wait(&|s| s.copy.is_some());
        assert!(app.shared.lock().unwrap().copy.as_ref().unwrap().contains("blue whale"));
    }

    #[test]
    fn boxes_keep_their_buttons_in_view() {
        let mut app = sample("boxes", true);
        let mut cut = vec![];
        for size in SIZES {
            let plan = doctor::examine(&app.paths, &Os, |_| None);
            app.shared.lock().unwrap().doctor = Doctor::Done(vec![("x".into(), Ok("A long result with a folder: ".to_string() + &"C:/some/long/folder/".repeat(12))); 6], plan.needs_you);
            cut.extend(draw(&mut app, "box", size, egui::Theme::Light));
        }
        assert!(cut.is_empty(), "{cut:#?}");
    }
}
