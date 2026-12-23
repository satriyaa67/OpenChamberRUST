//! Life cycle of the original Node server.

use std::{path::Path, time::Duration};

use tokio::process::{Child, Command};

use crate::{Error, proxy::Proxy};

pub struct Upstream {
    pub child: Child,
    pub port: u16,
}

/// The original server shuts OpenCode and terminals down on SIGTERM; give it time to.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const READY_TIMEOUT: Duration = Duration::from_secs(60);

impl Upstream {
    pub async fn start(package_dir: &Path) -> Result<Self, Error> {
        let cli = package_dir.join("build/bin/cli.js");
        if !cli.is_file() {
            return Err(format!(
                "{} not found; run scripts/fetch-upstream.sh first",
                cli.display()
            )
            .into());
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .port();
        let mut command = Command::new(
            std::env::var_os("OPENCHAMBER_RUST_NODE").unwrap_or_else(|| "node".into()),
        );
        command
            .arg(cli)
            .args([
                "serve",
                "--foreground",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        // Its own group: Ctrl+C in the terminal reaches this process only, which then
        // stops the server once instead of the server receiving two signals.
        #[cfg(unix)]
        command.process_group(0);
        let child = command
            .spawn()
            .map_err(|error| format!("could not start node: {error}"))?;
        Ok(Self { child, port })
    }

    pub async fn stop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            // SAFETY: plain signal to a child we own and have not reaped yet.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
            if tokio::time::timeout(STOP_TIMEOUT, self.child.wait())
                .await
                .is_ok()
            {
                return;
            }
        }
        let _ = self.child.kill().await;
    }
}

pub async fn wait_until_ready(proxy: &Proxy) -> Result<(), Error> {
    let attempt = async {
        while !matches!(proxy.get("/health", None).await, Ok(reply) if reply.status().is_success())
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(READY_TIMEOUT, attempt)
        .await
        .map_err(|_| "the original server did not become ready in 60 s".into())
}
