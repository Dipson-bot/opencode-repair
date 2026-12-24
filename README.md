# OpenCode Repair

A small desktop app for when OpenCode misbehaves. Works on Windows, macOS and Linux, with OpenCode 1 and 2.
Your chats are always saved on your computer; this app helps you get back to them.

**Don't know what's wrong?** Click **Find and fix problems**. It checks everything, shows you the list, and fixes what is safe to fix
automatically. Anything with more than one possible answer is left to you.

![The overview page](assets/overview.png)

It is written in Rust, uses about 25 MB of memory on Windows and Linux (45 to 85 MB on a Mac), and rests while you are not looking at it.

| What you see | What the app does |
|---|---|
| "Free usage limit reached" | Shows when it ends, notifies you at that moment, and names your other providers that work now |
| "An error occurred while starting the local server" or "port 49374 is already in use" | Finds what blocks the port and changes only the saved port |
| Chats won't open after you renamed or moved a project folder | Reconnects them to the new folder |
| Older chats vanished from their project after updating to OpenCode 2 ([#49827](https://github.com/anomalyco/opencode/issues/49827)) | Files them where OpenCode 2 looks for them |
| OpenCode is frozen, slow or eating memory | Shows its memory use and closes all its parts safely |
| OpenCode fills your disk | Shrinks the chat database and clears leftovers, cache, logs or undo history |
| "database disk image is malformed" | Checks the chat database and restores a backup |
| White screen, or settings that never save | Finds damaged settings files, with the line that is wrong |
| OpenCode never connects behind a proxy | Spots a proxy setting that blocks its local server |
| A model fails with a cryptic error | Says in plain words what happened and what helps |
| You remember what was said, but not in which chat | Searches inside every chat |
| You want to carry on in another assistant | Copies the chat, ready to paste |
| You wonder how close the free limit is | Shows today's free answers next to the range where the limit came before |
| You want a safety copy | Backs up chats, settings and logins, and restores them |
| You want to keep a chat | Saves it as a text file |

**The free usage limit cannot be reset by any app.** OpenCode counts it on its own servers. To keep working before it ends,
use another provider in OpenCode, or copy the chat and continue it elsewhere. OpenCode 1 no longer supports the free models at
all; update to OpenCode 2.

## Install

Download the file for your system from [Releases](https://github.com/Dipson-bot/opencode-repair/releases).

- **Windows:** unzip and open `OpenCode Repair.exe`. If SmartScreen appears, choose More info > Run anyway.
- **macOS:** unzip and move `OpenCode Repair` to Applications. The app is not notarized by Apple, so the first start is blocked:
  open System Settings > Privacy & Security and choose Open Anyway.
- **Linux:** unpack and run `./opencode-repair`.

## Good to know

- Backups and saved chats go to the `OpenCode Repair` folder in your home folder. Backups contain your logins, so keep them private.
- Every fix that changes chats or settings makes a safety copy first. Shrinking and cleaning do not, and ask before they start. Fixes need OpenCode closed; the app checks this.
- The limit notification needs the app open or minimised.
- `opencode-repair --check` prints what the app sees, without changing anything.
- `opencode-repair --fix` does the same as **Find and fix problems**, for servers and terminals. Close OpenCode first.

## Build it yourself

Install [Rust](https://rustup.rs) and run `cargo build --release`. On Debian or Ubuntu, first run
`sudo apt install libxkbcommon-dev libwayland-dev`.

The older Python version is in the `python` folder.

## Thanks

The rules for hidden chats follow OpenCode's own source and its unmerged repair in
[#58846](https://github.com/anomalyco/opencode/pull/58846). [ocgc](https://github.com/whtsky/ocgc) and
[ocman](https://github.com/fariello/ocman) showed which storage problems matter most. No code was copied from either.
