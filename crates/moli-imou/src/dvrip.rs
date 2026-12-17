//! DVRIP (TCP 37777): Dahua's two-step login and JSON-RPC framing, as
//! observed on Imou cameras (firmware 2.800 / 2.802).
//!
//! Login: a fixed 32-byte hello, the camera's `Realm:` and `Random:` lines,
//! then the hash (`user && md5(user:random:md5(user:realm:pwd))` followed by
//! `md5(user:random:gen1(pwd))`). JSON-RPC messages use a 32-byte header
//! (`f6 00 00 00`, length, request id, session) followed by the JSON body.
//! Unsolicited event notifications arrive on the same connection without a
//! request id; they are routed apart from call responses.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, bail};
use md5::{Digest as _, Md5};
use serde_json::{Value as Json, json};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

const MAX_BODY: usize = 4 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Minimum gap between two requests on one connection: the camera dislikes bursts.
const CALL_GAP: Duration = Duration::from_millis(150);
/// `Authority:check failure`: transient when several sessions are open.
const TRANSIENT: &str = "285278249";
const RETRY_ATTEMPTS: usize = 3;

/// The camera's login answer: a session id, or the refusal code and remaining attempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginOutcome {
    Ok { session: u32 },
    Failed { code: [u8; 2], attempts_left: u16 },
}

/// One decoded 32-byte DVRIP header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub magic: [u8; 4],
    pub body_len: usize,
    pub id: u32,
    pub session: u32,
}

/// Dahua's "gen1" hash: MD5 compressed to 8 alphanumeric characters.
#[must_use]
pub fn gen1_hash(password: &str) -> String {
    let digest = Md5::digest(password.as_bytes());
    let mut out = String::with_capacity(8);
    for pair in digest.as_chunks::<2>().0 {
        let c = (u16::from(pair[0]) + u16::from(pair[1])) % 62;
        let ch = match c {
            0..=9 => char::from(b'0' + u8::try_from(c).unwrap_or(0)),
            10..=35 => char::from(b'A' + u8::try_from(c - 10).unwrap_or(0)),
            _ => char::from(b'a' + u8::try_from(c - 36).unwrap_or(0)),
        };
        out.push(ch);
    }
    out
}

fn md5_upper(text: &str) -> String {
    Md5::digest(text.as_bytes())
        .iter()
        .fold(String::with_capacity(32), |mut s, b| {
            let _ = write!(s, "{b:02X}");
            s
        })
}

/// The second-step login hash for a `Realm` and `Random` read from the camera.
#[must_use]
pub fn login_hash(user: &str, password: &str, realm: &str, random: &str) -> String {
    let gen2 = md5_upper(&format!("{user}:{realm}:{password}"));
    let first = md5_upper(&format!("{user}:{random}:{gen2}"));
    let second = md5_upper(&format!("{user}:{random}:{}", gen1_hash(password)));
    format!("{user}&&{first}{second}")
}

/// The fixed 32-byte first login packet.
#[must_use]
pub fn login_request() -> [u8; 32] {
    let mut packet = [0u8; 32];
    packet[0..4].copy_from_slice(&[0xA0, 0x01, 0x00, 0x00]);
    packet[24..32].copy_from_slice(&[0x05, 0x02, 0x01, 0x01, 0x00, 0x00, 0xA1, 0xAA]);
    packet
}

/// The second login packet carrying the login hash.
#[must_use]
pub fn login_packet(hash: &str) -> Vec<u8> {
    let bytes = hash.as_bytes();
    let mut packet = Vec::with_capacity(32 + bytes.len());
    packet.extend_from_slice(&[0xA0, 0x05, 0x00, 0x00]);
    packet.extend_from_slice(&u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_le_bytes());
    packet.extend_from_slice(&[0u8; 16]);
    packet.extend_from_slice(&[0x05, 0x02, 0x00, 0x08, 0x00, 0x00, 0xA1, 0xAA]);
    packet.extend_from_slice(bytes);
    packet
}

/// Extracts `Realm:` and `Random:` from the first login answer.
pub fn login_challenge(body: &[u8]) -> anyhow::Result<(String, String)> {
    let text = String::from_utf8_lossy(body);
    let mut realm = None;
    let mut random = None;
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if let Some(value) = line.strip_prefix("Realm:") {
            realm = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("Random:") {
            random = Some(value.to_owned());
        }
    }
    match (realm, random) {
        (Some(realm), Some(random)) => Ok((realm, random)),
        _ => bail!(moli_i18n::tr!("pilotes.imou.reponse_inattendue")),
    }
}

