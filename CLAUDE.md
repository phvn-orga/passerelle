# passerelle

Read `docs/design.md` and `docs/protocol.md` first: they prevail. A discrepancy between the code and
these documents is fixed in the code, or is decided explicitly and then carried over into the document
in the same PR.

## Language

The repository is written in English (code, comments, docs, logs, commit messages), except the
product name `passerelle`.

## Organization

- `crates/proto`: the protocol (frames, messages, codec), shared by both agents. No dependency on an
  OS.
- `crates/linux`: the Linux agent (binary `passerelle`).
- `crates/windows`: the Windows agent. A workspace member on every OS, but its code and its
  dependencies (`[target.'cfg(windows)'.dependencies]`) exist only under Windows: elsewhere it is
  reduced to an empty binary. The binary is named `passerelle-windows.exe` so as not to overwrite the
  Linux agent's in `target/`; the release renames it `passerelle.exe`.
- `gnome-extension/passerelle@phvn`: the GNOME Shell extension (GJS).

## Non-negotiable rules

- **No content in the logs**: no copied text, no image, no audio. Only the kind, the size and the
  decision (sent, ignored and why).
- **The security invariants of the design are tested**: unsolicited ClipboardData refused, maximum
  size, content marked secret never sent, extension caller checked, Nebula group checked on the
  Windows side. A PR that touches one of them keeps or adds its test.
- **No heavy native dependency**: the Linux microphone goes through `pw-record`, not through a
  PipeWire binding.

## Shared protocol

`passerelle-proto` is synchronous (`read_message`/`write_message` on `Read`/`Write`) and depends on
no runtime. An asynchronous agent reads the header itself, validates it with `parse_header`, then
decodes with `Message::decode` and sends with `Message::encode`.

## Tests

- `cargo test --workspace` on Linux (the Windows agent is reduced to an empty binary there),
  `cargo test -p passerelle-windows` on Windows.
- The Linux agent's tests replace the GNOME extension and `pw-record` with doubles; the real-world test
  is done on the machine, with the list in `docs/acceptance.md`.
