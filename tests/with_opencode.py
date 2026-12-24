"""Checks the repair against the real OpenCode 2, in a throwaway home folder.

Usage: python tests/with_opencode.py <opencode-repair> <opencode>
Hides a chat the way the 1 -> 2 upgrade does, and asks OpenCode's own chat picker request before and after the repair.
"""
import hashlib, json, os, pathlib, shutil, sqlite3, subprocess, sys, tempfile, time

repair, opencode = os.path.abspath(sys.argv[1]), shutil.which(sys.argv[2]) or sys.argv[2]
home = pathlib.Path(os.path.realpath(tempfile.mkdtemp()))
project = home / "my project"
env = dict(os.environ, OPENCODE_REPAIR_OUTPUT=str(home / "out"), APPDATA=str(home / "roaming"), TMPDIR=str(home / "tmp"), TEMP=str(home / "tmp"), TMP=str(home / "tmp"))
for name in ("DATA", "CONFIG", "STATE", "CACHE"):
    env[f"XDG_{name}_HOME"] = str(home / name.lower())
for d in (project, home / "tmp", home / "roaming", home / "config" / "opencode"):
    d.mkdir(parents=True)


def oc(*args):
    command = [opencode, *args]
    if os.name == "nt":
        # npm's launcher is a .cmd file, where an unquoted & would start a second command.
        command = " ".join(f'"{a}"' for a in command)
    r = subprocess.run(command, cwd=project, env=env, capture_output=True, text=True, encoding="utf-8", timeout=120)
    assert r.returncode == 0, f"opencode {args}: {r.stdout[-800:]} {r.stderr[-800:]}"
    return r.stdout


def picker(project_id):
    found = json.loads(oc("api", "get", f"/api/session?project={project_id}&subpath=&limit=100"))
    oc("service", "stop")
    return [s["id"] for s in found["data"]]


print("OpenCode", oc("--version").strip())
oc("session", "list")
oc("service", "stop")
file = home / "data" / "opencode" / "opencode.db"
stored = str(project).replace("\\", "/") if os.name == "nt" else str(project)
project_id = hashlib.sha1(f"directory:{project}".encode()).hexdigest()
db = sqlite3.connect(file)
known = [r[0] for r in db.execute("SELECT id FROM project WHERE worktree=?", (stored,))]
print("OpenCode's own project id:", known, "- expected", project_id)
assert known in ([], [project_id]), "OpenCode changed how it names projects"
now = int(time.time() * 1000)
db.execute("CREATE TABLE IF NOT EXISTS session(id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, directory TEXT, path TEXT, title TEXT, model TEXT, version TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER)")
db.execute("INSERT OR IGNORE INTO project(id,worktree,sandboxes,time_created,time_updated) VALUES('global','/','[]',?,?)", (now, now))
for table in ("session", "session_v2"):
    row = dict(id="ses_hidden", project_id="global", slug="s", directory=stored, path=stored.lstrip("/"), title="Hidden chat", version="1.18.0", time_created=now, time_updated=now)
    columns = [r[1] for r in db.execute(f"PRAGMA table_info({table})")]
    row = {k: v for k, v in row.items() if k in columns}
    db.execute(f"INSERT INTO {table}({','.join(row)}) VALUES({','.join('?' * len(row))})", list(row.values()))
db.commit()
db.close()

before = picker(project_id)
assert "ses_hidden" not in before, "the chat was not hidden to begin with"
done = subprocess.run([repair, "--fix"], env=env, capture_output=True, text=True, encoding="utf-8", timeout=120)
print(done.stdout, done.stderr)
assert done.returncode == 0 and "Brought back 1 chat" in done.stdout
after = picker(project_id)
assert "ses_hidden" in after, "OpenCode still does not list the chat"
again = subprocess.run([repair, "--fix"], env=env, capture_output=True, text=True, encoding="utf-8", timeout=120).stdout
assert "Brought back" not in again, again
print("PASS: OpenCode's picker listed", len(before), "chats before and", len(after), "after")
shutil.rmtree(home, ignore_errors=True)
