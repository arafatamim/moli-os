//! The ntfy publish API, as little of it as Moli needs: POST a message and PUT
//! a notification with an image attachment. Requests go to the configured ntfy
//! server; the topic and optional token never appear in logs or errors.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap};
use http::{Method, Request, StatusCode};
use http_body_util::Full;
use moli_net::WebUrl;
use moli_runtime::media::Image;
use moli_runtime::BoxFuture;
use serde_json::Value as Json;

const LIMIT: Duration = Duration::from_secs(15);
const MAX_BODY: usize = 64 * 1024;
/// ntfy.sh accepts attachments up to 15 MB; larger images leave as text only.
pub(crate) const MAX_IMAGE: usize = 10_000_000;
const MAX_WHY: usize = 200;
const TEXT_TYPE: &str = "text/plain; charset=utf-8";

/// One HTTPS exchange with an ntfy server: the network, or a test's fake.
pub(crate) trait Web: Send + Sync {
    fn send(
        &self,
        target: &WebUrl,
        request: Request<Full<Bytes>>,
    ) -> BoxFuture<'_, anyhow::Result<(StatusCode, HeaderMap, Bytes)>>;
}

/// The real network, checked against the public CAs.
#[derive(Debug)]
pub(crate) struct Internet;

impl Web for Internet {
    fn send(
        &self,
        target: &WebUrl,
        request: Request<Full<Bytes>>,
    ) -> BoxFuture<'_, anyhow::Result<(StatusCode, HeaderMap, Bytes)>> {
        let host = target.host.clone();
        let (port, tls) = (target.port, target.tls);
        Box::pin(async move {
            moli_net::web_with_headers(&host, port, tls, request, LIMIT, MAX_BODY).await
        })
    }
}

/// Why ntfy took nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The server cannot be reached (the cause, from the network only).
    Network(String),
    /// The server refuses the request (4xx).
    Refused { status: u16, why: String },
    /// The server's own trouble (5xx).
    Server { status: u16 },
}

impl Failure {
    /// The line a person reads (journal, command reply).
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Network(cause) => moli_i18n::tr!("pilotes.ntfy.injoignable", cause = cause),
            Self::Refused { status, why } => {
                moli_i18n::tr!("pilotes.ntfy.refuse", status = status, why = why)
            }
            Self::Server { status } => {
                moli_i18n::tr!("pilotes.ntfy.erreur_serveur", status = status)
            }
        }
    }
}

/// One message, already shaped (see `crate::message`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Message {
    pub title: String,
    pub body: String,
}

/// How every message of the instance goes out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Options {
    pub priority: u8,
}

#[derive(Clone)]
pub(crate) struct Client {
    web: Arc<dyn Web>,
    base: WebUrl,
    topic: String,
    token: Option<String>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

impl Client {
    pub(crate) fn new(
        web: Arc<dyn Web>,
        base: WebUrl,
        topic: String,
        token: Option<String>,
    ) -> Self {
        Self {
            web,
            base,
            topic,
            token,
        }
    }

    /// Sends one message, with `image` as a PUT attachment when there is one
    /// ntfy takes (a supported image, 10 MB at most).
    pub(crate) async fn send(
        &self,
        message: &Message,
        options: &Options,
        image: Option<&Image>,
    ) -> Result<(), Failure> {
        let request = match image.filter(|i| attachable(i)) {
            Some(image) => self.image_request(message, options, image)?,
            None => self.text_request(message, options)?,
        };
        let (status, _, bytes) = self
            .web
            .send(&self.base, request)
            .await
            .map_err(|e| Failure::Network(e.root_cause().to_string()))?;
        if status.is_success() {
            return Ok(());
        }
        if status.is_client_error() {
            return Err(Failure::Refused {
                status: status.as_u16(),
                why: why(&bytes),
            });
        }
        Err(Failure::Server {
            status: status.as_u16(),
        })
    }

    fn path(&self) -> String {
        let base = self.base.path.trim_end_matches('/');
        format!("{base}/{}", self.topic)
    }

    fn text_request(
        &self,
        message: &Message,
        options: &Options,
    ) -> Result<Request<Full<Bytes>>, Failure> {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(self.path())
            .header(CONTENT_TYPE, TEXT_TYPE)
            .header("X-Title", encoded_header(&message.title))
            .header("X-Priority", options.priority.to_string());
        builder = self.authorize(builder);
        builder
            .body(Full::new(Bytes::from(message.body.clone())))
            .map_err(|_| Failure::Server { status: 0 })
    }

