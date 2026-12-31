# Nibble

Nibble is a personal, local writing checker for Windows. It is an unofficial fork of
[Harper](https://github.com/Automattic/harper) by Automattic and its contributors, and it is not
affiliated with or endorsed by them. Please do not report Nibble's problems to Harper.

Nibble keeps Harper's Apache 2.0 license (see `LICENSE`).

## What 0.1 changes

- The overlay is transparent instead of a black sheet over each monitor.
- Harper's text box detection now finds the box itself in Claude, Discord and similar apps.
- Suggestions are typed over the flagged words, so the app's own undo works.
- A highlight is only drawn where the text on screen matches the text that was checked.
- Apps are read about 10 times a second instead of about 60.
- Apps stay recognized when an update moves them to a new folder.
- Nibble has its own name and settings, and never installs Harper's updates over itself.
- A small local log records which apps worked. It never contains your text.

## What 0.1.1 changes

- The overlay never waits for another app to answer, so it should no longer freeze.
- Clicking a highlight or a suggestion leaves the app you are writing in focused.

## What 0.1.2 changes

- Suggestions react when the mouse button goes down, and corrections run on the thread that already
  reads the app. If typing has no effect, simple text fields get their whole value replaced.
- Each monitor's overlay is hidden while it has nothing to show.
- Highlights are hidden while text is moving, and repeated words need matching surroundings.
- The settings process no longer loads the dictionary and every rule, which saves about 100 MB.
- The log records each step of a correction. It still never contains your text.

## Credits

- Harper: Automattic and contributors
- Overlay transparency, text box detection, stale highlights, non-blocking reads and the lock
  screen crash:
  [hridyesh-gupta](https://github.com/hridyesh-gupta/harper)
- The approach to placing highlights and typing corrections:
  [harper-win](https://github.com/1-underestimate/harper-win)

## Files on your computer

Settings, your dictionary and `diagnostics.log` are in `%APPDATA%\nibble`.

## Building

Pushing to a branch named `nibble/...` builds the Windows installer on GitHub Actions. Download
`nibble-windows-x64` from the finished run.
