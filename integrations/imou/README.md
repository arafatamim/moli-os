# Imou (Bulb Cam 2C)

- Origine : protocole DVRIP (TCP 37777), image ONVIF (HTTP 80, digest MD5) et recette du
  projecteur repris du projet `imou-local-control` (licence GPL-3.0), vérifiés sur une
  Imou IPC-S6D-3M0WEB (Bulb Cam 2C, micrologiciel `2.802.0000000.1.R`), puis portés en
  Rust dans `crates/moli-imou`.
- Mise en place :
  1. Donner à la caméra une adresse fixe sur le réseau de la maison (`host` de la config).
  2. Ranger le compte `admin` et son mot de passe dans le coffre, par un tube, jamais en
     clair dans un fichier :

     ```sh
     printf %s "$U" | moli-os secrets set imou username
     printf %s "$P" | moli-os secrets set imou password
     ```
  3. Déclarer l'instance :

     ```toml
     [[driver]]
     id = "imou"
     kind = "imou"
     [driver.options]
     host = "192.168.1.x"
     # port = 37777              # DVRIP
     # snapshot_port = 80        # ONVIF HTTP
     # name = "Caméra du jardin" # nom proposé
     # live_stream = "jardin"     # flux go2rtc pour le direct WebRTC
     # go2rtc_host = "127.0.0.1" # défaut
     # go2rtc_port = 1984        # défaut
     # ffmpeg = "ffmpeg"         # chemin de ffmpeg sur l'hôte de Moli
     ```
  4. `moli-os check-config`, puis redémarrer Moli. L'appareil apparaît comme caméra
     (`spotlight` écrivable, `motion` et `person` en lecture) et fournit ses images à la
     demande.
- Direct WebRTC (facultatif) : un go2rtc latéral lit le flux RTSP principal de la caméra
  (`/cam/realmonitor?channel=1&subtype=0`). Exemple de configuration go2rtc avec des
  identifiants fictifs à remplacer :

  ```yaml
  streams:
    jardin:
      - rtsp://admin:motdepasse@192.168.1.20:554/cam/realmonitor?channel=1&subtype=0
  ```

  Régler ensuite `live_stream = "jardin"` dans `[driver.options]` ; `go2rtc_host`
  (défaut `127.0.0.1`) et `go2rtc_port` (défaut `1984`) désignent l'API de ce go2rtc.
  Seule la signalisation (`POST /api/webrtc?src=<flux>` avec l'offre SDP, réponse en 9 s
  au plus) passe par Moli : la vidéo va du navigateur à go2rtc en WebRTC, directement.
  go2rtc n'a pas de mot de passe par défaut : le garder sur le réseau de la maison,
  jamais exposé.
- Enregistrements microSD (lecture seule) : l'appareil fournit un `ReviewSource`, donc la vue
  « Passé » du navigateur s'ouvre d'elle-même. La timeline liste les clips `.dav` de la carte
  par DVRIP `mediaFileFind` (clips de 5 minutes ; plages converties avec le fuseau et l'heure
  d'été de la caméra, clips contigus fusionnés). Un clic lit une plage par RTSP
  `/cam/playback?channel=1&subtype=0` avec `ffmpeg`, renvoyée en MP4 fragmenté (`-c copy`,
  H.264/AAC, flux d'enregistrement 640×352). La lecture avance à peu près en temps réel : elle
  prend environ la durée demandée (pas d'accélération ; le chemin 8086 `/vod/playback.xav`
  est cassé sur ce micrologiciel). Une seule lecture à la fois. `ffmpeg` doit être installé
  sur l'hôte de Moli (`ffmpeg` par défaut, chemin réglable par l'option `ffmpeg`).
- Événements : ils viennent des clips d'événement de la microSD (`Flags` contenant `Event`,
  `Events` valant `VideoMotion` ou `SmartMotionHuman`) et apparaissent dans la timeline
  (marqueurs) et la carte « Derniers événements » une fois le clip d'événement finalisé sur la
  carte ; la livraison poussée par DVRIP est reçue sur ce micrologiciel (connexion `eventManager.attach`, notifications `client.notifyEventStream`). La photo d'un événement
  est capturée sur le flux de relecture RTSP au début de l'événement (au plus cinq secondes),
  et les vignettes/images sont gardées en mémoire (64 au plus) pour partager une seule capture.
  Un clip d'événement (`EventClip`) se lit par la même relecture MP4 fragmenté que les
  enregistrements.
- Ce qui est vérifié sur l'appareil : la connexion DVRIP et l'identité, l'image ONVIF, et
  la recette du projecteur (`Lighting_V2` ligne `WhiteLight` en `Manual` à 100 %, puis
  `CoaxialControlIO.control` IO 1 pour allumer, IO 2 pour éteindre).
- Limites connues : l'état du projecteur n'est pas relisible (`CoaxialControlIO.getStatus`
  renvoie `InterfaceNotFound`) ; il est `null` à la connexion et après une déconnexion, et
  seuls les ordres acceptés par Moli le mettent à jour. Les événements sont écoutés sur la
  même connexion (`eventManager.attach`) et arrivent en `client.notifyEventStream` ; sur ce
  micrologiciel la détection de personne est envoyée sous le code générique `Intelligent` et
  alimente le point `person` (les codes `VideoMotion` et `SmartMotionHuman` restent reconnus
  ailleurs). Le cache physique de l'objectif (mode
  confidentialité) n'est commandable que par le cloud Imou sur ce micrologiciel. Pas de PTZ
  ni de sirène en v1. Le direct WebRTC dépend d'un go2rtc à côté et n'a pas encore été
  essayé contre la caméra réelle ; seule la signalisation passe par Moli. La relecture
  microSD par `ffmpeg` n'a pas encore été essayée contre la caméra réelle.
- Aucune fixture capturée en fichier : les tests unitaires utilisent des valeurs fictives.
