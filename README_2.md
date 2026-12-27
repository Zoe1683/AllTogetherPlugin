<p align="center">
  <img src="assets/icons/AllTogetherPlugin-128.png" alt="Logo AllTogetherPlugin" width="128">
</p>

# AllTogetherPlugin : guide simplifié

AllTogetherPlugin est un plugin pour logiciel de musique (DAW) qui sert de **boîte à outils** : il
fait tourner d'autres plugins (instruments virtuels et effets) à l'intérieur d'une seule fenêtre,
les relie entre eux et garde tout en mémoire avec votre projet. Vous pouvez aussi l'utiliser seul,
sans DAW, comme une application autonome.

Il fonctionne sur Windows 11 (64 bits) et Linux (64 bits), aux formats VST3 et CLAP.

## À quoi ça sert ?

Dans un DAW, chaque instrument ou effet est un plugin séparé, posé sur une piste. AllTogetherPlugin
change cela : vous mettez **un seul plugin** sur votre piste, et vous placez dedans tous ceux que
vous voulez, sous forme de **boîtes reliées par des câbles**.

Par exemple, vous pouvez :

- charger un synthé externe, un reverb et un compresseur dans la même fenêtre ;
- relier la sortie du synthé à l'entrée de la reverb, puis au compresseur, puis à la sortie ;
- relier aussi les notes MIDI pour qu'un arpégiateur fasse jouer le synthé ;
- ajouter des modules fournis avec le plugin (synthés, effets, LFO, séquenceur, etc.) sans rien
  installer d'autre ;
- piloter plusieurs réglages avec une seule commande (un bouton « macro ») ;
- sauvegarder tout ce petit monde avec votre projet, ou dans un fichier de patch.

## Les trois versions

| Version | Fichier | Pour qui ? |
|---|---|---|
| **Version standard** | `AllTogetherPlugin.vst3` ou `AllTogetherPlugin.clap` | Usage courant : héberger instruments et effets dans le graphe. |
| **Version FX** | `AllTogetherPluginFX.vst3` ou `AllTogetherPluginFX.clap` | Même chose, mais présentée comme un « effet » dans les DAW qui séparent instruments et effets. |
| **Version autonome** | `AllTogetherPlugin.exe` (Windows) ou `AllTogetherPlugin` (Linux) | Travailler sans DAW, avec la même interface et le même graphe. |

VST3 et CLAP sont deux formats de plugins. Prenez celui que votre DAW accepte. Vous pouvez
installer les deux versions côte à côte. Les projets ne sont pas directement interchangeables entre
la version standard et la version FX : utilisez un patch ou un export JSON pour transférer un son
d'un format à l'autre.

## Installation

### Windows

1. Décompressez l'archive de la release.
2. **VST3** : copiez les dossiers `AllTogetherPlugin.vst3` et/ou `AllTogetherPluginFX.vst3` dans
   `C:\Program Files\Common Files\VST3`.
3. **CLAP** (facultatif) : copiez `AllTogetherPlugin.clap`, `AllTogetherPluginFX.clap` et
   `together-plugin-scan.exe` dans `C:\Program Files\Common Files\CLAP`. Le fichier
   `together-plugin-scan.exe` est un petit outil qui aide AllTogetherPlugin à lister vos plugins.
   Il doit rester à côté des fichiers `.clap`.
