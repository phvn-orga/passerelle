# passerelle

Links a Linux workstation (GNOME, Wayland) and a Windows PC used remotely through Moonlight and Apollo:

- the **clipboard follows**: copied on one side, pasted on the other, text and images;
- the **Linux workstation's microphone** serves on Windows, at the request of an allowed program, and only
  while the user is in front of Moonlight.

Everything goes through an existing [Nebula](https://github.com/slackhq/nebula) network, which identifies
both machines and encrypts the traffic.

- [Design](docs/design.md): what passerelle does, how, and why it is safe.
- [Protocol](docs/protocol.md): the messages exchanged between the two agents.

## Prerequisites

- Both machines on the same Nebula network (1.12 or later), the Linux machine in the `linux` group.
- Linux: GNOME 50 under Wayland, PipeWire (`pw-record`), Moonlight.
- Windows: Apollo and [VB-Cable](https://vb-audio.com/Cable/).

## Release

Each `v*` tag publishes a GitHub release with `passerelle` (Linux agent, x86_64),
`passerelle.service` (its user systemd service), `passerelle.exe` (Windows agent, x86_64),
`passerelle@phvn.shell-extension.zip` (GNOME extension) and `SHA256SUMS`.
