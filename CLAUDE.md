# passerelle

Lire d'abord `docs/conception.md` et `docs/protocole.md` : ils font foi. Un écart entre le code et ces
documents se corrige dans le code, ou se décide explicitement puis se reporte dans le document dans la
même PR.

## Organisation

- `crates/proto` : le protocole (trames, messages, codec), partagé par les deux agents. Aucune
  dépendance à un OS.
- `crates/linux` : l'agent Linux (binaire `passerelle`).
- `crates/windows` : l'agent Windows. Membre du workspace sur tous les OS, mais son code et ses
  dépendances (`[target.'cfg(windows)'.dependencies]`) n'existent que sous Windows : ailleurs il se
  réduit à un binaire vide. Le binaire s'appelle `passerelle-windows.exe` pour ne pas écraser celui de
  l'agent Linux dans `target/` ; la publication le renomme `passerelle.exe`.
- `gnome-extension/passerelle@phvn` : l'extension GNOME Shell (GJS).

## Règles qui ne se discutent pas

- **Aucun contenu dans les journaux** : ni texte copié, ni image, ni audio. Seulement le genre, la
  taille et la décision (envoyé, ignoré et pourquoi).
- **Les invariants de sécurité de la conception sont testés** : ClipboardData non sollicité refusé,
  taille maximale, contenu marqué secret jamais envoyé, appelant de l'extension vérifié, groupe Nebula
  vérifié côté Windows. Une PR qui touche à l'un d'eux garde ou ajoute son test.
- **Aucune dépendance native lourde** : le micro Linux passe par `pw-record`, pas par une liaison
  PipeWire.

## Protocole partagé

`passerelle-proto` est synchrone (`read_message`/`write_message` sur `Read`/`Write`) et ne dépend
d'aucun runtime. Un agent asynchrone lit lui-même l'en-tête, le valide avec `parse_header`, puis
décode avec `Message::decode` et envoie `Message::encode`.

## Tests

- `cargo test --workspace` sur Linux (l'agent Windows s'y réduit à un binaire vide),
  `cargo test -p passerelle-windows` sur Windows.
- Les tests de l'agent Linux remplacent l'extension GNOME et `pw-record` par des doubles ; l'essai réel
  se fait sur la machine, avec la liste de `docs/recette.md`.