4. **Version autonome** (facultatif) : gardez `AllTogetherPlugin.exe`, `together-plugin-scan.exe`
   et le dossier `assets` dans le même dossier (par exemple
   `C:\Program Files\AllTogetherPlugin\`).
5. Relancez votre DAW et faites un scan des plugins s'il le demande.

### Linux

1. Décompressez l'archive de la release.
2. Copiez `AllTogetherPlugin.vst3` et/ou `AllTogetherPluginFX.vst3` dans `~/.vst3`.
3. Copiez `AllTogetherPlugin.clap`, `AllTogetherPluginFX.clap` et `together-plugin-scan` dans
   `~/.clap`. Le scanner doit rester à côté des fichiers `.clap`.
4. Pour la version autonome, gardez `AllTogetherPlugin` et `together-plugin-scan` dans le même
   dossier. Le fichier `AllTogetherPlugin` doit rester exécutable.

## Premiers pas

1. **Ajouter le plugin** sur une piste de votre DAW, ou lancez la version autonome.
2. **Ouvrir la fenêtre**. Vous voyez à gauche la liste des plugins, au centre le graphe (les
   boîtes et les câbles), et à droite les réglages du nœud sélectionné. La langue de l'interface se
   change dans les réglages (icône engrenage) : choisissez `Français`.
3. **Ajouter un instrument ou un effet** : ouvrez la catégorie souhaitée dans le navigateur de
   gauche, puis double-cliquez sur le plugin ou faites-le glisser dans le graphe. La catégorie
   **Modules** en haut de la liste contient les outils et instruments fournis avec
   AllTogetherPlugin.
4. **Relier les boîtes** : chaque boîte a des ports d'entrée et de sortie. Tirez un câble d'un port
   de sortie vers un port d'entrée. Les câbles audio sont bleus, les câbles MIDI sont orange.
   Pour un usage simple : `Input` (entrée du DAW) vers l'instrument, puis l'instrument vers
   `Output` (sortie vers le DAW).
5. **Jouer** : cliquez sur le nœud du plugin puis, dans sa fenêtre, utilisez son mini-clavier, ou
   jouez avec votre clavier MIDI. Sans câble MIDI, les modules intégrés qui en ont besoin reçoivent
   automatiquement les notes du DAW.
6. **Ouvrir l'interface d'un plugin hébergé** : double-cliquez sur son nœud. Cette fenêtre reste
   au-dessus des autres fenêtres, y compris celles du DAW.
7. **Sauvegarder** : le projet de votre DAW enregistre tout le graphe et les réglages des plugins.
   La version autonome sauvegarde toute seule la session à la fermeture et la restaure au prochain
   lancement.

### Ça ne fait pas de son ?

Vérifiez dans cet ordre : le câble `Input` vers l'instrument, le câble de l'instrument vers
`Output`, le volume du nœud et celui du DAW, et le port MIDI choisi dans la version autonome. Si
une note reste bloquée, cliquez sur le bouton rouge `Panic MIDI` : il envoie l'arrêt de toutes
les notes en cours.

## L'interface en un coup d'œil

- **Barre du haut** : boutons de macros, `Matrix` (matrice des assignations), `Learn` (apprentissage
  par clic), `Learn MIDI CC`, `Add a macro`, `Panic MIDI` et `Capture Thumbnail` (capture la
  miniature du plugin affichée sur son nœud).
- **Navigateur de gauche** : plugins installés (cherchables et classés par fabricant) et catégorie
  `Modules`. Vous pouvez le réduire avec le bouton `«` et l'agrandir à volonté.
- **Graphe central** : les boîtes (nœuds) et leurs câbles. Cliquez sur un nœud pour le
  sélectionner, déplacez-le en le faisant glisser. Les nœuds ne se chevauchent jamais : ils se
  poussent automatiquement vers la place libre la plus proche.
- **Panneau de droite** : liste des paramètres modifiables du nœud sélectionné, avec une recherche,
  un filtre (tous, assignés, non assignés) et la liste `Recent Touched` des derniers réglages
  touchés.
- **Pied de fenêtre** : latence globale du graphe, utilisation CPU et RAM, dernier MIDI CC ou
  aftertouch reçu, et bouton `Paramètres`.
- **Onglet engrenage** : réglages de langue, dossiers de wavetables, tri et classement des plugins,
  doublons VST3/CLAP, et pour la version autonome les réglages audio et MIDI.

## Comprendre les câbles et les ports

Chaque boîte possède des **ports** :

- les ports **audio** transportent le son (bleu) ;
- les ports **MIDI** transportent les notes et les commandes (orange).

Une entrée audio peut recevoir plusieurs câbles : les sons s'additionnent. Une entrée MIDI peut
aussi en recevoir plusieurs : les événements sont fusionnés dans l'ordre du temps. Le graphe refuse
toute connexion qui crée une boucle, pour éviter les retours de son incontrôlables.

Les câbles de **modulation** (qui relient une macro ou un LFO à un paramètre) sont violets, verts
(pour les MIDI CC) ou orange (pour l'aftertouch).

Un clic droit sur un câble audio ouvre un menu : vous pouvez y régler son **volume** (de -60 dB à
+12 dB), filtrer un **canal MIDI** (de 1 à 16) ou supprimer le câble. Ces réglages s'appliquent en
direct et sont sauvegardés.

Un clic droit sur le nœud `Output` permet d'ajouter jusqu'à 32 sorties stéréo vers le DAW. Chaque
sortie supplémentaire correspond à une paire de canaux en plus, que vous routez dans le DAW (par
exemple via le bouton de brochage de REAPER).

## Commandes utiles au quotidien

- **Régler une valeur** : cliquez et faites glisser un bouton rotatif ou un curseur.
- **Réglage fin** : maintenez `Shift` en faisant glisser, par pas de 1 %.
- **Saisir un nombre** : cliquez sur la valeur, tapez le nombre, validez avec `Entrée`. Les unités
  sont acceptées (`%`, `Hz`, `ms`, `dB`, ou une note comme `C4`).
- **Revenir au réglage par défaut** : double-cliquez sur le bouton ou la valeur.
- **Dupliquer un nœud** : `Ctrl+D` ou clic droit puis `Duplicate Node`. La copie garde tous les
  réglages du nœud d'origine.
- **Annuler / rétablir** : `Ctrl+Z` et `Ctrl+Y`.
- **Replier une carte de module** : cliquez sur la petite flèche `▾`/`▸` dans son en-tête. Cela
  masque ses contrôles et économise de l'affichage, sans couper le son.
- **Réduire un panneau latéral** : boutons `«` et `»`. La largeur choisie est conservée.

## Les macros et la modulation

Une **macro** est un bouton que vous créez et que vous pouvez relier à n'importe quel réglage
(volume, filtre, cutoff d'un synthé, etc.). Tourner la macro revient à tourner tous les réglages
auxquels elle est associée. Un patch commence avec 8 macros ; le bouton `Add a macro` en ajoute
autant que nécessaire. Un clic droit sur une macro permet de la renommer, la supprimer, changer sa
couleur ou la réordonner.

Une **source de modulation** est un signal qui fait bouger un réglage tout seul : une macro, un LFO,
une enveloppe, un séquenceur, le suivi de niveau audio (Audio Sidechain), un contrôleur MIDI (CC)
ou l'aftertouch. Chaque source peut piloter jusqu'à 16 paramètres.

### Comment créer une assignation ?

Trois méthodes :

1. Dans la **matrice** (`Matrix`), cliquez sur `Add Row` : choisissez la source, le nœud, le
   paramètre, le minimum, le maximum et le type de courbe. Une ligne sans paramètre choisi reste
   inactive tant que vous ne sélectionnez pas de cible.
2. Avec **Learn** : cliquez sur le bouton `Learn` et sur une macro (ou un modulateur), puis
   touchez le réglage à piloter. L'apprentissage s'arrête tout seul après la première réussite.
3. **Directement dans le graphe** : tirez un câble depuis le petit connecteur violet d'une macro ou
   d'un module vers le connecteur de la cible sur le nœud.

Pour un contrôleur MIDI, utilisez le bouton vert `Learn MIDI CC` : touchez le contrôleur (la
molette de modulation par défaut), puis le paramètre à piloter. Pour l'aftertouch, utilisez le
bouton orange `Learn Aftertouch` dans la matrice. La dernière valeur reçue s'affiche dans le pied
de fenêtre.

Si plusieurs assignations visent le même paramètre, leurs contributions s'additionnent. Une ligne
dont la cible a disparu reste visible avec la mention « cible manquante ».

**Limite côté DAW** : les 16 premières macros du patch sont automatisables depuis votre DAW. Les
macros suivantes fonctionnent dans l'interface et pour le son, mais ne sont pas exposées à
l'automatisation du DAW. De la même façon, les premiers 32 emplacements de paramètres exposés dans
le graphe correspondent aux paramètres génériques `P1..P32` du DAW.

## Les modules intégrés

La catégorie **Modules** du navigateur de gauche contient des outils prêts à l'emploi, utilisables
sans installer de plugin externe. On les ajoute et on les relie comme les autres nœuds : un module
qui a une entrée et une sortie audio se branche avec des câbles bleus, un module MIDI avec des
câbles orange. Tous leurs réglages sont accessibles aux macros, à la matrice et aux modulateurs.

### Sources de modulation

- **LFO** : produit une onde qui monte et descend en boucle (sinus, triangle, dent de scie, carré,
  échantillon aléatoire, bruit aléatoire lissé) pour faire varier un réglage. Il peut suivre le
  tempo du DAW (avec variantes pointées et triolets). L'onde s'affiche en direct avec sa tête de
  lecture.
- **ADSR Envelope** : façonne un réglage en quatre étapes (attaque, décroissance, maintien, relâche),
  déclenchées par les notes MIDI reçues. Utile pour ouvrir un filtre ou un volume à chaque note.
- **Step Sequencer** : joue une suite de valeurs (jusqu'à 64 pas) dans le temps. Vous dessinez les
  barres à la souris. Il peut suivre le tempo et propose plusieurs sens de lecture
  (avant, arrière, ping-pong, aléatoire), un lissage et des pages.
- **Audio Sidechain** : écoute le niveau d'un son (entrée externe du DAW ou sortie d'un autre
  module) et en tire une valeur de modulation. Pratique pour faire « pomper » un effet au rythme
  d'un autre son. Réglages : attaque, relâche, gain d'entrée et détection (crête ou RMS).

### Effets et traitements audio

- **Filter** : filtre très complet avec affichage de la courbe de réponse en direct. Il propose des
  filtres classiques (passe-bas, passe-haut, passe-bande, notch, 12 ou 24 dB), des modèles
  analogiques et saturés (Analog, Dirty, Ladder, Digital), des filtres à morphing (Notch Blend,
  BPN), des caractères spéciaux (Diode type TB-303, Formant avec pad XY pour les voyelles, Comb,
  Phaser, Spectral) et des réglages coupés, résonance, drive, mixage, transposition, etc.
- **Utility** : outil de correction simple mais complet. Côté entrée : inversion de phase gauche et
  droite, choix du canal (stéréo, gauche, droite, échange), largeur stéréo (0 à 200 %), bouton
  Mono, `Bass Mono` (ramène les basses au centre, fréquence réglable de 50 à 500 Hz) et bouton
  `Audition` (n'écouter que la bande des basses). Côté sortie : gain, balance, mute et filtre
  `DC` qui retire les décalages continus.

### Outils MIDI

- **MIDI Channel Selector** : garde certains canaux MIDI ou les fait passer d'un canal à un autre.
- **MIDI Splitter** : 1 entrée et 4 sorties, chacune avec ses règles (plage de notes, plage de
  vélocité, canaux, type d'événement note, CC ou pitch bend). Une sortie « reste » est possible.
  Une note coupée (Note Off) suit toujours la sortie de son démarrage (Note On), même si les règles
  changent pendant la note.
- **Transpose / velocity** : transpose les notes en demi-tons et octaves, limite leur plage et
  applique une courbe de vélocité.
- **Arpeggiator** : transforme un accord tenu en arpège. Il propose de nombreux ordres de notes et
  d'octaves, la synchronisation au tempo, la vélocité, le `Gate` (durée des notes), le swing, la
  probabilité de note, des options aléatoires et un mode `Latch` qui garde l'accord joué après
  avoir relâché les touches.

### Générateurs (instruments)

- **Wavetable** : synthé polyphonique à tables d'ondes. Il lit des fichiers `.wt` et `.wav`,
  affiche une vue 3D de la table et permet de voyager entre les formes d'onde avec le curseur
  `WT Pos`. Il comprend le pitch, l'octave, le niveau, le panoramique, l'unison (jusqu'à 16
  voix désaccordées), la phase, la largeur, et une enveloppe d'amplitude (attaque, décroissance,
  maintien, relâche) en mode Digital ou Analog. Un dossier `assets/wavetables` est fourni, et
  vous pouvez ajouter vos propres dossiers dans les réglages.
- **Oscillator** : oscillateur monophonique simple (sinus, triangle, dent de scie, carré) avec
  glissando, pitch bend, enveloppe anti-clic et deux modes de modulation par un signal audio
  externe : `Phase (PM)` ou `Frequency (FM)`. On peut le brancher en série pour fabriquer des
  sons FM maison.
- **FM Synth** : synthé FM polyphonique à 4 opérateurs et 16 voix. Chaque opérateur a sa forme
  d'onde : soit une des 32 formes analogiques (`A`), soit une wavetable complète (`W`, avec
  sa position `WT Pos`). Vous choisissez un algorithme parmi 8 préréglages ou dessinez votre propre
  matrice de routage (`Custom`), avec rétroaction sur l'opérateur 4, enveloppes par opérateur et
  enveloppe d'amplitude globale. Changer la wavetable d'un opérateur se fait sans couper le son ni
  reconstruire le graphe.
- **Sampler** : lit des échantillons audio. Il propose 8 emplacements, le chargement de fichiers
  WAV, MP3, FLAC, Ogg Vorbis et AIFF, et l'enregistrement direct de l'entrée audio (jusqu'à 12 s).
  Vous pouvez jouer en lecture unique, en boucle ou avec enveloppe ADSR, en avant, en arrière ou en
  ping-pong, en polyphonie ou en monophonie, avec une note de référence (`Root`), une plage de
  lecture et une zone de boucle.
- **Granular** : synthé granulaire piloté par le MIDI. Il découpe un échantillon en petits grains
  et les lit autour d'une position qui avance plus ou moins vite. Chaque note tenue crée son propre
  nuage de grains, avec réglages de taille, densité, hauteur, randomisation, enveloppe d'amplitude
  et synchronisation rythmique. Sans note tenue, il reste silencieux.

## Utiliser le Sidechain avec le DAW

AllTogetherPlugin expose une entrée audio stéréo supplémentaire appelée `Sidechain` (canaux 3/4
côté DAW, réglables via le bouton d'entrées/sorties du plugin). Dans le graphe, le nœud `Input`
possède deux sorties audio : `1 · Main` (l'entrée principale du DAW) et `2 · Sidechain` (l'entrée
auxiliaire). Reliez `2 · Sidechain` à l'entrée `Sidechain` du plugin hébergé (par exemple un
compresseur) pour qu'il reçoive ce signal de contrôle.

## Version autonome : audio, MIDI et sauvegarde

Dans l'onglet engrenage du navigateur, la section **Audio & MIDI (standalone)** règle :

- le **moteur de sortie** : `WASAPI` ou `ASIO` sous Windows, `ALSA` sous Linux ;
- le **périphérique de sortie** (périphérique par défaut ou un pilote précis comme ASIO4ALL ou le
  pilote de votre carte son) ;
- la **fréquence d'échantillonnage** (44100 à 192000 Hz), la **résolution** (16, 24 bits ou 32 bits
  flottant) et la **taille de buffer** (64 à 2048 échantillons, avec la latence affichée en ms) ;
- le **tempo (BPM)** de 20 à 300, appliqué en direct aux LFO synchronisés, séquenceurs, arpégiateurs
  et plugins hébergés ;
- les **entrées et sorties MIDI** : plusieurs appareils peuvent être activés en même temps dans les
  listes à cocher. Toutes les entrées actives sont fusionnées, et le MIDI sortant est envoyé à
  toutes les sorties actives.

Les modifications s'appliquent avec `Apply` sans redémarrer l'application. `Refresh devices`
relit la liste des appareils et `Defaults` remet les réglages par défaut. En cas de problème
(fréquence non supportée, pilote occupé), un message rouge s'affiche et la configuration qui
fonctionnait est restaurée. Les problèmes MIDI apparaissent en orange.

La session complète (graphe, modules, macros, états des plugins) est sauvegardée automatiquement à
la fermeture dans `%APPDATA%\AllTogetherPlugin\standalone-autosave.json` sous Windows, ou dans
`$XDG_CONFIG_HOME/AllTogetherPlugin/` (par défaut `~/.config/AllTogetherPlugin/`) sous Linux, puis
restaurée au lancement suivant. Les réglages audio et la liste des plugins scannés sont partagés
avec la version plugin.

**Limites de la version autonome** : les entrées audio matérielles ne sont pas connectées (seule
la sortie du graphe est jouée), donc pas de Sidechain matériel. La commande `--help` liste les
options de lancement (`--backend`, `--output-device`, `--midi-input`, `--midi-output`,
`--sample-rate`, `--period-size`, `--tempo`, etc.).

## Formats, dossiers et scan des plugins

- AllTogetherPlugin fonctionne en **64 bits** uniquement ; les plugins 32 bits ne sont pas acceptés.
- Les dossiers de plugins standard sont :
  - Windows : `C:\Program Files\Common Files\VST3` et `C:\Program Files\Common Files\CLAP` ;
  - Linux : `~/.vst3`, `~/.clap`, `~/.local/share/vst3`, `~/.local/share/clap`,
    `/usr/local/lib/vst3`, `/usr/local/lib/clap`, `/usr/lib/vst3`, `/usr/lib/clap` et
    `/usr/lib/x86_64-linux-gnu/vst3`.
  - Vous pouvez ajouter d'autres dossiers dans l'onglet de scan.
- Le scan tourne dans un processus séparé, un plugin à la fois, et garde une liste en cache.
  Chaque plugin a 60 secondes pour répondre, puis une seconde chance de 120 secondes s'il est
  lent. Les « coquilles » qui regroupent plusieurs plugins (WaveShell, bibliothèques CLAP
  multi-plugins) sont reconnues : le plugin exact choisi dans le navigateur est retrouvé à la
  réouverture du projet.
- Un plugin peut avoir jusqu'à 64 bus d'entrée et de sortie, avec jusqu'à 16 canaux par bus. Les
  instruments multi-sorties comme Kontakt ou HALion Sonic affichent chaque port dans une grille
  lisible ; un bouton `Outputs N` replie cette grille pour garder le nœud compact.
- **Côté Linux** : l'interface d'AllTogetherPlugin, l'hébergement VST3/CLAP, le routage audio et MIDI,
  les paramètres, l'automatisation et la version autonome fonctionnent. Les **fenêtres natives des
  plugins hébergés** et la capture de miniatures sont pour l'instant réservées à Windows : sous
  Linux, un plugin hébergé charge et traite le son normalement, mais son interface ne s'ouvre pas.
  Le raccourci clavier spécial pour REAPER/Ableton sous Windows n'est pas actif sous Linux ;
  la saisie clavier normale de l'interface fonctionne.

## Réglages et sauvegarde

- **Réglages** (icône engrenage) : Audio & MIDI de la version autonome, dossiers de wavetables
  supplémentaires, langue (`English` par défaut ou `Français`, appliquée immédiatement à toute
  l'interface), doublons VST3/CLAP, dossiers de classement et tri des listes.
- **Presets de patch** : vous pouvez marquer un preset comme favori avec une étoile et filtrer
  avec `Favorites only`. Les favoris sont enregistrés dans `browser-settings.json`.
- **Sauvegarde** : le format de patch actuel est la version 12 (nœuds modules, paramètres, canaux,
  règles de splitter, assignations macros/modulateurs/MIDI CC/aftertouch, pas de séquenceur et
  d'arpégiateur, nombre de sorties stéréo). Les projets des versions 6 à 11 restent compatibles et
  leurs anciens réglages sont convertis automatiquement.
- **Tempo et transport** : le tempo, la signature rythmique, la position et l'état lecture/arrêt du
  DAW sont transmis aux modules et aux plugins hébergés.

## Performances et affichage

- L'interface est dessinée par la carte graphique (wgpu : Direct3D 12 ou Vulkan sous Windows,
  Vulkan sous Linux), quel que soit le fabricant de carte (AMD, Intel, NVIDIA). En cas de souci,
  la variable d'environnement `WGPU_BACKEND` (`dx12`, `vulkan`, `gl`) force un mode.
- L'interface tourne à 60 images par seconde quand quelque chose bouge (modulateur animé, vumètre,
  glissement, chargement), et passe en mode très économe au repos : elle ne redessine que si vous
  touchez quelque chose, avec un rafraîchissement lent du compteur CPU/RAM. Replier les cartes de
  modules animés économise encore de la carte graphique, sans toucher au son.
- La **latence** des branches parallèles du graphe est compensée automatiquement, et la latence
  totale est affichée dans le pied de fenêtre et transmise au DAW.
- Le pied de fenêtre affiche aussi l'utilisation **CPU** et la **RAM** du processus du DAW, mises à
  jour toutes les 0,5 seconde.

## En cas de problème

- **Note bloquée** : cliquez sur `Panic MIDI` (bouton rouge). Il envoie l'arrêt de toutes les notes
  tenues par les plugins hébergés.
- **Un plugin n'apparaît pas dans la liste** : vérifiez le dossier dans l'onglet de scan, puis
  relancez le scan. Un plugin lent peut mettre jusqu'à 60 secondes, avec une seconde tentative de
  120 secondes.
- **La fenêtre d'un plugin hébergé ne s'ouvre pas sous Linux** : c'est une limitation connue de la
  version Linux, le plugin fonctionne quand même pour le son.
- **Le clavier ne répond pas dans REAPER ou Ableton sous Windows** : un correctif interne est déjà
  actif pour ces deux DAW, aucune option à régler.
- **Le son est coupé ou bizarre après une modification** : vérifiez les câbles et supprimez les
  éventuels câbles de modulation qui pilotent un volume ou un filtre vers une valeur extrême.
- **Configuration audio impossible en version autonome** : lisez le message rouge et utilisez
  `Refresh devices` ou `Defaults`. La dernière configuration valide est restaurée.

## Construire depuis les sources (facultatif, pour développeurs)

Prérequis : Rust stable et une chaîne de compilation C avec les bibliothèques audio et graphiques
du système. Sous Windows (cible `x86_64-pc-windows-msvc`), installez Visual Studio Build Tools. Sous
Linux (Ubuntu 24.04), installez les paquets de développement listés dans le README principal
(`build-essential`, `pkg-config`, les bibliothèques ALSA, X11, Wayland, OpenGL/EGL, etc.).

```powershell
cargo build --workspace
cargo test --workspace
cargo xtask bundle together-plugin --release
```

La dernière commande produit dans `target/bundled/` les versions VST3 et CLAP standard et FX, la
version autonome, le scanner `together-plugin-scan`, les wavetables fournies et les icônes.

Validation facultative avec `pluginval` (VST3) et le scanner (CLAP) :

```powershell
pluginval.exe --strictness-level 5 --validate "target\bundled\AllTogetherPlugin.vst3"
pluginval.exe --strictness-level 5 --validate "target\bundled\AllTogetherPluginFX.vst3"
together-plugin-scan.exe --plugin "target\bundled\AllTogetherPlugin.clap"
together-plugin-scan.exe --plugin "target\bundled\AllTogetherPluginFX.clap"
```

## Petit glossaire

- **DAW** : logiciel de musique (REAPER, Ableton Live, FL Studio, Bitwig, Cubase...).
- **Plugin** : petit logiciel qui s'ajoute au DAW, comme un instrument virtuel ou un effet.
- **Hôte de plugins** : programme qui en fait tourner d'autres à l'intérieur de lui.
  AllTogetherPlugin joue ce rôle.
- **VST3 / CLAP** : formats standards de plugins. Un plugin peut exister dans l'un, l'autre ou
  les deux.
- **MIDI** : langage des notes et des commandes (toucher de clavier, molette, pédale). Le MIDI ne
  contient pas de son : il décrit ce qu'il faut jouer.
- **Audio** : le son lui-même, sous forme de signal numérique.
- **Bus / port** : une voie d'entrée ou de sortie d'une boîte. Un bus peut transporter plusieurs
  canaux (par exemple stéréo = 2 canaux).
- **Câble** : liaison entre un port de sortie et un port d'entrée.
- **Sidechain** : signal audio que l'on utilise pour piloter un autre traitement (par exemple un
  compresseur qui réagit à la grosse caisse).
- **Macro** : bouton que vous créez pour piloter un ou plusieurs réglages.
- **Modulation** : fait de faire varier un réglage automatiquement, avec une macro, un LFO, une
  enveloppe, etc.
- **LFO** : « oscillateur basse fréquence », produit une onde lente pour animer un réglage.
- **ADSR** : les quatre étapes d'une enveloppe : Attaque, Décroissance, Maintien, Relâche.
- **Wavetable** : table de formes d'onde que l'on parcourt pour changer le timbre d'un son.
- **FM** : modulation de fréquence, technique où un opérateur en module un autre pour créer des
  timbres riches.
- **Patch / preset** : ensemble de réglages sauvegardé, réutilisable.
- **Latence** : petit délai entre l'envoi du son et son audition, exprimé en millisecondes.
- **Buffer** : taille des paquets de son traités à la fois. Plus il est petit, plus la latence est
  faible, mais plus l'ordinateur doit être rapide.
- **Fréquence d'échantillonnage** : nombre de mesures du son par seconde (44100, 48000 Hz...).
