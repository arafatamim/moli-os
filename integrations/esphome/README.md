# Appareil ESPHome (API native)

- API native d'ESPHome sur TCP 6053, chiffrée par `Noise_NNpsk0_25519_ChaChaPoly_SHA256`, écrite
  sans bibliothèque ESPHome : `crates/moli-esphome/src/noise.rs` (spécification Noise, primitives
  `ring`), `frame.rs` (trames, handshake), `api.rs` (messages d'après `api.proto`, ESPHome 2026.3).
- Une connexion gardée ouverte (l'appareil redémarre au bout de 15 min sans client), pings toutes
  les 20 s, reconnexion à attente croissante.
- Origine : rien de repris. Pas de fixture : le handshake et les trames sont testés contre un
  répondeur écrit avec les mêmes primitives ; la vérification réelle se fait sur l'appareil (une
  mauvaise clé y donne « Handshake MAC failure »).

## Lumières

Sur un appareil qui n'est pas un satellite, chaque entité `light` dont
`supported_color_modes` contient un mode pris en charge devient des points (les lumières de
catégorie `config` ou `diagnostic` et celles cachées par défaut sont ignorées, comme les autres
entités) :

- `on` toujours : booléen lisible et inscriptible (`OnOff`), allume ou éteint la lumière ;
- `brightness` si un mode autre que `on_off` est annoncé : nombre de 1 à 100 %, en pourcentage
  (`Brightness`), la commande envoie la luminosité ESPHome de 0 à 1 ;
- `color_temp` si `COLOR_TEMPERATURE` ou `RGB_COLOR_TEMPERATURE` est annoncé et que
  `min_mireds > 0` avec `max_mireds > min_mireds` : nombres entiers en kelvin (`K`,
  `ColorTemp`) de `1e6 / max_mireds` (le plus chaud) à `1e6 / min_mireds` (le plus froid, car
  `min_mireds` est la température la plus froide). La commande passe en mode
  `COLOR_TEMPERATURE` (11) et envoie des mireds ;
- `color` si `RGB`, `RGB_WHITE` ou `RGB_COLOR_TEMPERATURE` est annoncé : texte `#rrggbb`
  minuscule en lecture (`Color`) ; en écriture, `#rrggbb` est accepté sans tenir compte de la
  casse et passe en mode `RGB` (35) avec trois canaux de 0 à 1.

Un seul luminaire exposé garde les clés simples `on`, `brightness`, `color_temp`, `color` que
le tableau de bord attend. Avec plusieurs luminaires, ou si une clé simple entre en collision
avec un point existant (capteur, interrupteur…), chaque point est préfixé par
`<base>_` où `base` est l'`object_id` de l'entité (sinon son nom) réduit en clé
(`tuya_bulb_on`, `tuya_bulb_brightness`…), avec un suffixe numérique si deux luminaires
partagent la même base ; les libellés deviennent alors « <nom du luminaire> <libellé du
point> ».

**Limite** : les modes `COLD_WARM_WHITE` et `RGB_COLD_WARM_WHITE` ne sont pas pilotés
séparément par Moli. Un luminaire qui ne les annonce qu'eux est exposé seulement avec `on`
(et `brightness`), sans fausse température de couleur ; ses canaux blancs et ses effets sont
ignorés. Les états sont publiés depuis `LightStateResponse` : `on` toujours, `brightness`
arrondi de 0 à 100, `color_temp` seulement en mode température de couleur (11 ou 47) et si la
valeur en mireds est finie et positive, `color` seulement en mode RGB (35, 39 ou 47), jamais
en mode température de couleur ; en mode température de couleur (11) le point `color` est
effacé (`null`), et en mode RGB (35 ou 39) le point `color_temp` l'est aussi (le mode 47 garde
les deux).

## Migration

Un appareil qui n'est pas un satellite (prise, lecteur P1…) et qui était déjà installé change de
points à la mise à jour : `state`, `volume`, `muted`… laissent la place à un point par entité
(capteurs, capteurs binaires, capteurs texte, interrupteurs, nombres, listes de choix,
lumières). Un automatisme ou une carte qui visait les anciens points est à refaire sur les
nouveaux.
