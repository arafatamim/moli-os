//! ONVIF HTTP snapshot on port 80: a single digest-authenticated GET.
//!
//! Imou firmware has no web UI or CGI here, but serves
//! `/onvifsnapshot/media_service/snapshot?channel=1&subtype=0` with HTTP
//! digest (MD5, `qop=auth`; plain digest without qop as fallback). The
//! Authorization header and password never leave this module.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, bail};
use http::Method;
use md5::{Digest as _, Md5};
use moli_runtime::media::Image;

pub const SNAPSHOT_PATH: &str = "/onvifsnapshot/media_service/snapshot?channel=1&subtype=0";

/// A `WWW-Authenticate: Digest …` challenge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Challenge {
    pub realm: String,
    pub nonce: String,
    pub qop_auth: bool,
    pub opaque: Option<String>,
    pub algorithm: Option<String>,
}

fn split_params(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (i, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                parts.push(text[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    if start <= text.len() {
        parts.push(text[start..].trim());
    }
    parts
}

/// Parses a `Digest …` challenge header (a Basic one is ignored).
#[must_use]
pub fn parse_challenge(header: &str) -> Option<Challenge> {
    let (scheme, rest) = header.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Digest") {
        return None;
    }
    let mut challenge = Challenge::default();
    for part in split_params(rest) {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim().trim_matches('"');
        match key.as_str() {
            "realm" => value.clone_into(&mut challenge.realm),
            "nonce" => value.clone_into(&mut challenge.nonce),
            "qop" => {
                challenge.qop_auth = value
                    .split(',')
                    .any(|qop| qop.trim().eq_ignore_ascii_case("auth"));
            }
            "opaque" if !value.is_empty() => challenge.opaque = Some(value.to_owned()),
            "algorithm" => challenge.algorithm = Some(value.to_owned()),
            _ => {}
        }
    }
    (!challenge.nonce.is_empty()).then_some(challenge)
}

fn md5_hex(text: &str) -> String {
    Md5::digest(text.as_bytes())
        .iter()
        .fold(String::with_capacity(32), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// The `Authorization` header answering `challenge` (RFC 2617, MD5).
pub fn authorization(
    challenge: &Challenge,
    user: &str,
    password: &str,
    method: &str,
    uri: &str,
    cnonce: &str,
    nc: &str,
) -> anyhow::Result<String> {
    if let Some(algorithm) = &challenge.algorithm
        && !algorithm.eq_ignore_ascii_case("MD5")
    {
        bail!(moli_i18n::tr!("pilotes.imou.reponse_inattendue"));
    }
    let ha1 = md5_hex(&format!("{user}:{}:{password}", challenge.realm));
    let ha2 = md5_hex(&format!("{method}:{uri}"));
    let mut header = if challenge.qop_auth {
        let response = md5_hex(&format!(
            "{ha1}:{}:{nc}:{cnonce}:auth:{ha2}",
            challenge.nonce
        ));
        format!(
            r#"Digest username="{user}", realm="{}", nonce="{}", uri="{uri}", algorithm=MD5, response="{response}", qop=auth, nc={nc}, cnonce="{cnonce}""#,
            challenge.realm, challenge.nonce
        )
    } else {
        let response = md5_hex(&format!("{ha1}:{}:{ha2}", challenge.nonce));
        format!(
            r#"Digest username="{user}", realm="{}", nonce="{}", uri="{uri}", algorithm=MD5, response="{response}""#,
            challenge.realm, challenge.nonce
        )
    };
    if let Some(opaque) = &challenge.opaque {
        let _ = write!(header, r#", opaque="{opaque}""#);
    }
    Ok(header)
}

fn cnonce() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = moli_core::now_ms() ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!("{mixed:016x}")
}

fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8])
}

/// One JPEG snapshot, or a translated "no image" error.
pub async fn snapshot(host: &str, port: u16, user: &str, password: &str) -> anyhow::Result<Image> {
    let host_header = if port == 80 {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    };
    let builder = http::Request::builder()
        .method(Method::GET)
        .uri(SNAPSHOT_PATH)
        .header("host", host_header.clone());
    let first = moli_net::empty(builder).context("snapshot request")?;
    let (status, headers, body) = moli_net::plain_with_headers(host, port, first)
        .await
        .context(moli_i18n::tr!("pilotes.imou.injoignable"))?;
    if status.as_u16() == 200 && is_jpeg(&body) {
        return Ok(Image {
            content_type: "image/jpeg".into(),
            bytes: body.to_vec(),
        });
    }
    if status.as_u16() != 401 {
        bail!(moli_i18n::tr!("pilotes.imou.aucune_image"));
    }
    let challenge = headers
        .get_all("www-authenticate")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(parse_challenge);
    let Some(challenge) = challenge else {
        bail!(moli_i18n::tr!("pilotes.imou.aucune_image"));
    };
    let cnonce = cnonce();
    let auth = authorization(&challenge, user, password, "GET", SNAPSHOT_PATH, &cnonce, "00000001")?;
    let builder = http::Request::builder()
        .method(Method::GET)
        .uri(SNAPSHOT_PATH)
        .header("host", host_header)
        .header("authorization", auth);
    let second = moli_net::empty(builder).context("snapshot request")?;
    let (status, _, body) = moli_net::plain_with_headers(host, port, second)
        .await
        .context(moli_i18n::tr!("pilotes.imou.injoignable"))?;
    if status.as_u16() == 200 && is_jpeg(&body) {
        Ok(Image {
            content_type: "image/jpeg".into(),
            bytes: body.to_vec(),
        })
    } else {
        bail!(moli_i18n::tr!("pilotes.imou.aucune_image"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = r#"Digest realm="Login to 0123456789abcdef", nonce="abcdef0123456789", qop="auth,auth-int", opaque="00112233", algorithm=MD5"#;

    #[test]
    fn digest_challenge_is_parsed() {
        let challenge = parse_challenge(HEADER).unwrap();
        assert_eq!(challenge.realm, "Login to 0123456789abcdef");
        assert_eq!(challenge.nonce, "abcdef0123456789");
        assert!(challenge.qop_auth);
        assert_eq!(challenge.opaque.as_deref(), Some("00112233"));
        assert_eq!(challenge.algorithm.as_deref(), Some("MD5"));
        assert!(parse_challenge("Basic realm=\"x\"").is_none());
        assert!(parse_challenge("Digest realm=\"x\"").is_none());
    }

    #[test]
    fn digest_header_with_qop_auth() {
        let challenge = parse_challenge(HEADER).unwrap();
        let header = authorization(
            &challenge,
            "admin",
            "Password",
            "GET",
            SNAPSHOT_PATH,
            "0011223344556677",
            "00000001",
        )
        .unwrap();
        assert!(header.contains(r#"username="admin""#));
        assert!(header.contains(r#"realm="Login to 0123456789abcdef""#));
        assert!(header.contains(r#"nonce="abcdef0123456789""#));
        assert!(header.contains(r#"uri="/onvifsnapshot/media_service/snapshot?channel=1&subtype=0""#));
        assert!(header.contains("qop=auth"));
        assert!(header.contains("nc=00000001"));
        assert!(header.contains(r#"cnonce="0011223344556677""#));
        assert!(header.contains(r#"opaque="00112233""#));
        assert!(header.contains(r#"response="9ca3514f23d7bbe785f794cee85c4976""#));
        assert!(!header.contains("Password"), "the password never leaves the hash");
    }

    #[test]
    fn digest_header_without_qop() {
        let challenge = parse_challenge(
            r#"Digest realm="Login to 0123456789abcdef", nonce="abcdef0123456789""#,
        )
        .unwrap();
        let header = authorization(
            &challenge,
            "admin",
            "Password",
            "GET",
            SNAPSHOT_PATH,
            "0011223344556677",
            "00000001",
        )
        .unwrap();
        assert!(header.contains(r#"response="7e7332422c475264bb310403a532c4eb""#));
        assert!(!header.contains("qop="));
        assert!(!header.contains("cnonce="));
        assert!(!header.contains("opaque="));
    }

    #[test]
    fn jpeg_magic_is_checked() {
        assert!(is_jpeg(&[0xFF, 0xD8, 0xFF]));
        assert!(!is_jpeg(&[0xFF, 0xD9]));
        assert!(!is_jpeg(b"\xFF"));
    }
}
