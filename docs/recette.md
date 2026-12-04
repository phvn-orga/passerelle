# Recette

L'essai réel, sur les deux machines, avant de déclarer une version bonne. Chaque ligne se coche
depuis Linux, avec Moonlight ouvert sur le bureau Windows. Une ligne qui échoue bloque la publication.

## Presse-papiers

| # | Geste | Attendu |
|---|---|---|
| 1 | Copier un texte sous Linux, entrer dans Moonlight, `Ctrl+V` dans le Bloc-notes | le texte, retours à la ligne compris |
| 2 | Copier un texte sous Windows, sortir de Moonlight, coller dans un terminal Linux | le texte, sans `\r` |
| 3 | Capture d'écran sous Linux (presse-papiers), entrer, coller dans Paint | l'image |
| 4 | `Win+Maj+S` sous Windows, sortir, coller dans une application Linux | l'image |
| 5 | Copier une plage dans un tableur, passer de l'autre côté, coller | le texte de la plage, pas une image |
| 6 | Copier A sous Windows, sortir sans rien copier sous Linux, rentrer, coller | A (rien n'a été écrasé) |
| 7 | Copier A sous Linux, entrer, ressortir, rentrer, coller | A, et le journal montre un seul envoi |
| 8 | Copier un mot de passe depuis le gestionnaire sous Linux, entrer, coller | l'ancien contenu ; journal `clipboard not sent: secret` |
| 9 | Même chose depuis un gestionnaire sous Windows, sortir, coller sous Linux | l'ancien contenu ; journal « ignoré (secret) » |
| 10 | Copier une image de plus de 20 Mio, passer de l'autre côté | rien ne change ; journal `clipboard not sent: too large` |
| 11 | Couper le Wi-Fi du portable, copier sous Linux, rétablir, entrer, coller | le texte, après reconnexion |
| 12 | Survoler la vue d'ensemble de GNOME sans quitter Moonlight | aucun échange dans le journal |

## Micro

| # | Geste | Attendu |
|---|---|---|
| 13 | Dans Moonlight, mode vocal de Claude Code, `Espace` maintenu, une phrase | la phrase transcrite ; indicateur de micro GNOME pendant la dictée seulement |
| 14 | Même chose avec Moonlight réduit (`Ctrl+Alt+Shift+D`), en mode `tap` | rien n'est transcrit ; aucun indicateur de micro |
| 15 | Enregistrer avec un programme hors de la liste (Discord, Magnétophone) | rien ; journal Windows sans demande |
| 16 | Quitter Moonlight pendant une dictée | l'indicateur de micro GNOME s'éteint aussitôt |

## Sécurité

| # | Geste | Attendu |
|---|---|---|
| 17 | Depuis une machine Nebula hors du groupe `linux`, ouvrir le port 47210 du PC | refusé |
| 18 | Depuis le réseau local, ouvrir le port 47210 de l'adresse LAN du PC | rien n'écoute |
| 19 | Appeler la méthode de lecture du presse-papiers de l'extension avec `gdbus` | refusé |
