# ntfy

- Moli envoie ses notifications à un sujet [ntfy](https://ntfy.sh), sur `https://ntfy.sh`
  ou sur un serveur ntfy auto-hébergé, par son API HTTP publique. Un seul appel HTTPS
  sortant : aucune appli Moli sur le téléphone, aucun Telegram, aucun accès entrant.
- Un appareil « ntfy » par instance, avec un point `push` en écriture, comme un
  téléphone de l'appli Moli ou un appareil Pushover : le canal `telephone` des
  automatismes et les rappels de l'assistant le trouvent sans rien changer ailleurs.
- Configuration : `server` (défaut `https://ntfy.sh`), `topic` (obligatoire, 1 à 64
  caractères parmi lettres, chiffres, `-` et `_`), `priority` (1 à 5, 3 par défaut),
  `per_minute` (1 à 30, 5 par défaut) et `per_hour` (`per_minute` à 600, 30 par défaut).
  Le sujet est en pratique un secret porteur : préférer un sujet long et aléatoires sur
  `ntfy.sh`, ou un serveur auto-hébergé. Le texte reste visible du serveur ntfy et des
  services de notification ; il n'y a pas de chiffrement de bout en bout.
- Jeton facultatif : le secret `token` (rangé dans le coffre) part en
  `Authorization: Bearer …` pour un sujet protégé par l'authentification ntfy. Sans
  jeton, le sujet doit être public (ou le serveur sans authentification).
- Texte : « Titre » sur la première ligne, puis le message (une seule ligne devient un
  message titré « Moli »). Titre coupé à 250 caractères, message à 1 024. Le titre et le
  message accentués passent par des mots encodés RFC 2047 (`X-Title`, `X-Message`), que
  ntfy décode.
- Image jointe : l'image d'une caméra dans le nœud `notify` part en pièce jointe par un
  `PUT` sur le sujet (`Filename: moli.jpg`, `X-Message` pour le texte) ; types pris dans
  la liste fixe de `moli-net` (JPEG, PNG, WebP, GIF), 10 Mo au plus. Plus grande, ou
  mauvais type, le texte part seul. Un échec réseau ou 5xx fait repartir le texte seul.
- Plafond par instance : au-delà, le message est refusé et journalisé. Les refus 4xx et
  les 5xx ne font échouer que le message en cours ; le sujet et le jeton ne sont jamais
  dans une erreur ni dans le `Debug`.
- Côté téléphone : le web-app ntfy (`https://ntfy.sh/app`, installable comme PWA, avec
  Web Push en arrière-plan ; sur iOS, l'ajouter à l'écran d'accueil) permet de suivre le
  sujet sans installer l'application native. Sans PWA ni permission de notifications,
  le navigateur n'affiche les messages que lorsque l'onglet est ouvert.
- Vérifié sur un faux serveur (texte, accents RFC 2047, image PUT, repli texte, refus,
  5xx, coupure, plafond). Compte réel : à confirmer.