/// Reads the login result out of the second answer's header. The login
/// reply carries the SessionID at bytes 16–19 (unlike the JSON-RPC header).
#[must_use]
pub fn login_outcome(raw: &[u8; 32]) -> LoginOutcome {
    let code = [raw[8], raw[9]];
    if code == [0x00, 0x08] {
        LoginOutcome::Ok {
            session: u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]),
        }
    } else {
        LoginOutcome::Failed {
            code,
            attempts_left: u16::from_be_bytes([raw[28], raw[29]]),
        }
    }
}

fn login_failure(outcome: LoginOutcome) -> anyhow::Error {
    let LoginOutcome::Failed {
        code,
        attempts_left,
    } = outcome
    else {
        return anyhow::anyhow!("unexpected login state");
    };
    let reason = match code {
        [0x01, 0x00] => moli_i18n::tr!(
            "pilotes.imou.mot_de_passe_refuse",
            attempts = attempts_left
        ),
        [0x01, 0x01] => moli_i18n::tr!("pilotes.imou.utilisateur_inconnu"),
        [0x01, 0x04] => moli_i18n::tr!("pilotes.imou.compte_verrouille"),
        [0x01, 0x11] => moli_i18n::tr!("pilotes.imou.non_initialise"),
        [0x03, 0x03] => moli_i18n::tr!("pilotes.imou.deja_connecte"),
        _ => {
            let code = format!("0x{:02x}{:02x}", code[0], code[1]);
            moli_i18n::tr!("pilotes.imou.erreur_connexion", code = code)
        }
    };
    anyhow::anyhow!(moli_i18n::tr!(
        "pilotes.imou.connexion_refusee",
        reason = reason
    ))
}

/// Decodes a 32-byte header. `body_len` is little-endian at bytes 4–8.
#[must_use]
pub fn parse_header(raw: &[u8; 32]) -> Header {
    let u32_at = |at: usize| u32::from_le_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]);
    Header {
        magic: [raw[0], raw[1], raw[2], raw[3]],
        body_len: usize::try_from(u32_at(4)).unwrap_or(usize::MAX),
        id: u32_at(8),
        session: u32_at(24),
    }
}

/// Builds the 32-byte JSON-RPC header.
#[must_use]
pub fn rpc_header(body_len: u32, id: u32, session: u32) -> [u8; 32] {
    let mut header = [0u8; 32];
    header[0..4].copy_from_slice(&[0xF6, 0x00, 0x00, 0x00]);
    header[4..8].copy_from_slice(&body_len.to_le_bytes());
    header[8..12].copy_from_slice(&id.to_le_bytes());
    header[16..20].copy_from_slice(&body_len.to_le_bytes());
    header[24..28].copy_from_slice(&session.to_le_bytes());
    header
}

/// The JSON-RPC request object.
#[must_use]
pub fn rpc_message(
    method: &str,
    params: &Json,
    id: u32,
    session: u32,
    object: Option<u32>,
) -> Json {
    let mut message = serde_json::Map::new();
    message.insert("method".into(), Json::String(method.to_owned()));
    message.insert("params".into(), params.clone());
    message.insert("id".into(), Json::from(id));
    message.insert("session".into(), Json::from(session));
    if let Some(object) = object {
        message.insert("object".into(), Json::from(object));
    }
    Json::Object(message)
}

/// A complete JSON-RPC packet (header + JSON body).
pub fn request_packet(
    method: &str,
    params: &Json,
    id: u32,
    session: u32,
    object: Option<u32>,
) -> anyhow::Result<Vec<u8>> {
    let message = rpc_message(method, params, id, session, object);
    let body = serde_json::to_vec(&message).context("encode dvrip request")?;
    let length = u32::try_from(body.len()).context("dvrip request too large")?;
    let header = rpc_header(length, id, session);
    let mut packet = Vec::with_capacity(32 + body.len());
    packet.extend_from_slice(&header);
    packet.extend_from_slice(&body);
    Ok(packet)
}

/// What an incoming JSON message is.
#[derive(Debug)]
pub enum Incoming {
    Response { id: u32, message: Json },
    Notification(Json),
}

