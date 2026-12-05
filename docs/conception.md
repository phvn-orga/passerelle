# Conception de passerelle

passerelle relie un poste Linux (GNOME, Wayland) à un PC Windows dont on utilise le bureau à distance
avec Moonlight (côté Linux) et Apollo (côté Windows). Deux services, dans les deux sens :

- **le presse-papiers suit l'utilisateur** : ce qu'il copie d'un côté se colle de l'autre, texte et
  images ;
- **le micro du poste Linux sert sur Windows**, à la demande d'un programme autorisé (le mode vocal
  de Claude Code), et seulement pendant qu'on est devant Moonlight.

Les deux machines sont sur le même réseau [Nebula](https://github.com/slackhq/nebula) : chacune a une
identité (un certificat qui porte son nom, son adresse et ses groupes), et tout le trafic entre elles
est chiffré et authentifié par Nebula. passerelle ne gère aucune clé ni aucun appairage.

## Le principe : tout se déclenche au passage d'une machine à l'autre

« Devant Moonlight » veut dire : une fenêtre de Moonlight a le focus sur le bureau Linux. C'est l'unique
déclencheur, et c'est lui qui rend le tout sûr : rien ne circule pendant qu'on travaille d'un seul côté.

| Événement | Presse-papiers | Micro |
|---|---|---|
| Moonlight prend le focus (on entre sur Windows) | Linux pousse son presse-papiers vers Windows | autorisé |
| Moonlight perd le focus (on revient sur Linux) | Linux récupère celui de Windows | coupé |
| Un programme autorisé enregistre sur le micro virtuel de Windows | — | Linux envoie le son, si autorisé |

Un focus qui change plusieurs fois en moins de 250 ms ne compte qu'une fois (survol de la vue
d'ensemble de GNOME, notification qui prend le focus un instant).

## Architecture

```
Poste Linux                                              PC Windows
───────────                                              ──────────
extension GNOME passerelle@phvn                          agent passerelle.exe
  · signale le focus                                       (lancé à l'ouverture de session)
  · lit et écrit le presse-papiers                         · vérifie l'identité Nebula de l'appelant
  · ne répond qu'à l'agent passerelle                      · lit et écrit le presse-papiers
        │ D-Bus de session                                 · repère qui enregistre sur CABLE Output
agent passerelle (service systemd de l'utilisateur)        · joue le son reçu dans CABLE Input
  · se connecte tant que Moonlight tourne                          ▲
  · capture le micro avec pw-record, seulement à la demande        │
        └──────────── TCP dans Nebula, port 47210, une seule connexion ────────────┘
```

- **Linux appelle, Windows écoute.** Le poste Linux n'ouvre aucun port. L'agent Linux ouvre la connexion
  quand un processus Moonlight existe, la referme quand il n'y en a plus (après avoir récupéré le
  presse-papiers de Windows si Moonlight avait le focus), et se reconnecte avec un
  délai croissant (1 s, 2 s, 4 s… jusqu'à 30 s) quand elle tombe.
- **Un seul flux TCP** porte tout (messages de contrôle, presse-papiers, audio). Le protocole est décrit
  dans [protocole.md](protocole.md) et implémenté une seule fois, dans la caisse `passerelle-proto`,
  que les deux agents partagent.
- **Rust** pour les deux agents, un exécutable autonome par OS. L'extension GNOME est en JavaScript
  (GJS), GNOME l'impose.

## Sécurité

### Qui peut parler à qui

- **Windows n'accepte que le groupe Nebula `linux`, deux fois.** Le pare-feu Nebula du PC n'ouvre le
  port 47210 en TCP qu'au groupe `linux`. Puis l'agent, à chaque connexion, demande à Nebula
  (`GET /v1/identity/<ip de l'appelant>` sur l'API locale `info`) quel certificat est derrière
  l'adresse, et ferme la connexion si le groupe configuré n'y figure pas. L'agent n'écoute que sur
  l'adresse Nebula du PC, jamais sur le réseau local.
- **Linux ne vérifie pas l'identité de Windows par l'API** : il se connecte à une adresse du réseau
  Nebula, et Nebula garantit qu'un paquet vers cette adresse n'atteint que la machine dont le
  certificat la porte. Le nom attendu figure quand même dans sa configuration, et il est comparé à celui
  qu'annonce le message `Hello`, pour détecter une erreur de configuration.

### Ce qu'un Windows compromis pourrait faire

| Tentative | Ce qui l'en empêche |
|---|---|
| Lire le presse-papiers Linux à tout moment | rien ne part sans focus sur Moonlight ; Windows ne peut pas le demander |
| Écrire dans le presse-papiers Linux à tout moment | Linux n'accepte un contenu que comme réponse à sa propre demande, au retour sur Linux |
| Pousser un contenu piégé (image malformée, texte énorme) | taille plafonnée, image décodée puis réencodée côté Linux avant d'être posée |
| Écouter le micro | le son ne part que si Windows le demande **et** que Moonlight a le focus ; le micro Linux n'est ouvert que pendant l'envoi, et GNOME affiche alors son indicateur |
| Se servir de la connexion pour autre chose | l'agent Linux ne traite que les messages du protocole, n'exécute rien, et ignore tout message inattendu en fermant la connexion |

Un Windows compromis voit donc ce que l'utilisateur lui apporte en y entrant, comme un clavier branché
dessus, et rien d'autre.

### Le presse-papiers ouvert par l'extension

Sous Wayland, un programme en arrière-plan ne peut pas lire le presse-papiers : c'est une protection
voulue. L'extension GNOME, elle, le peut. Elle ne doit pas devenir une porte pour toute la session :
chaque appel à ses méthodes de presse-papiers vérifie l'exécutable de l'appelant (PID de la connexion
D-Bus, puis `/proc/<pid>/exe`) et refuse tout autre programme que l'agent passerelle installé.

### Les mots de passe

Une copie qu'un gestionnaire de mots de passe marque comme secrète ne traverse jamais la passerelle,
dans aucun sens. Les marqueurs reconnus et les gestionnaires qui les posent sont détaillés plus bas
(section « Marqueurs de secret »).

## Presse-papiers

### Ce qui passe

- **Texte** (UTF-8). Fins de ligne normalisées : LF sur le fil et sous Linux, CRLF posées sous Windows.
- **Images** en PNG. Windows lit le format `PNG` s'il existe, sinon `CF_DIBV5` puis `CF_DIB`, et
  convertit en PNG ; il pose `PNG` et `CF_DIB` pour que toute application trouve un format qu'elle lit.
- **Taille maximale** : 20 Mio par contenu. Au-delà, rien n'est envoyé et l'agent le journalise.
- **Rien d'autre** dans cette version : ni fichiers, ni texte riche. Un contenu qui n'offre ni texte ni
  image est ignoré.

Quand une copie offre à la fois du texte et une image (une plage de tableur, par exemple), **le texte
gagne**. L'image n'est prise que si aucun texte n'est proposé (capture d'écran, « copier l'image » d'un
navigateur).

### Ne jamais écraser un contenu plus récent

Chaque côté retient l'empreinte (SHA-256 du contenu normalisé) du dernier contenu synchronisé :

- **En entrant sur Windows**, Linux lit son presse-papiers. S'il est identique au dernier contenu
  synchronisé, il n'envoie rien : Windows a déjà ce contenu, ou un plus récent qu'il ne faut pas
  écraser.
- **En revenant sur Linux**, Linux demande le presse-papiers de Windows. Windows compare son numéro de
  séquence du presse-papiers (`GetClipboardSequenceNumber`) à celui qu'il a noté juste après avoir posé
  le dernier contenu reçu : s'il n'a pas changé, il répond « inchangé » et Linux garde le sien.

Résultat : on peut aller et venir sans rien copier, le contenu ne fait pas de ping-pong et rien de
récent n'est perdu.

### Délais

Le contenu est poussé dès que Moonlight prend le focus, ou dès que la connexion s'établit si Moonlight a
déjà le focus (Moonlight vient d'être lancé, ou le réseau revient) : l'empreinte évite de renvoyer ce que
Windows a déjà. Un texte arrive en quelques millisecondes ; une grosse image peut prendre une à deux
secondes sur Wi-Fi. Coller tout de suite après être entré peut donc, pour une grosse image, coller
l'ancien contenu : c'est la seule limite connue, et elle est acceptée.

## Micro

- **Côté Windows**, l'agent interroge toutes les 200 ms les sessions audio du périphérique
  d'enregistrement `CABLE Output` (VB-Cable). Si un processus de la liste autorisée (configurable, par
  défaut celui de Claude Code) y a une session active, il envoie `MicDemand { active: true }`, puis
  `active: false` quand plus aucun n'enregistre. Le mode vocal de Claude Code enregistre dans le
  processus `claude.exe` lui-même, sur le périphérique d'enregistrement par défaut de Windows :
  `CABLE Output` doit donc l'être.
- **Côté Linux**, l'agent envoie le son tant que la demande est active et que Moonlight a le focus. Il
  lance alors `pw-record --raw --format s16 --rate 48000 --channels 1 -` sur le micro par défaut (sans
  `--raw`, `pw-record` écrit un en-tête AU avant les échantillons), découpe le flux en trames de 20 ms
  et les envoie, une fois le presse-papiers poussé. Il arrête `pw-record` dès que l'une des deux
  conditions tombe ou que la connexion se ferme, ce qui referme le micro, attend sa fin, puis envoie
  `MicStop` si la connexion vit encore. Un `pw-record` qui ne démarre pas ou s'arrête seul donne aussi
  `MicStop`, et n'est relancé qu'au prochain `MicDemand` actif reçu ou au prochain retour du focus sur
  Moonlight, jamais en boucle. `pw-record` meurt avec l'agent, même tué brutalement
  (`PR_SET_PDEATHSIG`).
- **Côté Windows**, l'agent joue les trames reçues dans `CABLE Input` par WASAPI, avec un tampon de
  60 ms pour absorber la gigue, et du silence quand rien n'arrive.
- **Format** : PCM 16 bits, 48 kHz, mono, soit 96 ko/s. Aucune compression : le débit est négligeable
  sur le réseau local, et le son ne quitte jamais Nebula.

VBAN et VBAN Receptor ne servent plus. Seul VB-Cable reste installé sous Windows.

## Configuration

Rien de personnel dans le dépôt : tout vit dans un fichier par machine, posé par les dotfiles.

`~/.config/passerelle/config.toml` (Linux) :

```toml
peer = "10.42.0.3"        # adresse Nebula du PC Windows
peer_name = "payangar-pc" # nom attendu dans son Hello
port = 47210
moonlight_match = "moonlight"   # sous-chaîne de l'identifiant de fenêtre ou de la classe, et du nom de processus
```

L'extension GNOME lit le chemin de l'agent dans la clé GSettings `agent-path` du schéma
`org.gnome.shell.extensions.passerelle`, par défaut `~/.local/bin/passerelle` : seul un processus qui
exécute ce fichier peut lire ou écrire le presse-papiers.

`%APPDATA%\passerelle\config.toml` (Windows) :

```toml
port = 47210
allowed_group = "linux"
mic_allowlist = ["claude.exe"]  # noms d'exécutables, casse ignorée
capture_device = "CABLE Output"
playback_device = "CABLE Input"
# canal nommé de l'API locale `info` de Nebula (HTTP sur le canal) : l'agent y lit son adresse Nebula
# et l'identité de chaque appelant. Nebula n'a pas de chemin par défaut pour cette API : la valeur
# doit être celle de `local_api.info.socket` dans la configuration de Nebula.
nebula_info_pipe = '\\.\pipe\ProtectedPrefix\Administrators\nebula-info'  # valeur par défaut
```

## Installation et démarrage

- **Publication** : la CI construit les binaires Linux et Windows et l'archive de l'extension à chaque
  tag `v*`, avec un fichier `SHA256SUMS`. Les dotfiles les téléchargent et vérifient la somme, comme
  les autres outils publiés sur GitHub.
- **Linux** : service systemd de l'utilisateur `passerelle.service`, lié à la session graphique ;
  l'extension `passerelle@phvn` installée dans `~/.local/share/gnome-shell/extensions`. GNOME ne charge
  une nouvelle extension qu'à l'ouverture de session.
- **Windows** : tâche planifiée « à l'ouverture de session » de l'utilisateur, qui lance l'agent sans
  fenêtre. Il tourne dans la session parce que le presse-papiers et le son de l'utilisateur
  appartiennent à sa session ; un service système n'y a pas accès.
- **Nebula** (dotfiles, entrée `nebula`) : sous Windows, la règle de pare-feu entrante
  `{ port: 47210, proto: tcp, group: linux }`, et l'API locale `info` activée et ouverte au compte de
  l'utilisateur (`local_api.info.group`), pour que l'agent puisse vérifier ses appelants.

## Journaux

Chaque agent journalise ses décisions sans jamais écrire un contenu : « presse-papiers envoyé (texte,
42 octets) », « ignoré (secret) », « micro : demande de claude.exe, envoi démarré ». C'est ce qui
permet de comprendre un copier-coller qui n'a pas fait ce qu'on attendait. Les messages sont en
anglais, comme les textes d'erreur de `passerelle-proto` : `clipboard sent (text, 42 bytes)`,
`clipboard not sent: secret`, `clipboard not sent: too large`.

Sous Windows, l'agent n'a ni fenêtre ni console : il écrit dans le journal d'événements, journal
Application, source `passerelle`. L'installation enregistre cette source une fois, en administrateur,
avec `passerelle.exe --register-event-source` lancé depuis le chemin définitif de l'exécutable, qui
devient le fichier de messages de la source. Comme l'exécutable est sans console, elle le lance avec
`Start-Process -Verb RunAs -Wait -PassThru` et vérifie son code de sortie. Sans cet enregistrement,
l'agent tourne et journalise quand même, mais l'Observateur d'événements n'affiche pas le texte, qui
reste dans les données de l'événement. On lit le journal dans l'Observateur d'événements (Journaux
Windows > Application, source `passerelle`) ou avec
`Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = 'passerelle' } -MaxEvents 50`.
Pour le développement, `--stderr` envoie les journaux sur la sortie d'erreur, visible seulement
redirigée (`2>&1`).

