"""Opens the window on made-up data with several problems, measures it, and takes a picture.

Usage: python tests/window.py <opencode-repair> <picture.png>
"""
import os, pathlib, platform, shutil, sqlite3, subprocess, sys, tempfile, time

program, picture = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
home = pathlib.Path(os.path.realpath(tempfile.mkdtemp()))
env = dict(os.environ, OPENCODE_REPAIR_OUTPUT=str(home / "out"), APPDATA=str(home / "roaming"), TMPDIR=str(home), TEMP=str(home), TMP=str(home))
for name in ("DATA", "CONFIG", "STATE", "CACHE"):
    env[f"XDG_{name}_HOME"] = str(home / name.lower())
    (home / name.lower() / "opencode").mkdir(parents=True)
(home / "shop").mkdir()
db = sqlite3.connect(home / "data/opencode/opencode.db")
db.execute("CREATE TABLE project(id TEXT PRIMARY KEY, worktree TEXT, sandboxes TEXT, time_created INTEGER, time_updated INTEGER)")
now = int(time.time() * 1000)
chats = [("Add a cart page", str(home / "shop")), ("Fix the login form", str(home / "shop")), ("修复中文标题", str(home / "shop")), ("Write release notes", str(home / "old-blog"))]
for table in ("session", "session_v2"):
    db.execute(f"CREATE TABLE {table}(id TEXT PRIMARY KEY, project_id TEXT, workspace_id TEXT, parent_id TEXT, directory TEXT, path TEXT, title TEXT, model TEXT, version TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER)")
    for n, (title, folder) in enumerate(chats):
        db.execute(f"INSERT INTO {table} VALUES(?,'global',NULL,NULL,?,NULL,?,'{{\"providerID\":\"opencode\",\"id\":\"example-free\"}}','2.6.7',?,?,NULL)", (str(n), folder.replace("\\", "/"), title, now, now - n * 9_000_000))
db.commit()
db.close()
(home / "config/opencode/service.json").write_text('{"port": 49374}')

app = subprocess.Popen([program], env=env, stderr=subprocess.PIPE)
time.sleep(8)
assert app.poll() is None, "the window closed: " + app.stderr.read().decode(errors="replace")


def usage():
    """Memory in MB and processor seconds used so far."""
    if platform.system() == "Windows":
        out = subprocess.check_output(["powershell", "-NoProfile", "-Command", f"$p=Get-Process -Id {app.pid}; '{{0}} {{1}}' -f [int]($p.WorkingSet64/1MB), $p.TotalProcessorTime.TotalSeconds.ToString([cultureinfo]::InvariantCulture)"], text=True).split()
        return float(out[0]), float(out[1])
    rss, clock = subprocess.check_output(["ps", "-o", "rss=,time=", "-p", str(app.pid)], text=True).split()
    seconds = 0.0
    for part in clock.replace("-", ":").split(":"):
        seconds = seconds * 60 + float(part)
    return float(rss) / 1024, seconds


if platform.system() == "Darwin":
    subprocess.run(["screencapture", "-x", picture])
elif platform.system() == "Linux":
    subprocess.run(["import", "-window", "root", picture], check=True)
else:
    subprocess.run(["powershell", "-NoProfile", "-Command", "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; $b=[Windows.Forms.Screen]::PrimaryScreen.Bounds; $i=New-Object Drawing.Bitmap $b.Width,$b.Height; [Drawing.Graphics]::FromImage($i).CopyFromScreen(0,0,0,0,$i.Size); $i.Save('" + picture + "')"], check=True)
_, start = usage()
time.sleep(20)
memory, end = usage()
print(f"{platform.system()} {platform.machine()}: {memory:.0f} MB of memory, {(end - start) / 20 * 100:.1f}% of one processor core while idle")
alive = app.poll() is None
app.kill()
assert alive, "the window closed by itself"
assert memory < 120 and (end - start) / 20 < 0.05, "uses more than it should"
time.sleep(1)
shutil.rmtree(home, ignore_errors=True)