/// Classifies a JSON body: any message carrying a `method` (or `callback`) is
/// an unsolicited notification, even when the camera includes a message id —
/// Imou firmware sends `client.notifyEventStream` with its own `id`. A plain
/// reply with our request id is a response.
#[must_use]
pub fn classify(value: Json) -> Incoming {
    let unsolicited =
        value.get("callback").is_some() || value.get("method").is_some();
    if !unsolicited
        && let Some(id) = value.get("id").and_then(Json::as_u64)
        && let Ok(id) = u32::try_from(id)
    {
        return Incoming::Response { id, message: value };
    }
    Incoming::Notification(value)
}

type Pending = Arc<Mutex<HashMap<u32, oneshot::Sender<Result<Json, String>>>>>;

struct WriteState {
    half: OwnedWriteHalf,
    next_allowed: Instant,
}

/// An authenticated DVRIP connection. Credentials never appear in `Debug`.
pub struct Dvrip {
    session: u32,
    pending: Pending,
    writer: tokio::sync::Mutex<WriteState>,
    next_id: AtomicU32,
    closed: watch::Receiver<bool>,
    reader: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for Dvrip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dvrip").finish_non_exhaustive()
    }
}

impl Drop for Dvrip {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn read_packet<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> anyhow::Result<([u8; 32], Vec<u8>)> {
    let mut raw = [0u8; 32];
    reader
        .read_exact(&mut raw)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let header = parse_header(&raw);
    if header.body_len > MAX_BODY {
        bail!("dvrip packet too large");
    }
    let mut body = vec![0u8; header.body_len];
    if !body.is_empty() {
        reader
            .read_exact(&mut body)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
    }
    Ok((raw, body))
}

fn dispatch(value: Json, pending: &Pending, notes: &mpsc::UnboundedSender<Json>) {
    match classify(value) {
        Incoming::Response { id, message } => {
            let waiter = pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            if let Some(waiter) = waiter {
                let _ = waiter.send(Ok(message));
            } else {
                tracing::debug!(id, "unmatched dvrip response");
            }
        }
        Incoming::Notification(message) => {
            let _ = notes.send(message);
        }
    }
}

fn fail_pending(pending: &Pending) {
    let mut map = pending.lock().unwrap_or_else(PoisonError::into_inner);
    for (_, waiter) in map.drain() {
        let _ = waiter.send(Err(moli_i18n::tr!("pilotes.imou.connexion_perdue")));
    }
}

impl Dvrip {
    /// Connects and logs in. `user` and `password` are used for the hashes only.
    pub async fn connect(
        host: &str,
        port: u16,
        user: &str,
        password: &str,
    ) -> anyhow::Result<(Self, mpsc::UnboundedReceiver<Json>)> {
        let mut stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
            .await
            .context(moli_i18n::tr!("pilotes.imou.injoignable"))?
            .context(moli_i18n::tr!("pilotes.imou.injoignable"))?;
        let _ = stream.set_nodelay(true);
        stream
            .write_all(&login_request())
            .await
            .context(moli_i18n::tr!("pilotes.imou.connexion_perdue"))?;
        stream
            .flush()
            .await
            .context(moli_i18n::tr!("pilotes.imou.connexion_perdue"))?;
        let (_, body) = tokio::time::timeout(CALL_TIMEOUT, read_packet(&mut stream))
            .await
            .context(moli_i18n::tr!("pilotes.imou.delai"))?
            .context(moli_i18n::tr!("pilotes.imou.connexion_perdue"))?;
        let (realm, random) = login_challenge(&body)?;
        let hash = login_hash(user, password, &realm, &random);
        stream
            .write_all(&login_packet(&hash))
            .await
            .context(moli_i18n::tr!("pilotes.imou.connexion_perdue"))?;
        stream
            .flush()
            .await
            .context(moli_i18n::tr!("pilotes.imou.connexion_perdue"))?;
        let (raw, _) = tokio::time::timeout(CALL_TIMEOUT, read_packet(&mut stream))
            .await
            .context(moli_i18n::tr!("pilotes.imou.delai"))?
            .context(moli_i18n::tr!("pilotes.imou.connexion_perdue"))?;
        let session = match login_outcome(&raw) {
            LoginOutcome::Ok { session } => session,
            failed => return Err(login_failure(failed)),
        };

        let (mut read_half, write_half) = stream.into_split();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (notes_tx, notes_rx) = mpsc::unbounded_channel();
        let (closed_tx, closed_rx) = watch::channel(false);
        let pending_reader = Arc::clone(&pending);
        let reader = tokio::spawn(async move {
            let mut buffer: Vec<u8> = Vec::new();
            loop {
                let Ok((_, body)) = read_packet(&mut read_half).await else {
                    break;
                };
                buffer.extend_from_slice(&body);
                if buffer.len() > MAX_BODY {
                    break;
                }
                let mut end = buffer.len();
                while end > 0 && buffer[end - 1] == 0 {
                    end -= 1;
                }
                if end == 0 {
                    continue;
                }
                let Ok(value) = serde_json::from_slice::<Json>(&buffer[..end]) else {
                    // Partial message: the next packet completes it.
                    continue;
                };
                buffer.clear();
                dispatch(value, &pending_reader, &notes_tx);
            }
            fail_pending(&pending_reader);
            let _ = closed_tx.send(true);
        });

        Ok((
            Self {
                session,
                pending,
                writer: tokio::sync::Mutex::new(WriteState {
                    half: write_half,
                    next_allowed: Instant::now(),
                }),
                next_id: AtomicU32::new(1),
                closed: closed_rx,
                reader,
            },
            notes_rx,
        ))
    }