    fn image_request(
        &self,
        message: &Message,
        options: &Options,
        image: &Image,
    ) -> Result<Request<Full<Bytes>>, Failure> {
        let Some((content_type, extension)) = moli_net::multipart::image_type(&image.content_type)
        else {
            return Err(Failure::Server { status: 0 });
        };
        let mut builder = Request::builder()
            .method(Method::PUT)
            .uri(self.path())
            .header(CONTENT_TYPE, content_type)
            .header("Filename", format!("moli.{extension}"))
            .header("X-Title", encoded_header(&message.title))
            .header("X-Message", encoded_header(&message.body))
            .header("X-Priority", options.priority.to_string());
        builder = self.authorize(builder);
        builder
            .body(Full::new(Bytes::from(image.bytes.clone())))
            .map_err(|_| Failure::Server { status: 0 })
    }

    fn authorize(&self, mut builder: http::request::Builder) -> http::request::Builder {
        if let Some(token) = &self.token {
            builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        builder
    }
}

/// ntfy accepts RFC 2047 encoded words for `X-Title`, `X-Message` and
/// `X-Tags`; plain ASCII goes as it is. Messages with line breaks are encoded
/// too, since an HTTP header cannot carry them raw.
fn encoded_header(text: &str) -> String {
    if text
        .bytes()
        .all(|b| (0x20..=0x7e).contains(&b))
    {
        text.to_owned()
    } else {
        let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        format!("=?UTF-8?B?{encoded}?=")
    }
}

/// The server's explanation (`error`, or raw text), one short line, never
/// the topic or token.
fn why(bytes: &Bytes) -> String {
    let answer: Option<Json> = serde_json::from_slice(bytes).ok();
    let text = answer
        .as_ref()
        .and_then(|json| json.get("error").and_then(Json::as_str))
        .map(str::to_owned)
        .or_else(|| std::str::from_utf8(bytes).ok().map(str::trim).map(str::to_owned))
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| moli_i18n::tr!("pilotes.ntfy.sans_explication"));
    text.chars().take(MAX_WHY).collect()
}

/// An image ntfy takes: its type says image, its size fits.
pub(crate) fn attachable(image: &Image) -> bool {
    moli_net::multipart::image_type(&image.content_type).is_some()
        && !image.bytes.is_empty()
        && image.bytes.len() <= MAX_IMAGE
}

#[cfg(test)]
pub(crate) mod fake {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use http_body_util::BodyExt as _;

    use super::*;

    /// What a test saw leave.
    #[derive(Clone, Debug)]
    pub struct Asked {
        pub method: String,
        pub path: String,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    impl Asked {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }
    }

    /// One scripted answer.
    pub enum Reply {
        Text(u16, &'static str),
        Down,
    }

    /// A scripted ntfy server: answers in order, whatever was asked.
    #[derive(Default)]
    pub struct Fake {
        script: Mutex<VecDeque<Reply>>,
        asked: Mutex<Vec<Asked>>,
    }

    impl Fake {
        pub fn then(self, reply: Reply) -> Self {
            self.script.lock().unwrap().push_back(reply);
            self
        }

