# Protocole

Une connexion TCP, ouverte par l'agent Linux vers l'agent Windows (port 47210 par défaut), à
l'intérieur du réseau Nebula. Nebula chiffre et authentifie : le protocole n'ajoute ni chiffrement ni
authentification. Il est implémenté une seule fois, dans la caisse `passerelle-proto`, utilisée par les
deux agents. Ce document en est la spécification ; en cas d'écart, il fait foi et le code se corrige.

## Trames

```
┌────────────────────┬──────────┬───────────────────────┐
│ longueur : u32 BE  │ type : u8│ charge (longueur - 1) │
└────────────────────┴──────────┴───────────────────────┘
```

- `longueur` compte le type et la charge, pas elle-même.
- **Longueur maximale : 21 Mio** (20 Mio de contenu plus la marge d'en-tête). Une trame plus longue,
  un type inconnu ou une charge illisible ferment la connexion : aucun des deux côtés ne tente de
  deviner.
- Les charges de contrôle sont en JSON (UTF-8). Les charges de contenu (presse-papiers, audio) sont
  binaires.

## Messages

| Type | Nom | Sens | Charge |
|---|---|---|---|
| `0x01` | `Hello` | les deux, en premier | JSON `{ "version": 1, "role": "linux" \| "windows", "name": "<hôte>" }` |
| `0x02` | `Ping` | les deux | vide |
| `0x03` | `Pong` | les deux | vide |
| `0x10` | `MicDemand` | W → L | JSON `{ "active": bool, "process": "<nom>" \| null }` |
| `0x11` | `MicAudio` | L → W | PCM s16le, 48 kHz, mono : une trame de 20 ms = 960 échantillons = 1920 octets |
| `0x12` | `MicStop` | L → W | vide |
| `0x20` | `ClipboardData` | L → W, et W → L en réponse à `ClipboardPull` | 1 octet de genre (`0x01` texte UTF-8 en LF, `0x02` PNG), puis le contenu |
| `0x21` | `ClipboardPull` | L → W | vide |
| `0x22` | `ClipboardUnchanged` | W → L, en réponse à `ClipboardPull` | vide |

## Déroulé

1. **Ouverture.** Chaque côté envoie `Hello` puis attend celui de l'autre, avec 5 s de délai. Une
   `version` différente, un `role` qui n'est pas celui attendu, ou (côté Linux) un `name` différent de
  `peer_name` (comparé sans tenir compte de la casse) ferment la connexion avec un message clair dans le journal.
2. **Vie.** `Ping` toutes les 5 s si rien d'autre n'est passé ; sans aucun octet reçu pendant 15 s,
   la connexion est tenue pour morte et fermée. Le délai compte en octets, pas en trames complètes :
   un contenu de 20 Mio sur un Wi-Fi lent peut mettre plus de 15 s à passer.
3. **Presse-papiers vers Windows.** `ClipboardData` envoyé par Linux, sans réponse. Windows le pose et
   note son numéro de séquence du presse-papiers.
4. **Presse-papiers vers Linux.** Linux envoie `ClipboardPull`. Windows répond `ClipboardData` si son
   presse-papiers a changé depuis le dernier contenu posé et qu'il contient du texte ou une image non
   marqués comme secrets, sinon `ClipboardUnchanged`. Linux attend la réponse 5 s au plus ; passé ce
   délai, il ferme la connexion et se reconnecte, pour qu'une réponse tardive ne devienne pas un
   `ClipboardData` non sollicité. Une réponse qui arrive alors que Moonlight a repris le focus est
   ignorée : le presse-papiers Linux reste tel quel. De même pour la réponse à une demande partie
   avant que Linux n'envoie un contenu : Windows l'a lue avant de recevoir ce contenu, plus récent.
5. **Micro.** Windows envoie `MicDemand` à chaque changement d'état, et une fois juste après `Hello`.
   Linux envoie des `MicAudio` tant qu'il est autorisé à le faire, puis `MicStop`.

## Règles de réception

- Linux **n'accepte `ClipboardData` que s'il a une `ClipboardPull` en attente.** Une trame
  `ClipboardData` non sollicitée ferme la connexion.
- Windows n'envoie jamais `ClipboardData` de lui-même.
- `MicAudio` reçu sans `MicDemand` actif côté Windows est ignoré (la demande vient peut-être de
  tomber) ; ce n'est pas une erreur.
- Une image reçue par Linux est décodée puis réencodée en PNG avant d'être posée ; un échec de décodage
  fait ignorer le contenu, sans fermer la connexion.

## Évolution

Toute évolution incrémente `version`. Les deux agents se mettent à jour ensemble (mêmes publications),
donc aucune compatibilité entre versions n'est maintenue : une version différente refuse la connexion
et le dit.
