# passerelle

Relie un poste Linux (GNOME, Wayland) et un PC Windows utilisé à distance par Moonlight et Apollo :

- le **presse-papiers suit** : copié d'un côté, collé de l'autre, texte et images ;
- le **micro du poste Linux** sert sur Windows, à la demande d'un programme autorisé, et seulement
  quand on est devant Moonlight.

Tout passe par un réseau [Nebula](https://github.com/slackhq/nebula) existant, qui identifie les deux
machines et chiffre le trafic.

- [Conception](docs/conception.md) : ce que fait passerelle, comment, et pourquoi c'est sûr.
- [Protocole](docs/protocole.md) : les messages échangés entre les deux agents.

## Prérequis

- Les deux machines sur le même réseau Nebula (1.12 ou plus), la machine Linux dans le groupe `linux`.
- Linux : GNOME 50 sous Wayland, PipeWire (`pw-record`), Moonlight.
- Windows : Apollo et [VB-Cable](https://vb-audio.com/Cable/).

## Publication

Chaque tag `v*` publie une release GitHub avec `passerelle` (agent Linux, x86_64),
`passerelle.service` (son service systemd utilisateur), `passerelle.exe` (agent Windows, x86_64),
`passerelle@phvn.shell-extension.zip` (extension GNOME) et `SHA256SUMS`.
