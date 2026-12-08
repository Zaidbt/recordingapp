# Vox Studio 🎙️

Application Windows pour **enregistrer, nettoyer et masteriser des voix off** : shorts de 30 s comme
vidéos YouTube de 15 min et plus (histoires, documentaires).

- **Enregistrement sans limite de durée.** Le son est écrit sur le disque en continu, pas gardé en
  mémoire. Si l'appli plante, tu perds au plus une demi-seconde.
- **Traitement automatique « qualité studio »** réglé d'après l'analyse de ta voix :
  - réduction de bruit par IA (RNNoise) ;
  - coupe-bas (filtre des graves) ;
  - atténuation des respirations ;
  - égaliseur 5 bandes ;
  - contrôle des pics, compresseur, de-esser ;
  - volume final normalisé en LUFS (-14 pour YouTube) avec un limiteur.
- **Mode manuel.** Chaque réglage reste accessible, avec la courbe d'égaliseur en direct et la
  comparaison **Original / Traité** (touche `A`).
- **Montage non destructif.** Couper, garder une sélection, annuler et rétablir, **raccourcir
  automatiquement les pauses trop longues**. Le fichier d'origine n'est jamais modifié.
- **Enregistrer par-dessus une erreur** (« punch & roll ») : place le curseur avant l'erreur, choisis
  « Remplacer depuis le curseur », puis appuie sur `R`.
- **Export WAV** 48 kHz, en 24 ou 16 bits, mono ou stéréo, du projet entier ou de la sélection.
- **Import** de fichiers wav, mp3, m4a, flac et ogg, pour traiter des voix déjà enregistrées.

## Installer

1. Va dans l'onglet **Releases** du dépôt, ou **Actions → dernier build → Artifacts**.
2. Télécharge `Vox Studio_x.y.z_x64-setup.exe` et lance-le.
3. L'installeur n'est pas signé. Si Windows affiche « Windows a protégé votre ordinateur », clique sur
   **Informations complémentaires → Exécuter quand même**.

Les projets sont enregistrés dans `Documents\Vox Studio\`.

## Premier réglage avec une carte son (ex. Arturia MiniFuse)

1. **Paramètres Windows → Confidentialité → Microphone** : active **« Autoriser les applications de
   bureau à accéder au microphone »**. Sans ça, l'appli n'enregistre que du silence.
2. Dans Vox Studio, en haut à droite, choisis ta carte son, puis l'**entrée** où le micro est branché.
   Les vu-mètres montrent quelle entrée reçoit du signal.
3. Règle le **GAIN** de l'entrée sur la carte son : en parlant normalement, la barre doit monter
   jusqu'au jaune, jamais dans le rouge. Le panneau « Niveau de la voix » doit indiquer entre -30 et
   -12 dBFS.
4. Dans le **Panneau de configuration Son → Enregistrement → ta carte → Propriétés → Avancé**,
   choisis **48000 Hz** si possible. 44 100 Hz fonctionne aussi : l'appli convertit.
5. Micro **dynamique** (SM7B, Rode PodMic…) : la réduction de bruit aura très peu à faire. Micro
   **statique** dans une pièce qui résonne : laisse l'Auto, il augmente la réduction de bruit et
   l'atténuation des respirations.

## Raccourcis

| Touche | Action |
|---|---|
| `Espace` | Lecture / pause (lit la sélection s'il y en a une) |
| `R` | Démarrer / arrêter l'enregistrement |
| Glisser sur l'onde | Sélectionner · `Maj`+clic pour étendre la sélection |
| `Suppr` | Couper la sélection |
| `Ctrl+Z` / `Ctrl+Y` | Annuler / rétablir |
| Molette / `Maj`+molette | Zoomer / défiler · `0` = tout afficher |
| `←` / `→` | Avancer ou reculer d'1 s (`Maj` : 5 s) |
| `A` | Comparer Original / Traité (volumes égalisés) |
| `Ctrl+E` | Exporter |

## Performances (mesurées)

Sur 75 s de vraie voix (mesures faites dans le conteneur Linux de développement) :

- import et réduction de bruit IA : **0,4 s** ;
- analyse : **0,2 s** ;
- calcul du volume : **1,7 s** ;
- export : **0,5 s**.

Pour 15 min d'audio, il faut donc compter environ 5 s d'import et de nettoyage, et quelques secondes
d'export.

Le montage modifie seulement une liste de morceaux, pas l'audio : couper reste instantané, même sur
une heure d'enregistrement. Les fichiers audio sont lus directement depuis le disque (mémoire
projetée), donc la mémoire utilisée reste faible quelle que soit la durée.

Résultat sur une voix bruitée de test : -14,7 LUFS (cible -14), crête vraie de -1,1 dBTP, rapport
voix/bruit passé de 23 dB à 37 dB.

## Architecture

```
engine/      moteur audio en Rust, testable sans interface
  dsp.rs       filtres, expandeur, compresseur, de-esser, limiteur à anticipation
  chain.rs     chaîne de traitement de la voix (réglages relatifs au niveau de la voix)
  analysis.rs  analyse : niveau, bruit, hauteur, équilibre tonal, sifflantes → réglages Auto
  denoise.rs   réduction de bruit IA (RNNoise, Rust pur)
  timeline.rs  montage non destructif (liste de morceaux, fondus de 4 ms aux coupes)
  project.rs   projets, volume LUFS, export, import
src-tauri/   application de bureau : micro (cpal/WASAPI), lecture temps réel, commandes
src/         interface (TypeScript, sans framework)
```

Développement :

```bash
npm install
npm run tauri dev            # lancer l'appli
cargo test -p vox-engine     # tests du moteur
npm run dev                  # interface seule dans le navigateur (faux backend)
cargo run --release -p vox-engine --example process_file -- entree.wav sortie.wav
```

Chaque push sur `main` compile l'installeur Windows (GitHub Actions). Un tag `v*` publie une Release.

## Feuille de route

- **V2 : montage par le texte.** Transcription locale (Whisper), suppression d'une phrase en la
  supprimant dans le texte, retrait des « euh ».
- **V3 : détection des prises répétées** (garder la dernière), presets « Histoire », « Documentaire »
  et « Short », export MP3.
