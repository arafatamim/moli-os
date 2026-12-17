//! ntfy, straight to a topic: Moli's notifications reach a phone through the
//! ntfy web app (as a PWA with Web Push) or its native app, with no Moli app,
//! no pairing and no Telegram. One outbound HTTPS call to the configured ntfy
//! server; the topic and optional access token stay out of logs and errors.
//!
//! One device, « ntfy », whose `push` point sends its text, like a phone
//! paired through the Moli app: the « Téléphone » channel of automations and
//! the assistant's reminders reach it with nothing changed elsewhere. A
//! camera's image rides as a PUT attachment.
//!
//! - **Topic** is a bearer secret in practice: use a long random topic on
//!   ntfy.sh, or a self-hosted server. **Token** is optional, stored in the
//!   vault, and sent as a bearer token.
//! - **A cap per instance** (a few messages a minute, a few dozen an hour)
//!   keeps a runaway automation from filling the topic.
//! - **Text stays text**, with the title and message cut to ntfy's limits
//!   instead of refused; a camera image is attached when its type and size
//!   fit, otherwise the text leaves alone.

mod api;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use api::{Client, Failure, Message, Options, Web};
use moli_core::{Access, Device, DeviceId, Kind, PointSpec, Semantic, Value};
use moli_net::WebUrl;
use moli_runtime::media::Image;
use moli_runtime::{BoxFuture, Driver, DriverCtx};
use serde::Deserialize;
use tokio::time::Instant;

const TOKEN: &str = "token";
const MAX_TITLE: usize = 250;
const MAX_BODY: usize = 1024;
const MAX_TOPIC: usize = 64;
const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The ntfy server, for example `https://ntfy.sh`.
    #[serde(default = "default_server")]
    pub server: String,
    /// The topic to publish to; treat it as a secret.
    pub topic: String,
    /// ntfy priority: 1 (min) to 5 (max); 3 by default.
    #[serde(default = "default_priority")]
    pub priority: u8,
    /// Messages at most in a minute.
    #[serde(default = "default_per_minute")]
    pub per_minute: u32,
    /// Messages at most in an hour.
    #[serde(default = "default_per_hour")]
    pub per_hour: u32,
}

fn default_server() -> String {
    "https://ntfy.sh".into()
}

const fn default_priority() -> u8 {
    3
}

const fn default_per_minute() -> u32 {
    5
}

const fn default_per_hour() -> u32 {
    30
}

#[derive(Debug)]
pub struct Ntfy {
    config: Config,
    url: WebUrl,
}

impl Ntfy {
    pub fn new(config: Config) -> anyhow::Result<Self> {
        anyhow::ensure!(
            topic_ok(&config.topic),
            "topic: letters, digits, - and _ only, 1 to 64 characters"
        );
        anyhow::ensure!(
            (1..=5).contains(&config.priority),
            "priority: from 1 to 5"
        );
        anyhow::ensure!(
            (1..=30).contains(&config.per_minute),
            "per_minute: from 1 to 30"
        );
        anyhow::ensure!(
            (config.per_minute..=600).contains(&config.per_hour),
            "per_hour: from per_minute to 600"
        );
        let url = WebUrl::parse(&config.server)?;
        anyhow::ensure!(
            !url.path.contains('?') && !url.path.contains('#'),
            "server: an address without a query or fragment"
        );
        Ok(Self { config, url })
    }
}

impl Driver for Ntfy {
    fn kind(&self) -> &'static str {
        "ntfy"
    }

    fn run<'a>(&'a self, ctx: &'a mut DriverCtx) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(run(&self.config, &self.url, ctx))
    }
}

