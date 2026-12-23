//! Decides which requests Rust may answer. Anything unusual goes to the original
//! server unchanged, so a doubt here costs speed, never correctness.

use hyper::{HeaderMap, Method, Request, header};

use crate::proxy::Proxy;

/// A plain local GET: no proxy in front, no relay, no client token, no foreign origin.
pub fn is_plain_local_get<B>(req: &Request<B>) -> bool {
    if req.method() != Method::GET {
        return false;
    }
    let headers = req.headers();
    let mut hosts = headers.get_all(header::HOST).iter();
    let (Some(host), None) = (
        hosts.next().and_then(|value| value.to_str().ok()),
        hosts.next(),
    ) else {
        return false;
    };
    is_loopback_host(host)
        && !headers.keys().any(|name| {
            let name = name.as_str();
            matches!(
                name,
                "origin"
                    | "authorization"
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
