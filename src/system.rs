//! Running programs, ports and opening things: the parts that touch the operating system.

use crate::core::{can_bind, PortUse, Res, System};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, Signal};

pub struct Os;

#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: u32,
    pub name: String,
    pub memory: u64,
}

/// The desktop app, the terminal version and the background service. Linux cuts names to 15 letters.
/// macOS adds "OpenCode Helper (...)" for the desktop app's windows.
fn is_opencode(name: &str) -> bool {
    let n = name.to_lowercase();
    let n = n.strip_suffix(".exe").unwrap_or(&n);
    matches!(n, "opencode" | "opencode-cli" | "opencode-pty" | "opencode-desktop" | "opencode-deskto" | "opencode beta")
        || n.starts_with("opencode helper")
}

fn scan() -> sysinfo::System {
    let mut sys = sysinfo::System::new().expect("this system does not let the app list running programs");
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().with_memory().without_tasks());
    sys
}

fn matching(sys: &sysinfo::System) -> Vec<Pid> {
    sys.processes().iter().filter(|(_, p)| is_opencode(&p.name().to_string_lossy())).map(|(pid, _)| *pid).collect()
}

pub fn running() -> Vec<Proc> {
    let sys = scan();
    let mut list: Vec<Proc> =
        matching(&sys).iter().map(|p| (p, &sys.processes()[p])).map(|(pid, p)| Proc { pid: pid.as_u32(), name: p.name().to_string_lossy().into_owned(), memory: p.memory() }).collect();
    list.sort_by_key(|p| p.pid);
    list
}

/// Closes OpenCode and everything it started (a stuck command would otherwise live on).
pub fn close_opencode() -> Res<String> {
    let sys = scan();
    let mut pids = matching(&sys);
    if pids.is_empty() {
        return Ok("OpenCode is not running.".into());
    }
    let mut i = 0;
    while i < pids.len() {
        for (pid, p) in sys.processes() {
            if p.parent() == Some(pids[i]) && !pids.contains(pid) && pid.as_u32() != std::process::id() {
                pids.push(*pid);
            }
        }
        i += 1;
    }
    let signal = |hard: bool| {
        for p in pids.iter().filter_map(|pid| sys.process(*pid)) {
            // Asking politely only exists on macOS and Linux; Windows falls through to the hard way.
            if hard || p.kill_with(Signal::Term).is_none() {
                p.kill();
            }
        }
    };
    signal(false);
    for round in 0..16 {
        std::thread::sleep(Duration::from_millis(250));
        if running().is_empty() {
            return Ok("OpenCode is closed. Your chats are saved and open again next time.".into());
        }
        if round == 11 {
            signal(true);
        }
    }
    let left: Vec<String> = running().iter().map(|p| format!("{} ({})", p.name, p.pid)).collect();
    Err(format!("These parts of OpenCode are still running: {}. Close them from your system's task manager.", left.join(", ")))
}

impl System for Os {
    fn port_usage(&self, port: u16) -> PortUse {
        // Look for a listener first: on macOS and Linux a second bind can succeed next to a 0.0.0.0 listener.
        match listeners::get_process_by_port(port, listeners::Protocol::TCP) {
            Ok(p) if is_opencode(&p.name) => PortUse::OpenCode,
            Ok(p) => PortUse::Other(format!("{} (process {})", p.name, p.pid)),
            Err(_) if can_bind(port) => PortUse::Free,
            // Windows refuses reserved ports; elsewhere the listener just belongs to another user.
            Err(_) if cfg!(windows) => PortUse::Reserved,
            Err(_) => PortUse::Other("a program of another user".into()),
        }
    }
    fn is_opencode_pid(&self, pid: u32) -> bool {
        scan().process(Pid::from_u32(pid)).is_some_and(|p| is_opencode(&p.name().to_string_lossy()))
    }
}

/// Free bytes on the drive that holds `dir`, if the system tells.
pub fn free_space(dir: &Path) -> Option<u64> {
    let dir = std::fs::canonicalize(dir).ok()?;
    // Windows answers with \\?\C:\..., while drives are listed as C:\.
    let dir = PathBuf::from(dir.to_string_lossy().trim_start_matches(r"\\?\"));
    let disks = sysinfo::Disks::new_with_refreshed_list().ok()?;
    disks.iter().filter(|d| dir.starts_with(d.mount_point())).max_by_key(|d| d.mount_point().as_os_str().len()).map(|d| d.available_space())
}

/// The installed desktop app, if it is in its usual place.
pub fn desktop_app() -> Option<PathBuf> {
    let home = std::env::home_dir()?;
    let places: Vec<PathBuf> = if cfg!(windows) {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?.join("Programs").join("@opencode-aidesktop");
        vec![base.join("opencode-desktop.exe"), base.join("OpenCode.exe")]
    } else if cfg!(target_os = "macos") {
        vec!["/Applications/OpenCode.app".into(), home.join("Applications/OpenCode.app")]
    } else {
        vec!["/usr/bin/opencode-desktop".into(), "/opt/OpenCode/opencode-desktop".into()]
    };
    places.into_iter().find(|p| p.exists())
}

/// Opens a folder, or starts the desktop app.
pub fn open(path: &Path) -> Res<()> {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(path);
        c
    } else if path.is_file() {
        Command::new(path)
    } else {
        let mut c = Command::new(if cfg!(windows) { "explorer" } else { "xdg-open" });
        c.arg(path);
        c
    };
    cmd.spawn().map(drop).map_err(|e| format!("Could not open {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_opencode_from_lookalikes() {
        for n in ["opencode.exe", "OpenCode", "opencode-desktop.exe", "opencode-deskto", "OpenCode Helper (Renderer)", "opencode-pty.exe"] {
            assert!(is_opencode(n), "{n}");
        }
        for n in ["opencode-repair", "opencode-repair.exe", "code.exe", "opencodex"] {
            assert!(!is_opencode(n), "{n}");
        }
    }

    #[test]
    fn knows_the_free_space() {
        assert!(free_space(&std::env::temp_dir()).unwrap() > 0);
    }

    #[test]
    fn sees_a_taken_port() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(matches!(Os.port_usage(port), PortUse::Other(_)));
        drop(l);
        assert_eq!(Os.port_usage(port), PortUse::Free);
    }
}