        pub fn ok() -> Reply {
            Reply::Text(200, r#"{"topic":"mytopic","id":"x"}"#)
        }

        pub fn asked(&self) -> Vec<Asked> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl Web for Fake {
        fn send(
            &self,
            _target: &WebUrl,
            request: Request<Full<Bytes>>,
        ) -> BoxFuture<'_, anyhow::Result<(StatusCode, HeaderMap, Bytes)>> {
            Box::pin(async move {
                let (head, body) = request.into_parts();
                let body = body.collect().await?.to_bytes();
                self.asked.lock().unwrap().push(Asked {
                    method: head.method.to_string(),
                    path: head.uri.to_string(),
                    headers: head
                        .headers
                        .iter()
                        .map(|(key, value)| {
                            (
                                key.to_string(),
                                String::from_utf8_lossy(value.as_bytes()).into_owned(),
                            )
                        })
                        .collect(),
                    body: body.to_vec(),
                });
                match self.script.lock().unwrap().pop_front() {
                    Some(Reply::Text(status, body)) => Ok((
                        StatusCode::from_u16(status)?,
                        HeaderMap::new(),
                        Bytes::from(body),
                    )),
                    Some(Reply::Down) | None => anyhow::bail!("connection refused"),
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{Fake, Reply};
    use super::*;

    fn server() -> WebUrl {
        WebUrl::parse("https://ntfy.sh").unwrap()
    }

    fn client(web: &Arc<Fake>, token: Option<&str>) -> Client {
        Client::new(
            Arc::clone(web) as Arc<dyn Web>,
            server(),
            "mytopic".into(),
            token.map(str::to_owned),
        )
    }

    fn message() -> Message {
        Message {
            title: "Porte d’entrée".into(),
            body: "Une personne devant la porte".into(),
        }
    }

    #[test]
    fn headers_are_plain_ascii_or_rfc2047() {
        assert_eq!(encoded_header("Lave-linge"), "Lave-linge");
        let encoded = encoded_header("Porte d’entrée");
        assert!(encoded.starts_with("=?UTF-8?B?") && encoded.ends_with("?="));
        let raw = encoded
            .trim_start_matches("=?UTF-8?B?")
            .trim_end_matches("?=");
        let decoded = base64::engine::general_purpose::STANDARD.decode(raw).unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "Porte d’entrée");
        assert!(encoded_header("ligne 1\nligne 2").starts_with("=?UTF-8?B?"));
    }

    #[tokio::test]
    async fn a_text_message_leaves_with_title_priority_and_token() {
        let web = Arc::new(Fake::default().then(Fake::ok()));
        let sent = client(&web, Some("tk_secret"))
            .send(&message(), &Options { priority: 4 }, None)
            .await;
        assert_eq!(sent, Ok(()));
        let asked = web.asked();
        assert_eq!(asked[0].method, "POST");
        assert_eq!(asked[0].path, "/mytopic");
        assert_eq!(asked[0].body, "Une personne devant la porte".as_bytes());
        assert_eq!(asked[0].header("content-type"), Some(TEXT_TYPE));
        assert_eq!(asked[0].header("x-priority"), Some("4"));
        assert_eq!(
            asked[0].header("authorization"),
            Some("Bearer tk_secret")
        );
        assert!(asked[0].header("x-title").unwrap().starts_with("=?UTF-8?B?"));
    }

    #[tokio::test]
    async fn an_image_goes_as_a_put_attachment() {
        let web = Arc::new(Fake::default().then(Fake::ok()));
        let image = Image {
            content_type: "image/jpeg".into(),
            bytes: vec![0xff, 0xd8, 0xff, 0x00],
        };
        let sent = client(&web, None)
            .send(&message(), &Options { priority: 3 }, Some(&image))
            .await;
        assert_eq!(sent, Ok(()));
        let asked = web.asked();
        assert_eq!(asked[0].method, "PUT");
        assert_eq!(asked[0].path, "/mytopic");
        assert_eq!(asked[0].body, image.bytes);
        assert_eq!(asked[0].header("content-type"), Some("image/jpeg"));
        assert_eq!(asked[0].header("filename"), Some("moli.jpg"));
        assert_eq!(
            asked[0].header("x-message"),
            Some("Une personne devant la porte")
        );
        assert_eq!(asked[0].header("authorization"), None);
    }

    #[tokio::test]
    async fn an_unsupported_image_falls_back_to_text() {
        let web = Arc::new(Fake::default().then(Fake::ok()));
        let image = Image {
            content_type: "application/pdf".into(),
            bytes: vec![1, 2, 3],
        };
        let sent = client(&web, None)
            .send(&message(), &Options { priority: 3 }, Some(&image))
            .await;
        assert_eq!(sent, Ok(()));
        assert_eq!(web.asked()[0].method, "POST");
    }

    #[tokio::test]
    async fn server_paths_are_kept_before_the_topic() {
        let web = Arc::new(Fake::default().then(Fake::ok()));
        let client = Client::new(
            Arc::clone(&web) as Arc<dyn Web>,
            WebUrl::parse("https://example.test/ntfy/").unwrap(),
            "mytopic".into(),
            None,
        );
        assert_eq!(
            client
                .send(&message(), &Options { priority: 3 }, None)
                .await,
            Ok(())
        );
        assert_eq!(web.asked()[0].path, "/ntfy/mytopic");
    }

    #[tokio::test]
    async fn refusals_and_server_errors_are_told() {
        let web = Arc::new(
            Fake::default()
                .then(Reply::Text(403, r#"{"error":"forbidden topic"}"#))
                .then(Reply::Text(502, "bad gateway"))
                .then(Reply::Down),
        );
        let client = client(&web, None);
        let options = Options { priority: 3 };
        assert_eq!(
            client.send(&message(), &options, None).await,
            Err(Failure::Refused {
                status: 403,
                why: "forbidden topic".into()
            })
        );
        assert_eq!(
            client.send(&message(), &options, None).await,
            Err(Failure::Server { status: 502 })
        );
        assert!(matches!(
            client.send(&message(), &options, None).await,
            Err(Failure::Network(_))
        ));
    }
}
