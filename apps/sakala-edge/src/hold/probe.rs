//! Checks whether a project's nodes still answer with the waking page.

use std::net::SocketAddr;

use reqwest::{Client, header::HOST, redirect};
use tokio::task::JoinSet;

use super::{PROBE_TIMEOUT, SLEEPING_HEADER, SLEEPING_WAKING};
use crate::source::USER_AGENT;

#[derive(Clone, Debug)]
pub struct Prober {
    http: Client,
}

impl Prober {
    pub fn new() -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            // Nodes are on a private network; nothing in between.
            .no_proxy()
            .redirect(redirect::Policy::none())
            .timeout(PROBE_TIMEOUT)
            .user_agent(USER_AGENT)
            .build()?;
        Ok(Self { http })
    }

    /// Whether `upstream` answers `HEAD /` for `host` with the waking marker.
    /// The `Host` header is sent as given, which is how the node router picks
    /// the project. No answer counts as no marker: the hold is released and
    /// Caddy's own proxy decides what the visitor gets.
    pub async fn waking(&self, host: &str, upstream: SocketAddr) -> bool {
        self.http
            .head(format!("http://{upstream}/"))
            .header(HOST, host)
            .send()
            .await
            .is_ok_and(|response| {
                response
                    .headers()
                    .get(SLEEPING_HEADER)
                    .is_some_and(|value| value == SLEEPING_WAKING)
            })
    }

    /// Whether any of `upstreams` still answers with the waking marker. They
    /// are checked at once, so one slow node costs one probe timeout.
    pub async fn any_waking(&self, host: &str, upstreams: &[SocketAddr]) -> bool {
        let mut checks = JoinSet::new();
        for &upstream in upstreams {
            let prober = self.clone();
            let host = host.to_owned();
            checks.spawn(async move { prober.waking(&host, upstream).await });
        }
        while let Some(result) = checks.join_next().await {
            if result.unwrap_or(false) {
                return true;
            }
        }
        false
    }
}
