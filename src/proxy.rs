//! Transparent HTTP/1.1 and WebSocket forwarding to the original server.

use http_body_util::{BodyExt, Empty, Full, combinators::BoxBody};
use hyper::{
    HeaderMap, Request, Response, StatusCode, Uri, Version,
    body::{Bytes, Incoming},
    header::{self, HeaderName, HeaderValue},
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo},
};

pub type Body = BoxBody<Bytes, hyper::Error>;
pub type Reply = Response<Body>;

pub fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

pub fn empty() -> Body {
    Empty::new().map_err(|never| match never {}).boxed()
}

const HOP_BY_HOP: [HeaderName; 6] = [
    header::CONNECTION,
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-connection"),
    header::TE,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    for name in named.iter().chain(&HOP_BY_HOP) {
        headers.remove(name);
    }
}

pub struct Proxy {
    client: Client<HttpConnector, Body>,
    port: u16,
}

impl Proxy {
    pub fn new(port: u16) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        // The original server keeps idle connections for 125 s; drop ours well before
        // that so a request never lands on a connection it is closing.
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(std::time::Duration::from_secs(60))
            .pool_timer(hyper_util::rt::TokioTimer::new())
            .build(connector);
        Self { client, port }
    }

    fn uri(&self, path_and_query: &str) -> Result<Uri, hyper::http::Error> {
        Uri::builder()
            .scheme("http")
            .authority(format!("127.0.0.1:{}", self.port))
            .path_and_query(path_and_query)
            .build()
    }

    /// A request of our own. `headers` are the caller's, for answers that depend on who asks.
    pub async fn get(
        &self,
        path: &str,
        headers: Option<&HeaderMap>,
    ) -> Result<Response<Incoming>, crate::Error> {
        let mut req = Request::get(self.uri(path)?).body(empty())?;
        if let Some(headers) = headers {
            for name in [header::HOST, header::COOKIE] {
                for value in headers.get_all(&name) {
                    req.headers_mut().append(name.clone(), value.clone());
                }
            }
        }
        Ok(self.client.request(req).await?)
    }

    pub async fn forward<B>(&self, mut req: Request<B>) -> Reply
    where
        B: hyper::body::Body<Data = Bytes, Error = hyper::Error> + Send + Sync + 'static,
    {
        let path = req
            .uri()
            .path_and_query()
            .map_or("/", |value| value.as_str());
        let Ok(uri) = self.uri(path) else {
            return error_reply(StatusCode::BAD_REQUEST, "Bad request target");
        };

        let upgrade = req.headers().get(header::UPGRADE).cloned();
        let client_side = upgrade.is_some().then(|| hyper::upgrade::on(&mut req));

        let (mut parts, body) = req.into_parts();
        parts.uri = uri;
        parts.version = Version::HTTP_11;
        // Headers that `Connection` names stay: without its `Origin`, the original server would
        // accept a request it has to refuse.
        for name in &HOP_BY_HOP {
            parts.headers.remove(name);
        }
        // When the disk is full, the original server leaves an upload's connection unusable.
        if parts.uri.path() == "/api/fs/upload" {
            parts
                .headers
                .insert(header::CONNECTION, HeaderValue::from_static("close"));
        }
        if let Some(protocol) = upgrade {
            parts.headers.insert(header::UPGRADE, protocol);
            parts
                .headers
                .insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        }

        let mut reply = match self
            .client
            .request(Request::from_parts(parts, body.boxed()))
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                eprintln!("the original server did not answer: {error}");
                return error_reply(
                    StatusCode::BAD_GATEWAY,
                    "The original server did not answer",
                );
            }
        };

        if reply.status() == StatusCode::SWITCHING_PROTOCOLS {
            let Some(client_side) = client_side else {
                return error_reply(StatusCode::BAD_GATEWAY, "Unexpected protocol switch");
            };
            let server_side = hyper::upgrade::on(&mut reply);
            tokio::spawn(async move {
                if let (Ok(client), Ok(server)) = tokio::join!(client_side, server_side) {
                    let (mut client, mut server) = (TokioIo::new(client), TokioIo::new(server));
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
            // Connection and Upgrade are the handshake itself, so they stay.
            return reply.map(|_| empty());
        }

        strip_hop_by_hop(reply.headers_mut());
        reply.map(BodyExt::boxed)
    }
}

pub fn error_reply(status: StatusCode, message: &str) -> Reply {
    let body = serde_json::json!({ "error": message }).to_string();
    let mut reply = Response::new(full(body));
    *reply.status_mut() = status;
    reply.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    reply
}
