# passerelle design

passerelle links a Linux workstation (GNOME, Wayland) to a Windows PC whose desktop is used remotely
with Moonlight (Linux side) and Apollo (Windows side). Two services, in both directions:

- **the clipboard follows the user**: what they copy on one side pastes on the other, text and
  images;
- **the Linux workstation's microphone serves on Windows**, at the request of an allowed program (the
  voice mode of Claude Code), and only while the user is in front of Moonlight.

Both machines are on the same [Nebula](https://github.com/slackhq/nebula) network: each has an
identity (a certificate carrying its name, its address and its groups), and all traffic between them
is encrypted and authenticated by Nebula. passerelle manages no key and no pairing.

## The principle: everything triggers when moving from one machine to the other

"In front of Moonlight" means: a Moonlight window has the focus on the Linux desktop. It is the only
trigger, and it is what makes the whole thing safe: nothing flows while the user works on one side only.

| Event | Clipboard | Microphone |
|---|---|---|
| Moonlight gains the focus (entering Windows) | Linux pushes its clipboard to Windows | allowed |
| Moonlight loses the focus (back to Linux) | Linux fetches the Windows one | cut |
| An allowed program records on the Windows virtual microphone | - | Linux sends the sound, if allowed |

A focus that changes several times within 250 ms counts only once (hovering GNOME's overview, a
notification that takes the focus for a moment).

## Architecture

```
Linux workstation                                        Windows PC
─────────────────                                        ──────────
GNOME extension passerelle@phvn                          agent passerelle.exe
  · reports the focus                                      (started at session login)
  · reads and writes the clipboard                         · checks the caller's Nebula identity
  · answers the passerelle agent only                      · reads and writes the clipboard
        │ session D-Bus                                    · spots who records on CABLE Output
passerelle agent (user systemd service)                    · plays the received sound into CABLE Input
  · connects as long as Moonlight runs                             ▲
  · captures the microphone with pw-record, on demand only         │
        └──────────── TCP inside Nebula, port 47210, a single connection ──────────┘
```

- **Linux calls, Windows listens.** The Linux workstation opens no port. The Linux agent opens the
  connection when a Moonlight process exists, closes it when there is none left (after fetching the
  Windows clipboard if Moonlight had the focus), and reconnects with an
  increasing delay (1 s, 2 s, 4 s… up to 30 s) when it drops.
- **A single TCP stream** carries everything (control messages, clipboard, audio). The protocol is
  described in [protocol.md](protocol.md) and implemented once, in the `passerelle-proto` crate,
  which both agents share.
- **Rust** for both agents, one standalone executable per OS. The GNOME extension is in JavaScript
  (GJS), as GNOME requires.

## Security

### Who can talk to whom

- **Windows accepts only the Nebula group `linux`, twice.** The PC's Nebula firewall opens TCP
  port 47210 only to the `linux` group. Then the agent, on each connection, asks Nebula
  (`GET /v1/identity/<caller's ip>` on the local `info` API) which certificate is behind the
  address, and closes the connection if the configured group is not in it. The agent listens only on
  the PC's Nebula address, never on the local network.
- **Linux does not check Windows' identity through the API**: it connects to an address on the Nebula
  network, and Nebula guarantees that a packet to that address reaches only the machine whose
  certificate carries it. The expected name is still in its configuration, and it is compared with the
  one the `Hello` message announces, to detect a configuration error.

### What a compromised Windows could do

| Attempt | What prevents it |
|---|---|
| Read the Linux clipboard at any time | nothing leaves without focus on Moonlight; Windows cannot request it |
| Write to the Linux clipboard at any time | Linux accepts content only as the answer to its own request, when returning to Linux |
| Push booby-trapped content (malformed image, huge text) | capped size, image decoded then re-encoded on the Linux side before being set |
| Listen to the microphone | the sound leaves only if Windows requests it **and** Moonlight has the focus; the Linux microphone is open only while sending, and GNOME then shows its indicator |
| Use the connection for something else | the Linux agent handles only the protocol messages, executes nothing, and ignores any unexpected message by closing the connection |

A compromised Windows therefore sees what the user brings to it by entering it, like a keyboard
plugged into it, and nothing else.

### The clipboard opened by the extension

Under Wayland, a background program cannot read the clipboard: this is an intended protection. The
GNOME extension can. It must not become a door into the whole session: each call to its clipboard
methods checks the caller's executable (PID of the D-Bus connection, then `/proc/<pid>/exe`) and
refuses any program other than the installed passerelle agent.

### Passwords

A copy that a password manager marks as secret never crosses passerelle, in either direction. The
recognized markers and the managers that set them are detailed below (section "Secret markers").

## Clipboard

### What goes through

- **Text** (UTF-8). Normalized line endings: LF on the wire and under Linux, CRLF set under Windows.
- **Images** in PNG. Windows reads the `PNG` format if it exists, otherwise `CF_DIBV5` then `CF_DIB`,
  and converts to PNG; it sets `PNG` and `CF_DIB` so that every application finds a format it reads.
- **Maximum size**: 20 MiB per content. Beyond that, nothing is sent and the agent logs it.
- **Nothing else** in this version: no files, no rich text. Content that offers neither text nor
  image is ignored.

When a copy offers both text and an image (a spreadsheet range, for example), **the text wins**. The
image is taken only if no text is offered (screenshot, a browser's "copy image").

### Never overwrite newer content

Each side keeps the fingerprint (SHA-256 of the normalized content) of the last synchronized content:

- **When entering Windows**, Linux reads its clipboard. If it is identical to the last synchronized
  content, it sends nothing: Windows already has this content, or a newer one that must not be
  overwritten.
- **When returning to Linux**, Linux requests the Windows clipboard. Windows compares its clipboard
  sequence number (`GetClipboardSequenceNumber`) with the one it noted right after setting the last
  received content: if it has not changed, it answers "unchanged" and Linux keeps its own.

Result: the user can go back and forth without copying anything, the content does not ping-pong and
nothing recent is lost.

### Delays

The content is pushed as soon as Moonlight gains the focus, or as soon as the connection is
established if Moonlight already has the focus (Moonlight was just started, or the network comes
back): the fingerprint avoids resending what Windows already has. A text arrives in a few
milliseconds; a large image can take one to two seconds over Wi-Fi. Pasting right after entering can
therefore, for a large image, paste the old content: this is the only known limit, and it is accepted.

## Microphone

- **On the Windows side**, the agent polls every 200 ms the audio sessions of the `CABLE Output`
  recording device (VB-Cable). If a process from the allowlist (configurable, by default the Claude
  Code one) has an active session on it, it sends `MicDemand { active: true }`, then
  `active: false` when none records anymore. Claude Code's voice mode records in the
  `claude.exe` process itself, on the Windows default recording device: the agent makes
  `CABLE Output` that device while a Linux agent is connected, and only then (below).
- **The default recording device, on the Windows side**, follows the connection, so that the real
  microphone stays the default for every local use the rest of the time:
  - when a Linux agent connects (its `Hello` accepted), the agent records the default recording
    device of each role (console, multimedia, communications), then makes `CABLE Output` the
    default for all three;
  - once no Linux agent is connected, it puts back the recorded device of each role still on
    `CABLE Output`; a role the user changed meanwhile is left alone. A connection replacing another
    one is not a disconnection;
  - the record is saved, before switching, to `%LOCALAPPDATA%\passerelle\default-mic.json`, and
    removed once restored: an agent that died while connected restores at its next start. Nothing
    is switched when the record cannot be saved. A role whose default cannot be read, or whose device cannot be set back (microphone unplugged), at restore
    stays in the file, for the next restore;
  - a missing device (VB-Cable absent, the recorded microphone unplugged) is logged once and never
    stops the agent.

  Windows has no public API to change a default device: the agent goes through the undocumented
  COM interface `IPolicyConfig`, stable since Windows 10 RS1, as every tool that does it. Its calls
  take `unsafe`, so they live in the `passerelle-policy-config` crate, behind a safe API: it is the
  one crate that allows `unsafe_code`, which the workspace denies (`CLAUDE.md` gives the rule).
  Reading the default devices stays on `wasapi`.

  **To verify in the acceptance run**: a `claude.exe` already running may keep the device it
  resolved at start rather than take the new default at its next dictation
  (anthropics/claude-code#88890 describes this on macOS). The switch would then apply only to
  Claude Code sessions started after the connection.
- **On the Linux side**, the agent sends the sound as long as the demand is active and Moonlight has
  the focus. It then starts `pw-record --raw --format s16 --rate 48000 --channels 1 -` on the default
  microphone (without `--raw`, `pw-record` writes an AU header before the samples), cuts the stream
  into 20 ms frames and sends them, once the clipboard has been pushed. It stops `pw-record` as soon
  as either condition drops or the connection closes, which closes the microphone, waits for it to
  end, then sends `MicStop` if the connection is still alive. A `pw-record` that does not start or
  stops on its own also results in `MicStop`, and is restarted only on the next active `MicDemand`
  received or the next time the focus returns to Moonlight, never in a loop. `pw-record` dies with the
  agent, even when it is killed abruptly (`PR_SET_PDEATHSIG`).
- **On the Windows side**, the agent plays the received frames into `CABLE Input` through WASAPI,
  with a 60 ms buffer to absorb jitter, and silence when nothing arrives.
- **Format**: 16-bit PCM, 48 kHz, mono, that is 96 kB/s. No compression: the bit rate is negligible
  on the local network, and the sound never leaves Nebula.

VBAN and VBAN Receptor are no longer used. Only VB-Cable stays installed under Windows.

## Configuration

Nothing personal in the repository: everything lives in one file per machine, set up by the dotfiles.

`~/.config/passerelle/config.toml` (Linux):

```toml
peer = "10.42.0.3"        # Nebula address of the Windows PC
peer_name = "payangar-pc" # name expected in its Hello
port = 47210
moonlight_match = "moonlight"   # substring of the window identifier or class, and of the process name
```

The GNOME extension reads the agent's path from the GSettings key `agent-path` of the
`org.gnome.shell.extensions.passerelle` schema, by default `~/.local/bin/passerelle`: only a process
running this file can read or write the clipboard.

`%APPDATA%\passerelle\config.toml` (Windows):

```toml
port = 47210
allowed_group = "linux"
mic_allowlist = ["claude.exe"]  # executable names, case ignored
capture_device = "CABLE Output"
playback_device = "CABLE Input"
# named pipe of Nebula's local `info` API (HTTP over the pipe): the agent reads its Nebula address
# and the identity of each caller there. Nebula has no default path for this API: the value
# must be the one of `local_api.info.socket` in the Nebula configuration.
nebula_info_pipe = '\\.\pipe\ProtectedPrefix\Administrators\nebula-info'  # default value
```

## Installation and startup

- **Release**: the CI builds the Linux and Windows binaries and the extension archive on each
  `v*` tag, with a `SHA256SUMS` file. The dotfiles download them and check the checksum, like
  the other tools released on GitHub.
- **Linux**: user systemd service `passerelle.service`, bound to the graphical session;
  the `passerelle@phvn` extension installed in `~/.local/share/gnome-shell/extensions`. GNOME loads
  a new extension only at session login.
- **Windows**: the user's scheduled task "at log on", which starts the agent without a
  window. It runs in the session because the user's clipboard and sound belong to their session; a
  system service has no access to them.
- **Nebula** (dotfiles, `nebula` entry): under Windows, the inbound firewall rule
  `{ port: 47210, proto: tcp, group: linux }`, and the local `info` API enabled and open to the
  user's account (`local_api.info.group`), so that the agent can check its callers.

## Logs

Each agent logs its decisions without ever writing content: `clipboard sent (text, 42 bytes)`,
`clipboard not sent: secret`, `clipboard not sent: too large`,
`microphone: sending started (requested by claude.exe)`. This is what makes it possible to
understand a copy and paste that did not do what was expected. The messages are in English, like
the error texts of `passerelle-proto`.

Under Windows, the agent has neither window nor console: it writes to the event log, Application
log, source `passerelle`. The installation registers this source once, as administrator,
with `passerelle.exe --register-event-source` run from the executable's final path, which
becomes the source's message file. Since the executable has no console, the installation starts it
with `Start-Process -Verb RunAs -Wait -PassThru` and checks its exit code. Without this registration,
the agent still runs and logs, but the Event Viewer does not show the text, which
stays in the event data. The log is read in the Event Viewer (Windows Logs > Application, source
`passerelle`) or with
`Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = 'passerelle' } -MaxEvents 50`.
For development, `--stderr` sends the logs to standard error, visible only when
redirected (`2>&1`).

## Secret markers

Checked in the managers' code on 2026-12-04.

**Under Windows**, content is secret if one of these formats is present (formats registered with
`RegisterClipboardFormat`, [Microsoft documentation](https://learn.microsoft.com/en-us/windows/win32/dataxchg/clipboard-formats)):

| Format | Secret if | Set by |
|---|---|---|
| `ExcludeClipboardContentFromMonitorProcessing` | present, whatever its value | KeePassXC, KeePass 2.x |
| `CanIncludeInClipboardHistory` | DWORD at 0 | KeePassXC, KeePass 2.x, Bitwarden |
| `CanUploadToCloudClipboard` | DWORD at 0 | KeePassXC, KeePass 2.x, Bitwarden |
| `Clipboard Viewer Ignore` | present | KeePass 2.x |

Bitwarden sets only the two DWORD formats: all of them must therefore be read, not only the first.

**Under Linux**, content is secret if it offers the `x-kde-passwordManagerHint` type with the content
`secret`, or if it offers this type and it cannot be read. KeePassXC sets it, and so does Bitwarden
(under X11 as under Wayland). **Known limit**:
when Bitwarden goes through the GNOME desktop portal, which it does only as a fallback if its usual
method fails, it cannot set this type, and the copy is then not recognized as secret.

## GNOME extension constraints

- `St.Clipboard` provides `get_mimetypes`, `get_content` (asynchronous, returns a `GLib.Bytes`) and
  `set_content`. `set_content` announces **a single type only**: the extension sets
  `text/plain;charset=utf-8` for a text, `image/png` for an image.
- To check the caller, a D-Bus method of the extension must be written in the asynchronous GJS form
  (`MethodNameAsync(params, invocation)`), the only one that receives the invocation.
  `invocation.get_sender()` gives the caller's unique name; the bus's `GetConnectionCredentials`
  gives its `ProcessFD` (a pidfd, to be preferred over the PID, which can be reassigned) and its
  `ProcessID`, and `/proc/<pid>/exe` the executable.
