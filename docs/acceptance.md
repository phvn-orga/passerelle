# Acceptance

The real-world test, on both machines, before declaring a version good. Each line is checked
from Linux, with Moonlight open on the Windows desktop. A failing line blocks the release.

## Clipboard

| # | Action | Expected |
|---|---|---|
| 1 | Copy a text on Linux, enter Moonlight, `Ctrl+V` in Notepad | the text, line breaks included |
| 2 | Copy a text on Windows, leave Moonlight, paste in a Linux terminal | the text, without `\r` |
| 3 | Screenshot on Linux (clipboard), enter, paste in Paint | the image |
| 4 | `Win+Shift+S` on Windows, leave, paste in a Linux application | the image |
| 5 | Copy a range in a spreadsheet, go to the other side, paste | the text of the range, not an image |
| 6 | Copy A on Windows, leave without copying anything on Linux, come back, paste | A (nothing was overwritten) |
| 7 | Copy A on Linux, enter, leave again, come back, paste | A, and the log shows a single send |
| 8 | Copy a password from the manager on Linux, enter, paste | the old content; log `clipboard not sent: secret` |
| 9 | Same thing from a manager on Windows, leave, paste on Linux | the old content; Windows log `clipboard not sent: secret` |
| 10 | Copy an image larger than 20 MiB, go to the other side | nothing changes; log `clipboard not sent: too large` |
| 11 | Turn off the laptop's Wi-Fi, copy on Linux, restore it, enter, paste | the text, after reconnection |
| 12 | Hover GNOME's overview without leaving Moonlight | no exchange in the log |

## Microphone

| # | Action | Expected |
|---|---|---|
| 13 | In Moonlight, Claude Code voice mode, `Space` held, one sentence | the sentence transcribed; GNOME microphone indicator during the dictation only |
| 14 | Same thing with Moonlight minimized (`Ctrl+Alt+Shift+D`), in `tap` mode | nothing is transcribed; no microphone indicator |
| 15 | Record with a program outside the list (Discord, Sound Recorder) | nothing; Windows log without a demand |
| 16 | Quit Moonlight during a dictation | the GNOME microphone indicator goes off immediately |

## Security

| # | Action | Expected |
|---|---|---|
| 17 | From a Nebula machine outside the `linux` group, open port 47210 of the PC | refused |
| 18 | From the local network, open port 47210 on the PC's LAN address | nothing listens |
| 19 | Call the extension's clipboard read method with `gdbus` | refused |

## Default microphone

| # | Action | Expected |
|---|---|---|
| 20 | Start Moonlight, then look at Windows' default recording device | `CABLE Output` for every role; back to the previous microphone once Moonlight quits |
| 21 | While connected, choose another default microphone in Windows, then quit Moonlight | the chosen microphone stays the default |
| 22 | With a Claude Code session started before Moonlight, dictate in Moonlight | the sentence transcribed; if not, a running `claude.exe` keeps the device it resolved at start (see `design.md`) |
