//! Front server: answers the ported routes itself, forwards everything else to
//! the original OpenChamber server, which it starts on a private loopback port.

mod gate;
mod modules;
mod proxy;
mod shell_env;
mod upstream;

use std::{net::SocketAddr, sync::Arc};

use http_body_util::BodyExt;
use hyper::{Request, StatusCode, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;

type Error = Box<dyn std::error::Error + Send + Sync>;

struct Options {
    port: u16,
    upstream_dir: std::path::PathBuf,
}

const USAGE: &str =
    "usage: openchamber-rust [--port 3000] [--upstream-dir upstream/node_modules/@openchamber/web]";

fn parse_options() -> Result<Options, Error> {
    let mut options = Options {
        port: 3000,
        upstream_dir: "upstream/node_modules/@openchamber/web".into(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("{arg} needs a value\n{USAGE}"))
        };
        match arg.as_str() {
            "--port" => options.port = value()?.parse()?,
            "--upstream-dir" => options.upstream_dir = value()?.into(),
            _ => return Err(format!("unknown option {arg}\n{USAGE}").into()),
        }
    }
    Ok(options)
}

pub struct App {
    pub proxy: proxy::Proxy,
    pub modules: modules::Modules,
}

async fn handle(
    app: Arc<App>,
    req: Request<Incoming>,
) -> Result<proxy::Reply, std::convert::Infallible> {
    if app.modules.may_change(&req) {
        let (parts, body) = req.into_parts();
        let Ok(body) = body.collect().await else {
            return Ok(proxy::error_reply(
                StatusCode::BAD_REQUEST,
                "Incomplete body",
            ));
        };
        let req = Request::from_parts(parts, body.to_bytes());
        // A task of its own, so a change is finished even if the browser stops waiting.
        let change = tokio::spawn(async move { app.modules.change(req, &app.proxy).await });
        return Ok(finished(change).await);
    }
    if app.modules.must_wait(&req) {
        let change =
            tokio::spawn(async move { app.modules.forward_in_turn(req, &app.proxy).await });
        return Ok(finished(change).await);
    }
    if let Some(reply) = app.modules.try_answer(&req, &app.proxy).await {
        return Ok(reply);
    }
    Ok(app.proxy.forward(req).await)
}

async fn finished(change: tokio::task::JoinHandle<proxy::Reply>) -> proxy::Reply {
    change.await.unwrap_or_else(|error| {
        eprintln!("a change failed: {error}");
        proxy::error_reply(StatusCode::INTERNAL_SERVER_ERROR, "The change failed")
    })
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut hangup = signal(SignalKind::hangup()).expect("SIGHUP handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
            _ = hangup.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let options = parse_options()?;

    // Loopback only. The original server trusts loopback peers (local diagnostics,
    // desktop token), and behind this process every peer would look like one.
    let address = SocketAddr::from(([127, 0, 0, 1], options.port));
    let listener = TcpListener::bind(address).await?;

    let mut upstream = upstream::Upstream::start(&options.upstream_dir).await?;
    let started = tokio::select! {
        ready = async {
            let proxy = proxy::Proxy::new(upstream.port);
            upstream::wait_until_ready(&proxy).await?;
            let modules = modules::Modules::load(&options.upstream_dir, &proxy).await?;
            Ok::<_, Error>(App { proxy, modules })
        } => ready,
        _ = shutdown_signal() => Err("interrupted during startup".into()),
        status = upstream.child.wait() => Err(format!("the original server exited during startup: {status:?}").into()),
    };
    let app = match started {
        Ok(app) => Arc::new(app),
        Err(error) => {
            upstream.stop().await;
            return Err(error);
        }
    };
    println!(
        "listening on http://{} (original server on port {})",
        listener.local_addr()?,
        upstream.port
    );
    println!("answered in Rust: {}", app.modules.describe());

    let accept = async {
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => {
                    eprintln!("accept failed: {error}");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
            };
            let _ = stream.set_nodelay(true);
            let app = app.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req| handle(app.clone(), req));
                // Connection errors here are clients going away; there is nobody to answer.
                let _ = http1::Builder::new()
                    .timer(TokioTimer::new())
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            });
        }
    };

    let result = tokio::select! {
        () = accept => Ok(()),
        () = shutdown_signal() => Ok(()),
        status = upstream.child.wait() => Err(format!("the original server exited: {status:?}").into()),
    };
    upstream.stop().await;
    result
}