    /// A receiver that changes to `true` when the connection is gone.
    #[must_use]
    pub fn closed_receiver(&self) -> watch::Receiver<bool> {
        self.closed.clone()
    }

    async fn send_packet(&self, packet: &[u8]) -> anyhow::Result<()> {
        let mut writer = self.writer.lock().await;
        if writer.next_allowed > Instant::now() {
            tokio::time::sleep_until(writer.next_allowed).await;
        }
        writer
            .half
            .write_all(packet)
            .await
            .context(moli_i18n::tr!("pilotes.imou.connexion_perdue"))?;
        writer
            .half
            .flush()
            .await
            .context(moli_i18n::tr!("pilotes.imou.connexion_perdue"))?;
        writer.next_allowed = Instant::now() + CALL_GAP;
        Ok(())
    }

    async fn call(
        &self,
        method: &str,
        params: Json,
        object: Option<u32>,
    ) -> anyhow::Result<Json> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let packet = request_packet(method, &params, id, self.session, object)?;
        let (waiter, answer) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, waiter);
        if let Err(e) = self.send_packet(&packet).await {
            self.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(CALL_TIMEOUT, answer).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(message))) => bail!(message),
            Ok(Err(_)) => bail!(moli_i18n::tr!("pilotes.imou.connexion_perdue")),
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                bail!(moli_i18n::tr!("pilotes.imou.delai"))
            }
        }
    }

    fn error_text(response: &Json) -> String {
        match response.get("error") {
            Some(Json::String(s)) if !s.is_empty() => s.clone(),
            Some(Json::Null) | None => moli_i18n::tr!("pilotes.imou.erreur_inconnue"),
            Some(other) => other.to_string(),
        }
    }

    fn optional_result(response: &Json) -> Option<Json> {
        if response.get("result").and_then(Json::as_bool) == Some(false) {
            return None;
        }
        Some(match response.get("params") {
            Some(params) if !params.is_null() => params.clone(),
            _ => response.get("result").cloned().unwrap_or(Json::Null),
        })
    }

    async fn result(
        &self,
        method: &str,
        params: Json,
        object: Option<u32>,
    ) -> anyhow::Result<Json> {
        let response = self.call(method, params, object).await?;
        if response.get("result").and_then(Json::as_bool) == Some(false) {
            bail!(moli_i18n::tr!(
                "pilotes.imou.commande_refusee",
                method = method,
                error = Self::error_text(&response)
            ));
        }
        Ok(match response.get("params") {
            Some(params) if !params.is_null() => params.clone(),
            _ => response.get("result").cloned().unwrap_or(Json::Null),
        })
    }

    async fn result_retry(
        &self,
        method: &str,
        params: Json,
        object: Option<u32>,
    ) -> anyhow::Result<Json> {
        let mut attempt = 0;
        loop {
            match self.result(method, params.clone(), object).await {
                Err(e) if attempt + 1 < RETRY_ATTEMPTS && format!("{e:#}").contains(TRANSIENT) => {
                    tracing::debug!(method, attempt, "dvrip authority check failed, retrying");
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(
                        500 * u64::try_from(attempt).unwrap_or(1),
                    ))
                    .await;
                }
                other => return other,
            }
        }
    }

    /// `configManager.getConfig`: the section's table.
    pub async fn get_config(&self, name: &str) -> anyhow::Result<Json> {
        let params = self
            .result_retry("configManager.getConfig", json!({"name": name}), None)
            .await?;
        params
            .get("table")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!(moli_i18n::tr!("pilotes.imou.reponse_inattendue")))
    }

    /// `configManager.setConfig`: the whole section table is written back.
    pub async fn set_config(&self, name: &str, table: Json) -> anyhow::Result<Json> {
        self.result_retry(
            "configManager.setConfig",
            json!({"name": name, "table": table, "options": []}),
            None,
        )
        .await
    }

    /// `eventManager.factory.instance` and similar instance factories.
    pub async fn instance(&self, method: &str) -> anyhow::Result<u32> {
        let response = self.call(method, Json::Null, None).await?;
        match response.get("result").and_then(Json::as_u64) {
            Some(id) if !response.get("result").is_some_and(Json::is_boolean) => {
                u32::try_from(id).context("dvrip instance id out of range")
            }
            _ => bail!(moli_i18n::tr!(
                "pilotes.imou.commande_refusee",
                method = method,
                error = Self::error_text(&response)
            )),
        }
    }

    /// A boolean or value result, refusing a `false` answer.
    pub async fn result_value(
        &self,
        method: &str,
        params: Json,
        object: Option<u32>,
    ) -> anyhow::Result<Json> {
        self.result_retry(method, params, object).await
    }

    /// Like `result_value`, but a `false` answer is `None` rather than an
    /// error (`mediaFileFind.findFile` answers false for an empty range).
    /// Transient authority errors are retried like `result_retry`.
    pub async fn result_optional(
        &self,
        method: &str,
        params: Json,
        object: Option<u32>,
    ) -> anyhow::Result<Option<Json>> {
        let mut attempt = 0;
        loop {
            match self.call(method, params.clone(), object).await {
                Err(e) if attempt + 1 < RETRY_ATTEMPTS && format!("{e:#}").contains(TRANSIENT) => {
                    tracing::debug!(method, attempt, "dvrip authority check failed, retrying");
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(
                        500 * u64::try_from(attempt).unwrap_or(1),
                    ))
                    .await;
                }
                Err(e) => return Err(e),
                Ok(response) => return Ok(Self::optional_result(&response)),
            }
        }
    }

    /// A control command that must answer `result: true`.
    pub async fn affirm(
        &self,
        method: &str,
        params: Json,
        object: Option<u32>,
    ) -> anyhow::Result<()> {
        let mut attempt = 0;
        loop {
            let response = match self.call(method, params.clone(), object).await {
                Err(e)
                    if attempt + 1 < RETRY_ATTEMPTS && format!("{e:#}").contains(TRANSIENT) =>
                {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(
                        500 * u64::try_from(attempt).unwrap_or(1),
                    ))
                    .await;
                    continue;
                }
                other => other?,
            };
            if response.get("result").and_then(Json::as_bool) == Some(true) {
                return Ok(());
            }
            bail!(moli_i18n::tr!(
                "pilotes.imou.commande_refusee",
                method = method,
                error = Self::error_text(&response)
            ));
        }
    }

    /// `global.keepAlive`.
    pub async fn keepalive(&self) -> anyhow::Result<()> {
        let response = self
            .call("global.keepAlive", json!({"timeout": 60, "active": true}), None)
            .await?;
        if response.get("result").and_then(Json::as_bool) != Some(true) {
            bail!(moli_i18n::tr!(
                "pilotes.imou.commande_refusee",
                method = "global.keepAlive",
                error = Self::error_text(&response)
            ));
        }
        Ok(())
    }

    /// Best-effort clean logout: the connection is dropped right after.
    pub async fn logout(&self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            self.call("global.logout", Json::Null, None),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gen1_and_login_hash_match_the_reference_client() {
        assert_eq!(gen1_hash("Password"), "AyBuGiEX");
        assert_eq!(gen1_hash("admin123"), "Ny2SRZzv");
        assert_eq!(gen1_hash("dummy-pass"), "uDa6LmGX");
        assert_eq!(
            login_hash("admin", "Password", "Login to 0123456789abcdef", "12345"),
            "admin&&9A4022F92BD045F7F3CC17A0F74C221B7068B2017A9A535932A18CD20F3F7CBE"
        );
    }

    #[test]
    fn login_packets_have_the_documented_bytes() {
        let hello = login_request();
        assert_eq!(&hello[0..4], &[0xA0, 0x01, 0x00, 0x00]);
        assert_eq!(&hello[24..32], &[0x05, 0x02, 0x01, 0x01, 0x00, 0x00, 0xA1, 0xAA]);
        let packet = login_packet("admin&&hash");
        assert_eq!(&packet[0..4], &[0xA0, 0x05, 0x00, 0x00]);
        assert_eq!(
            u32::from_le_bytes([packet[4], packet[5], packet[6], packet[7]]) as usize,
            "admin&&hash".len()
        );
        assert_eq!(&packet[24..32], &[0x05, 0x02, 0x00, 0x08, 0x00, 0x00, 0xA1, 0xAA]);
        assert_eq!(&packet[32..], b"admin&&hash");
    }

    #[test]
    fn login_challenge_and_outcome_are_parsed() {
        let body = b"Realm:Login to 0123456789abcdef\r\nRandom:12345\r\n\r\n";
        assert_eq!(
            login_challenge(body).unwrap(),
            (
                "Login to 0123456789abcdef".to_owned(),
                "12345".to_owned()
            )
        );
        assert!(login_challenge(b"nope").is_err());

        let mut raw = [0u8; 32];
        raw[8] = 0x00;
        raw[9] = 0x08;
        raw[16..20].copy_from_slice(&0x0102_0304u32.to_le_bytes());
        let header = parse_header(&raw);
        assert_eq!(header.body_len, 0);
        assert_eq!(
            login_outcome(&raw),
            LoginOutcome::Ok {
                session: 0x0102_0304
            }
        );

        let mut refused = [0u8; 32];
        refused[8] = 0x01;
        refused[9] = 0x00;
        refused[28] = 0x00;
        refused[29] = 0x04;
        assert_eq!(
            login_outcome(&refused),
            LoginOutcome::Failed {
                code: [0x01, 0x00],
                attempts_left: 4
            }
        );
    }

    #[test]
    fn rpc_header_builds_and_parses() {
        let header = rpc_header(123, 7, 0xAABB_CCDD);
        assert_eq!(&header[0..4], &[0xF6, 0x00, 0x00, 0x00]);
        let parsed = parse_header(&header);
        assert_eq!(
            parsed,
            Header {
                magic: [0xF6, 0x00, 0x00, 0x00],
                body_len: 123,
                id: 7,
                session: 0xAABB_CCDD
            }
        );
        let packet = request_packet(
            "magicBox.getSerialNo",
            &Json::Null,
            9,
            42,
            Some(3),
        )
        .unwrap();
        assert_eq!(&packet[0..4], &[0xF6, 0x00, 0x00, 0x00]);
        let parsed = parse_header(packet[..32].try_into().unwrap());
        assert_eq!(parsed.body_len, packet.len() - 32);
        assert_eq!(parsed.id, 9);
        assert_eq!(parsed.session, 42);
        let message: Json = serde_json::from_slice(&packet[32..]).unwrap();
        assert_eq!(message["method"], "magicBox.getSerialNo");
        assert_eq!(message["id"], 9);
        assert_eq!(message["object"], 3);
    }

    #[test]
    fn response_matching_ignores_unsolicited_notifications() {
        let response = json!({"id": 7, "result": true, "params": {"ok": 1}});
        match classify(response.clone()) {
            Incoming::Response { id, message } => {
                assert_eq!(id, 7);
                assert_eq!(message, response);
            }
            Incoming::Notification(_) => panic!("a response was taken for a notification"),
        }
        let notification = json!({"method": "eventManager.notify", "params": {"eventList": []}});
        assert!(matches!(classify(notification), Incoming::Notification(_)));
        // This firmware stamps client.notifyEventStream with its own `id`;
        // the method still marks it as unsolicited, not a reply to request 2.
        let stream = json!({
            "id": 2,
            "method": "client.notifyEventStream",
            "params": {"SID": 1234, "eventList": [{"Code": "Intelligent"}]}
        });
        assert!(matches!(classify(stream), Incoming::Notification(_)));
        let callback = json!({"callback": "thing", "id": 7});
        assert!(matches!(classify(callback), Incoming::Notification(_)));
        let other = json!({"result": true});
        assert!(matches!(classify(other), Incoming::Notification(_)));
    }

    #[test]
    fn optional_result_treats_false_as_none() {
        assert_eq!(
            Dvrip::optional_result(&json!({"result": false, "error": 285409284})),
            None
        );
        assert_eq!(
            Dvrip::optional_result(&json!({"result": true, "params": {"infos": []}})),
            Some(json!({"infos": []}))
        );
        assert_eq!(
            Dvrip::optional_result(&json!({"result": true, "params": null})),
            Some(Json::Bool(true))
        );
    }
}