fn topic_ok(topic: &str) -> bool {
    !topic.is_empty()
        && topic.len() <= MAX_TOPIC
        && topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// « Title\nMessage », or just a message (titled « Moli »), cut to ntfy's
/// limits rather than refused.
fn message(text: &str) -> Option<Message> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (title, body) = match text.split_once('\n') {
        Some((t, b)) if !t.trim().is_empty() && !b.trim().is_empty() => (t.trim(), b.trim()),
        _ => ("Moli", text),
    };
    Some(Message {
        title: cut(title, MAX_TITLE),
        body: cut(body, MAX_BODY),
    })
}

fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max - 1).collect();
    cut.push('…');
    cut
}

/// The messages that left in the last hour, to keep to the instance's cap.
#[derive(Debug)]
struct Cap {
    per_minute: usize,
    per_hour: usize,
    sent: VecDeque<Instant>,
}

impl Cap {
    fn new(config: &Config) -> Self {
        Self {
            per_minute: config.per_minute as usize,
            per_hour: config.per_hour as usize,
            sent: VecDeque::new(),
        }
    }

    /// One more message may leave now (and is counted).
    fn take(&mut self, now: Instant) -> bool {
        while self
            .sent
            .front()
            .is_some_and(|t| now.duration_since(*t) >= HOUR)
        {
            self.sent.pop_front();
        }
        let last_minute = self
            .sent
            .iter()
            .filter(|t| now.duration_since(**t) < MINUTE)
            .count();
        if last_minute >= self.per_minute || self.sent.len() >= self.per_hour {
            return false;
        }
        self.sent.push_back(now);
        true
    }
}

/// The instance's sending: options and cap.
struct Sender {
    client: Client,
    options: Options,
    cap: Cap,
}

impl Sender {
    fn new(client: Client, config: &Config) -> Self {
        Self {
            client,
            options: Options {
                priority: config.priority,
            },
            cap: Cap::new(config),
        }
    }

    fn take(&mut self, text: &str, now: Instant) -> Result<Message, String> {
        let Some(message) = message(text) else {
            return Err(moli_i18n::tr!("pilotes.ntfy.message_vide"));
        };
        if !self.cap.take(now) {
            tracing::warn!(
                per_minute = self.cap.per_minute,
                per_hour = self.cap.per_hour,
                "ntfy: over the cap, message refused"
            );
            return Err(moli_i18n::tr!(
                "pilotes.ntfy.trop_de_messages",
                per_minute = self.cap.per_minute,
                per_hour = self.cap.per_hour
            ));
        }
        Ok(message)
    }

    async fn push(&mut self, text: &str, now: Instant) -> Result<(), String> {
        let message = self.take(text, now)?;
        self.client
            .send(&message, &self.options, None)
            .await
            .map_err(|failure| failure.text())
    }
}

/// A message with an image, sent on its own (an upload may take longer than
/// the hub waits for a driver): its answer comes back to the run loop. If the
/// image cannot leave because of the network or server, the text leaves alone.
async fn send_with_image(
    client: Client,
    options: Options,
    message: Message,
    image: Arc<Image>,
) -> Result<(), Failure> {
    match client.send(&message, &options, Some(&image)).await {
        Err(Failure::Network(_) | Failure::Server { .. }) => {
            tracing::warn!("ntfy: the message with its image failed, the text leaves alone");
            client.send(&message, &options, None).await
        }
        answered => answered,
    }
}

fn describe(ctx: &DriverCtx, id: &DeviceId, url: &WebUrl) -> Device {
    Device {
        id: id.clone(),
        instance: ctx.instance().clone(),
        native_name: "ntfy".into(),
        manufacturer: Some("ntfy".into()),
        model: Some(url.host.clone().into()),
        description: Some(moli_i18n::tr!("pilotes.ntfy.description").into()),
        native_room: None,
        members: Vec::new(),
        points: vec![PointSpec {
            key: "push".into(),
            label: moli_i18n::tr!("pilotes.ntfy.envoyer").into(),
            kind: Kind::Text,
            access: Access {
                read: false,
                write: true,
            },
            unit: None,
            semantic: Semantic::Other,
        }],
    }
}

