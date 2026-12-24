OpenCode Repair is now a desktop app for Windows, macOS and Linux. It replaces the Python version, needs nothing else installed,
and uses about 25 MB of memory on Windows and Linux (45 to 85 MB on a Mac).

**Find and fix problems** checks everything in one click and shows you the list before it changes anything. It can:

- bring back older chats that disappeared after the update to OpenCode 2 ([#49827](https://github.com/anomalyco/opencode/issues/49827))
- fix "An error occurred while starting the local server" and "port is already in use"
- shrink the chat database and delete leftover files that fill the disk
- repair damaged desktop settings that cause a white screen

There are also pages to reconnect moved project folders, save a chat as a file, free up space, back up, restore, and check the chat
database for damage. When the free usage limit is reached, the app shows when it ends and notifies you. It cannot reset the limit.

On a computer without a desktop, run `opencode-repair --fix`.

**First start:** the app is not signed. On Windows, choose More info > Run anyway. On a Mac, open System Settings > Privacy & Security
and choose Open Anyway.
