# Onboarding : Imou

1. Demander : l'adresse IP de la caméra (lui réserver une adresse fixe sur le réseau de la
   maison) et les identifiants de l'administration locale (`admin` et le mot de passe défini
   dans l'appli Imou, jamais ceux du cloud).
2. Il faut une clé maître : le pilote lit `username` et `password` dans le coffre chiffré.
3. L'humain range les identifiants lui-même, par un tube : `printf %s "$U" | moli-os secrets
   set imou username`, puis `printf %s "$P" | moli-os secrets set imou password`.
4. Déclarer `kind = "imou"`, `host = "<ip>"` (facultatif : `port`, `snapshot_port`, `name`,
   `live_stream`, `go2rtc_host`, `go2rtc_port`, `ffmpeg`) ; `moli-os check-config`, redémarrer.
5. Direct WebRTC (facultatif, seulement si la maison le choisit) : un go2rtc latéral lit
   le flux RTSP principal (`/cam/realmonitor?channel=1&subtype=0`). Exemple avec des
   identifiants fictifs :

   ```yaml
   streams:
     jardin:
       - rtsp://admin:motdepasse@192.168.1.20:554/cam/realmonitor?channel=1&subtype=0
   ```

   Puis `live_stream = "jardin"`, avec `go2rtc_host` (défaut
   `127.0.0.1`) et `go2rtc_port` (défaut `1984`). Seule la signalisation passe par Moli ;
   la vidéo va du navigateur à go2rtc en WebRTC. go2rtc reste sur le réseau de la maison,
   jamais exposé (il n'a pas de mot de passe par défaut).
6. Enregistrements microSD : l'appareil expose un `ReviewSource`, la vue « Passé » du
   navigateur s'ouvre donc d'elle-même. La timeline liste les clips `.dav` de 5 minutes par
   DVRIP `mediaFileFind` (clips contigus fusionnés, plages converties avec le fuseau et
   l'heure d'été de la caméra). La lecture passe par RTSP `/cam/playback?channel=1&subtype=0`
   et `ffmpeg` en MP4 fragmenté, à peu près en temps réel (compter environ la durée du clip ;
   pas d'accélération, le chemin 8086 `/vod/playback.xav` est cassé sur ce micrologiciel),
   flux d'enregistrement 640×352, une seule lecture à la fois. Installer `ffmpeg` sur l'hôte
   de Moli (option `ffmpeg`, défaut `"ffmpeg"`). Les événements poussés par DVRIP arrivent
   (`client.notifyEventStream`) ; sur ce micrologiciel la détection de personne est envoyée
   sous le code générique `Intelligent` et alimente `person`.
7. Tester sans réveiller de pièce protégée : l'appareil apparaît comme caméra et une image
   s'affiche (`/api/devices/<id>/snapshot`). Le point `spotlight` allume et éteint le
   projecteur ; `motion` et `person` passent à vrai sur une détection si le micrologiciel
   les envoie. Une demande de direct (`/api/devices/<id>/live`) ne réussit que si
   `live_stream` est réglé et go2rtc joignable. Dans la vue « Passé », la timeline des
   enregistrements s'affiche et un clic lance la lecture. Remettre l'état initial
   (projecteur éteint) après l'essai.