async fn park(ctx: &DriverCtx, id: &DeviceId, reason: String) -> anyhow::Result<()> {
    ctx.set_availability(id, false);
    ctx.wait_for(reason);
    ctx.cancelled().await;
    Ok(())
}

async fn run(config: &Config, url: &WebUrl, ctx: &mut DriverCtx) -> anyhow::Result<()> {
    let id = ctx.device_id("ntfy");
    ctx.upsert_device(describe(ctx, &id, url));
    let token = ctx
        .secret(TOKEN)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    if token
        .as_deref()
        .is_some_and(|token| !token.bytes().all(|b| (0x21..=0x7e).contains(&b)))
    {
        return park(ctx, &id, moli_i18n::tr!("pilotes.ntfy.jeton_invalide")).await;
    }
    let web: Arc<dyn Web> = Arc::new(api::Internet);
    let client = Client::new(web, url.clone(), config.topic.clone(), token);
    ctx.set_availability(&id, true);
    ctx.ready();
    tracing::info!(instance = %ctx.instance(), host = %url.host, "ntfy ready");

    let mut sender = Sender::new(client, config);
    let publisher = ctx.media_publisher();
    // The answers of the messages sent with an image, as they come.
    let (answered, mut answers) = tokio::sync::mpsc::unbounded_channel::<Result<(), Failure>>();
    loop {
        let command = tokio::select! {
            command = ctx.next_command() => command,
            Some(sent) = answers.recv() => {
                if let Err(failure) = sent {
                    tracing::warn!(error = %failure.text(), "ntfy: message with an image not sent");
                    publisher.tell("ntfy", moli_i18n::tr!("pilotes.ntfy.non_envoye", erreur = failure.text()));
                }
                continue;
            }
        };
        let Some(command) = command else { break };
        let result = match (&*command.key, &command.value) {
            ("push", Value::Text(text)) => {
                if let Some(image) = command.attachment.clone().filter(|i| api::attachable(i)) {
                    match sender.take(text, Instant::now()) {
                        Ok(message) => {
                            let task = send_with_image(
                                sender.client.clone(),
                                sender.options.clone(),
                                message,
                                image,
                            );
                            let answered = answered.clone();
                            tokio::spawn(async move {
                                let _ = answered.send(task.await);
                            });
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    sender.push(text, Instant::now()).await
                }
            }
            ("push", _) => Err(moli_i18n::tr!("pilotes.ntfy.message_texte")),
            _ => Err(moli_i18n::tr!(
                "pilotes.ntfy.ne_s_ecrit_pas",
                point = command.key
            )),
        };
        command.reply(result);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::api::fake::{Fake, Reply};
    use super::*;

    fn config() -> Config {
        Config {
            server: default_server(),
            topic: "mytopic".into(),
            priority: default_priority(),
            per_minute: default_per_minute(),
            per_hour: default_per_hour(),
        }
    }

    fn client(web: &Arc<Fake>) -> Client {
        Client::new(
            Arc::clone(web) as Arc<dyn Web>,
            WebUrl::parse(&default_server()).unwrap(),
            "mytopic".into(),
            None,
        )
    }

    #[test]
    fn the_configuration_is_checked() {
        assert!(Ntfy::new(config()).is_ok());
        let bad = [
            Config {
                topic: String::new(),
                ..config()
            },
            Config {
                topic: "bad topic".into(),
                ..config()
            },
            Config {
                topic: "x".repeat(65),
                ..config()
            },
            Config {
                server: "ntfy.sh".into(),
                ..config()
            },
            Config {
                server: "https://ntfy.sh/?x=1".into(),
                ..config()
            },
            Config {
                priority: 0,
                ..config()
            },
            Config {
                priority: 6,
                ..config()
            },
            Config {
                per_minute: 0,
                ..config()
            },
            Config {
                per_minute: 10,
                per_hour: 5,
                ..config()
            },
            Config {
                per_hour: 601,
                ..config()
            },
        ];
        for config in bad {
            assert!(Ntfy::new(config.clone()).is_err(), "{config:?}");
        }
    }

    #[test]
    fn messages_are_shaped_and_cut() {
        assert_eq!(message("  \n "), None);
        let m = message("Lave-linge\nLe linge est prêt").unwrap();
        assert_eq!(
            (m.title.as_str(), m.body.as_str()),
            ("Lave-linge", "Le linge est prêt")
        );
        let m = message("Une ligne").unwrap();
        assert_eq!((m.title.as_str(), m.body.as_str()), ("Moli", "Une ligne"));
        let m = message("Titre\nligne 1\nligne 2").unwrap();
        assert_eq!(m.body, "ligne 1\nligne 2");
        let m = message(&format!("{}\n{}", "t".repeat(300), "é".repeat(2000))).unwrap();
        assert_eq!(m.title.chars().count(), MAX_TITLE);
        assert_eq!(m.body.chars().count(), MAX_BODY);
        assert!(m.title.ends_with('…') && m.body.ends_with('…'));
    }

    #[test]
    fn the_cap_counts_a_minute_and_an_hour() {
        let mut cap = Cap::new(&Config {
            per_minute: 2,
            per_hour: 3,
            ..config()
        });
        let t = Instant::now();
        assert!(cap.take(t));
        assert!(cap.take(t));
        assert!(!cap.take(t + Duration::from_secs(59)));
        assert!(cap.take(t + MINUTE));
        assert!(!cap.take(t + Duration::from_secs(1800)));
        assert!(!cap.take(t + HOUR - Duration::from_secs(1)));
        assert!(cap.take(t + HOUR));
    }

    #[tokio::test]
    async fn a_push_leaves() {
        let web = Arc::new(Fake::default().then(Fake::ok()));
        let mut sender = Sender::new(client(&web), &config());
        assert_eq!(
            sender.push("Poubelles\nSortir le bac jaune", Instant::now()).await,
            Ok(())
        );
        assert_eq!(web.asked().len(), 1);
    }

    #[tokio::test]
    async fn an_empty_push_asks_nothing() {
        let web = Arc::new(Fake::default());
        let mut sender = Sender::new(client(&web), &config());
        assert!(
            sender
                .push("   ", Instant::now())
                .await
                .is_err()
        );
        assert!(web.asked().is_empty());
    }

    #[tokio::test]
    async fn over_the_cap_nothing_leaves() {
        let web = Arc::new(
            Fake::default()
                .then(Fake::ok())
                .then(Fake::ok()),
        );
        let mut sender = Sender::new(
            client(&web),
            &Config {
                per_minute: 1,
                ..config()
            },
        );
        let t = Instant::now();
        assert_eq!(sender.push("un", t).await, Ok(()));
        assert!(sender.push("deux", t).await.is_err());
        assert_eq!(web.asked().len(), 1);
        assert_eq!(sender.push("trois", t + MINUTE).await, Ok(()));
    }

    #[tokio::test]
    async fn an_image_failure_falls_back_to_text() {
        let web = Arc::new(
            Fake::default()
                .then(Reply::Down)
                .then(Fake::ok()),
        );
        let sender = Sender::new(client(&web), &config());
        let image = Arc::new(Image {
            content_type: "image/jpeg".into(),
            bytes: vec![0xff, 0xd8, 0xff, 0x00],
        });
        let sent = send_with_image(
            sender.client.clone(),
            sender.options.clone(),
            message("Porte\nUne personne").unwrap(),
            image,
        )
        .await;
        assert_eq!(sent, Ok(()));
        let asked = web.asked();
        assert_eq!(asked.len(), 2);
        assert_eq!(asked[0].method, "PUT");
        assert_eq!(asked[1].method, "POST");
    }
}