## Marqueurs de secret

Vérifiés dans le code des gestionnaires le 2026-12-04.

**Sous Windows**, un contenu est secret si l'un de ces formats est présent (formats enregistrés par
`RegisterClipboardFormat`, [documentation Microsoft](https://learn.microsoft.com/en-us/windows/win32/dataxchg/clipboard-formats)) :

| Format | Secret si | Posé par |
|---|---|---|
| `ExcludeClipboardContentFromMonitorProcessing` | présent, quelle que soit sa valeur | KeePassXC, KeePass 2.x |
| `CanIncludeInClipboardHistory` | DWORD à 0 | KeePassXC, KeePass 2.x, Bitwarden |
| `CanUploadToCloudClipboard` | DWORD à 0 | KeePassXC, KeePass 2.x, Bitwarden |
| `Clipboard Viewer Ignore` | présent | KeePass 2.x |

Bitwarden ne pose que les deux formats DWORD : il faut donc les lire tous, pas seulement le premier.

**Sous Linux**, un contenu est secret s'il propose le type `x-kde-passwordManagerHint` avec le contenu
`secret`, ou s'il propose ce type sans qu'on puisse le lire. KeePassXC le pose, et Bitwarden aussi
(sous X11 comme sous Wayland). **Limite connue** :
quand Bitwarden passe par le portail de bureau GNOME, ce qu'il ne fait qu'en repli si sa méthode
habituelle échoue, il ne peut pas poser ce type, et la copie n'est alors pas reconnue comme secrète.

## Contraintes de l'extension GNOME

- `St.Clipboard` donne `get_mimetypes`, `get_content` (asynchrone, rend un `GLib.Bytes`) et
  `set_content`. `set_content` n'annonce **qu'un seul type** : l'extension pose `text/plain;charset=utf-8`
  pour un texte, `image/png` pour une image.
- Pour vérifier l'appelant, une méthode D-Bus de l'extension doit être écrite sous la forme
  asynchrone de GJS (`MethodNameAsync(params, invocation)`), la seule qui reçoit l'invocation.
  `invocation.get_sender()` donne le nom unique de l'appelant ; `GetConnectionCredentials` du bus en
  donne le `ProcessFD` (un pidfd, à préférer au PID, qui peut être réattribué) et le `ProcessID`, et
  `/proc/<pid>/exe` l'exécutable.
