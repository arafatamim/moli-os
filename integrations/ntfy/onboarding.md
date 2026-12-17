# Onboarding : ntfy

1. Choisir un sujet long et aléatoire (par exemple 24 caractères ou plus), ou créer un
   sujet sur un serveur ntfy auto-hébergé. Le sujet fonctionne comme un mot de passe :
   ne pas le mettre dans le dépôt ni dans une conversation.
2. Sur le téléphone, ouvrir `https://ntfy.sh/app` (ou l'adresse du serveur), s'abonner
   au sujet, puis installer la web-app comme PWA et autoriser les notifications (Web
   Push) pour les recevoir aussi en arrière-plan. Sur iOS, « Ajouter à l'écran
   d'accueil » avant d'autoriser les notifications.
3. Déclarer le pilote dans `moli.toml` :

   ```toml
   [[driver]]
   id = "ntfy"
   kind = "ntfy"

   [driver.options]
   topic = "<sujet-aléatoire>"
   # server = "https://ntfy.sh"   # défaut ; ou https://ntfy.example.tld
   # priority = 3                 # 1 (min) à 5 (max)
   # per_minute = 5
   # per_hour = 30
   ```

4. Si le sujet est protégé par un jeton ntfy, le ranger par un tube, jamais collé :
   `printf %s "$NTFY_TOKEN" | moli-os secrets set ntfy token`. Sans jeton, le sujet doit
   être accessible en publication.
5. `moli-os check-config`, redémarrer Moli, puis tester le point `push` de l'appareil
   `ntfy` avec un texte court. Pour un automatisme, utiliser le canal `telephone` (comme
   Pushover ou l'appli Moli).
6. Vérifier que la notification arrive avec le bon titre et, pour une image de caméra,
   la pièce jointe. Un refus 403/401 indique généralement un jeton manquant ou un sujet
   protégé.
