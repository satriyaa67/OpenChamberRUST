//! Decides which requests Rust may answer. Anything unusual goes to the original
//! server unchanged, so a doubt here costs speed, never correctness.

use hyper::{
    HeaderMap, Method, Request,
    header::{self, HeaderName},
};

use crate::proxy::Proxy;

/// Larger bodies are streamed to the original server instead of being held in memory.
const MAX_BODY: u64 = 16 * 1024 * 1024;

pub fn is_plain_local_get<B>(req: &Request<B>) -> bool {
    req.method() == Method::GET
        && !req.headers().contains_key(header::ORIGIN)
        && is_plain_local(req)
}

/// A POST with a small, complete body that no other website can have sent.
pub fn is_plain_local_post<B>(req: &Request<B>) -> bool {
    let headers = req.headers();
    let text = |name| headers.get(name).map(|value| value.to_str().unwrap_or("?"));
    let host = text(header::HOST).unwrap_or_default();
    // Without a port the original server also adds headers for its own mobile app.
    let has_port = host
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
    let own_page = text(header::ORIGIN)
        .is_none_or(|origin| has_port && origin == format!("http://{}", host.to_ascii_lowercase()));
    let single = headers.iter().all(|(name, _)| {
        !matches!(
            name.as_str(),
            "origin" | "sec-fetch-site" | "content-length" | "content-type"
        ) || headers.get_all(name).iter().count() == 1
    });
    req.method() == Method::POST
        && own_page
        && text(HeaderName::from_static("sec-fetch-site")) != Some("cross-site")
        && single
        && has_body_up_to(req, MAX_BODY)
        && is_plain_local(req)
}

/// Whether a save can be read here to learn its file. The original server refuses larger ones.
pub fn has_readable_body<B>(req: &Request<B>) -> bool {
    has_body_up_to(req, 50 * 1024 * 1024)
}

fn has_body_up_to<B>(req: &Request<B>, most: u64) -> bool {
    let headers = req.headers();
    let length = headers.get(header::CONTENT_LENGTH);
    let length = length.and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    length.is_some_and(|length| length <= most)
        && !headers.contains_key(header::EXPECT)
        && !headers.contains_key(header::CONTENT_ENCODING)
        && !headers.contains_key(header::TRANSFER_ENCODING)
}

/// No proxy in front, no relay, no client token.
fn is_plain_local<B>(req: &Request<B>) -> bool {
    let headers = req.headers();
    let mut hosts = headers.get_all(header::HOST).iter();
    let (Some(host), None) = (
        hosts.next().and_then(|value| value.to_str().ok()),
        hosts.next(),
    ) else {
        return false;
    };
    // The original server refuses more than 16 KB.
    let size: usize = headers
        .iter()
        .map(|(name, value)| name.as_str().len() + value.len() + 4)
        .sum();
    size < 12 * 1024
        && is_loopback_host(host)
        && !headers.keys().any(|name| {
            let name = name.as_str();
            matches!(
                name,
                "authorization"
                    | "range"
                    | "if-match"
                    | "if-unmodified-since"
                    | "upgrade"
                    | "forwarded"
                    | "x-real-ip"
                    | "cf-connecting-ip"
                    | "true-client-ip"
                    | "x-http-method-override"
            ) || name.starts_with("x-forwarded-")
                || (name.starts_with("x-openchamber-") && name != "x-openchamber-surface")
        })
}

/// Exact names only: `openchamber-preview.localhost` serves other content.
fn is_loopback_host(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port))
            if port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok() =>
        {
            name
        }
        _ => host,
    };
    name.eq_ignore_ascii_case("localhost") || matches!(name, "127.0.0.1" | "[::1]")
}

/// Asks the original server on every request, because a password can be set, a session
/// ended or a tunnel opened while it runs. Browser sessions and passwordless access count;
/// paired clients and tunnels carry a `scope` and stay with the original server.
pub async fn is_authorized(proxy: &Proxy, headers: &HeaderMap) -> bool {
    use http_body_util::BodyExt;
    let Ok(reply) = proxy.get("/auth/session", Some(headers)).await else {
        return false;
    };
    if !reply.status().is_success() {
        return false;
    }
    let Ok(body) = reply.into_body().collect().await else {
        return false;
    };
    let Ok(status) = serde_json::from_slice::<serde_json::Value>(&body.to_bytes()) else {
        return false;
    };
    status["authenticated"] == true && status.get("scope").is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(headers: &[(&str, &str)]) -> Request<()> {
        let mut builder = Request::get("/api/fs/list");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(()).unwrap()
    }

    #[test]
    fn accepts_plain_local_requests() {
        for host in ["localhost:3000", "127.0.0.1", "[::1]:3000", "LOCALHOST"] {
            assert!(is_plain_local_get(&get(&[("host", host)])), "{host}");
        }
    }

    #[test]
    fn accepts_changes_only_from_its_own_page() {
        let post = |extra: &[(&'static str, &'static str)]| {
            let mut req = get(&[("host", "localhost:3000"), ("content-length", "2")]);
            *req.method_mut() = Method::POST;
            for (name, value) in extra {
                let name = HeaderName::from_static(name);
                if name == "host" || name == "content-length" {
                    req.headers_mut().remove(&name);
                }
                req.headers_mut().append(name, value.parse().unwrap());
            }
            is_plain_local_post(&req)
        };
        assert!(post(&[]));
        let origin = ("origin", "http://localhost:3000");
        assert!(post(&[origin, ("sec-fetch-site", "same-origin")]));
        for extra in [
            &[("origin", "http://evil.example")][..],
            &[("origin", "http://localhost:3001")],
            &[("origin", "https://localhost:3000")],
            &[("origin", "null")],
            &[("origin", "")],
            &[origin, origin],
            &[("sec-fetch-site", "cross-site")],
            &[origin, ("sec-fetch-site", "cross-site")],
            &[("host", "localhost"), ("origin", "http://localhost")],
            &[("host", "evil.example")],
            &[("content-length", "99999999")],
            &[("content-length", "x")],
            &[("transfer-encoding", "chunked")],
            &[("content-encoding", "gzip")],
            &[("expect", "100-continue")],
            &[("authorization", "Bearer x")],
            &[("x-forwarded-for", "1.2.3.4")],
        ] {
            assert!(!post(extra), "{extra:?}");
        }
        assert!(!is_plain_local_post(&get(&[("host", "localhost:3000")])));
    }

    #[test]
    fn leaves_everything_else_to_the_original_server() {
        for host in [
            "example.com",
            "192.168.1.5:3000",
            "openchamber-preview.localhost:3000",
            "localhost.evil.com",
            "localhost:65536",
            "localhost:",
            "localhost:+80",
        ] {
            assert!(!is_plain_local_get(&get(&[("host", host)])), "{host}");
        }
        assert!(!is_plain_local_get(&get(&[])));
        for header in [
            "origin",
            "authorization",
            "range",
            "if-match",
            "if-unmodified-since",
            "upgrade",
            "forwarded",
            "x-forwarded-for",
            "x-real-ip",
            "cf-connecting-ip",
            "true-client-ip",
            "x-http-method-override",
            "x-openchamber-relay-proof",
        ] {
            assert!(
                !is_plain_local_get(&get(&[("host", "localhost"), (header, "x")])),
                "{header}"
            );
        }
    }
}
