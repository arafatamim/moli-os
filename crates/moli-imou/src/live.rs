use std::fmt::Write as _;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::bail;
use http::{Method, Request};
use moli_runtime::BoxFuture;
use moli_runtime::media::LiveSource;

const ANSWER_WAIT: Duration = Duration::from_secs(9);

#[derive(Clone, Debug)]
pub struct Stream {
    pub host: String,
    pub port: u16,
    pub name: String,
}

impl Stream {
    fn path(&self, what: &str) -> String {
        format!("/api/{what}?src={}", encode(&self.name))
    }
}

impl LiveSource for Stream {
    fn answer(
        &self,
        offer: String,
        viewer: Option<IpAddr>,
    ) -> BoxFuture<'_, anyhow::Result<String>> {
        Box::pin(async move {
            let request = Request::builder()
                .method(Method::POST)
                .uri(self.path("webrtc"))
                .header("host", format!("{}:{}", self.host, self.port));
            let request =
                moli_net::text_body(request, "application/sdp", for_go2rtc(&offer, viewer))?;
            let (status, reply) =
                moli_net::plain_within(&self.host, self.port, request, ANSWER_WAIT).await?;
            if !status.is_success() {
                bail!(moli_i18n::tr!(
                    "pilotes.imou.direct_refuse",
                    status = status.as_u16()
                ));
            }
            let answer = String::from_utf8_lossy(&reply).into_owned();
            if !answer.starts_with("v=0") {
                bail!(moli_i18n::tr!(
                    "pilotes.imou.direct_sans_reponse",
                    name = self.name
                ));
            }
            Ok(answer)
        })
    }
}

#[must_use]
pub fn for_go2rtc(offer: &str, viewer: Option<IpAddr>) -> String {
    let mut out = String::with_capacity(offer.len());
    for line in offer.lines().map(str::trim_end) {
        if let Some(candidate) = line.strip_prefix("a=candidate:") {
            let mut fields: Vec<&str> = candidate.split_whitespace().collect();
            let hidden = fields
                .get(4)
                .is_some_and(|a| a.to_ascii_lowercase().ends_with(".local"));
            if hidden {
                let Some(ip) = viewer else { continue };
                let ip = ip.to_string();
                fields[4] = &ip;
                out.push_str("a=candidate:");
                out.push_str(&fields.join(" "));
                out.push_str("\r\n");
                continue;
            }
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out
}

pub(crate) fn encode(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    #[test]
    fn a_hidden_browser_candidate_gets_its_address() {
        let offer = "v=0\r\na=ice-ufrag:abcd\r\na=candidate:1 1 udp 2113937151 1f2e3d4c.local 54321 typ host generation 0\r\na=candidate:2 1 udp 2113937153 192.168.1.50 54322 typ host\r\n";
        let viewer: IpAddr = "192.168.1.50".parse().unwrap();
        let out = for_go2rtc(offer, Some(viewer));
        assert!(
            out.contains(
                "a=candidate:1 1 udp 2113937151 192.168.1.50 54321 typ host generation 0\r\n"
            )
        );
        assert!(out.contains("a=candidate:2 1 udp 2113937153 192.168.1.50 54322 typ host\r\n"));
        assert!(!out.contains(".local"));
        let out = for_go2rtc(offer, None);
        assert!(!out.contains("candidate:1 "));
        assert!(out.contains("candidate:2 "));
    }

    #[test]
    fn stream_names_are_escaped_in_paths() {
        let s = Stream {
            host: "nvr.example".into(),
            port: 1984,
            name: "jardin nord&1".into(),
        };
        assert_eq!(s.path("webrtc"), "/api/webrtc?src=jardin%20nord%261");

        assert_eq!(encode("camera-allee"), "camera-allee");
    }

    fn one_shot(
        status_line: &'static str,
        body: String,
    ) -> (Stream, mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (request_tx, request_rx) = mpsc::channel();
        thread::spawn(move || {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 8192];
            let header_end = loop {
                let n = match socket.read(&mut chunk) {
                    Ok(0) | Err(_) => break None,
                    Ok(n) => n,
                };
                buffer.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(pos + 4);
                }
            };
            let Some(header_end) = header_end else {
                return;
            };
            let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if !name.trim().eq_ignore_ascii_case("content-length") {
                        return None;
                    }
                    value.trim().parse::<usize>().ok()
                })
                .unwrap_or(0);
            while buffer.len() < header_end + length {
                match socket.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                }
            }
            let _ = request_tx.send(String::from_utf8_lossy(&buffer).into_owned());
            let reply = format!(
                "{status_line}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes());
        });
        (
            Stream {
                host: "127.0.0.1".into(),
                port,
                name: "jardin".into(),
            },
            request_rx,
        )
    }

    #[tokio::test]
    async fn signalling_posts_the_offer_and_returns_the_sdp_answer() {
        let answer = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\n";
        let (stream, requests) = one_shot("HTTP/1.1 200 OK", answer.to_owned());
        let offer = "v=0\r\na=candidate:1 1 udp 1 1f2e3d4c.local 54321 typ host\r\n";
        let viewer: IpAddr = "192.168.1.50".parse().unwrap();
        let got = stream.answer(offer.to_owned(), Some(viewer)).await.unwrap();
        assert_eq!(got, answer);
        let request = requests.recv().unwrap();
        let lower = request.to_ascii_lowercase();
        assert!(lower.starts_with("post /api/webrtc?src=jardin http/1.1\r\n"));
        assert!(lower.contains("content-type: application/sdp"));
        assert!(request.contains("192.168.1.50 54321"));
    }

    #[tokio::test]
    async fn error_bodies_never_come_out_in_an_error() {
        let body = "streams: jardin: rtsp://admin:motdepasse@192.168.1.25:554/live";
        let (stream, _) = one_shot("HTTP/1.1 500 Internal Server Error", body.to_owned());
        let offer = "v=0\r\na=candidate:2 1 udp 1 192.168.1.50 5 typ host\r\n";
        let error = stream.answer(offer.to_owned(), None).await.unwrap_err().to_string();
        assert!(error.contains("500"), "{error}");
        assert!(!error.contains("motdepasse") && !error.contains("rtsp"), "{error}");
    }

    #[tokio::test]
    async fn a_non_sdp_answer_is_refused() {
        let body = "streams: jardin: rtsp://admin:motdepasse@192.168.1.25:554/live";
        let (stream, _) = one_shot("HTTP/1.1 200 OK", body.to_owned());
        let error = stream
            .answer("v=0\r\n".to_owned(), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.contains("motdepasse") && !error.contains("rtsp"), "{error}");
    }
}
