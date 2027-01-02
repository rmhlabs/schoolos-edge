//! HTTPS client for the SchoolOS cloud (`api.` surface). Every call carries
//! `Authorization: Bearer soe_…` (once paired) and the `X-Edge-Protocol`
//! version header. Edge connects out only; the cloud never calls in.

use std::time::Duration;

use edge_protocol::{
    CapabilityReport, DirectoryPage, DiscoveryReport, EdgeConfig, EventBatch, EventBatchResponse, PROTOCOL_HEADER,
    PROTOCOL_VERSION, PairRequest, PairResponse, SyncRequest, SyncResponse, UpdateOffer, paths,
};
use reqwest::{Method, StatusCode, header};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CloudError {
    /// DNS, TCP, TLS or timeout before a status came back: retry.
    #[error("transport: {0}")]
    Transport(#[from] reqwest::Error),
    /// The cloud answered with a non-2xx status.
    #[error("http {0}: {1}")]
    Http(u16, String),
    /// A 2xx body that did not decode.
    #[error("decode: {0}")]
    Decode(String),
}

impl CloudError {
    /// Whether the sync loop should back off and try again.
    pub fn retryable(&self) -> bool {
        match self {
            CloudError::Transport(_) => true,
            CloudError::Http(status, _) => *status == 408 || *status == 429 || *status >= 500,
            CloudError::Decode(_) => false,
        }
    }

    /// 401/403 — the token is dead; there is nothing to retry.
    pub fn is_auth_failure(&self) -> bool {
        matches!(self, CloudError::Http(401 | 403, _))
    }
}

#[derive(Clone)]
pub struct Cloud {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
}

impl Cloud {
    pub fn new(base: impl Into<String>, token: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("schoolos-edge/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client builds");
        Self {
            http,
            base: base.into().trim_end_matches('/').to_string(),
            token,
        }
    }

    pub fn set_token(&mut self, token: String) {
        self.token = Some(token);
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let url = format!("{}{}", self.base, path);
        let mut builder = self
            .http
            .request(method, &url)
            .header(header::ACCEPT, "application/json")
            .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string());
        if let Some(token) = &self.token {
            builder = builder.bearer_auth(token);
        }
        builder
    }

    async fn send<T: serde::de::DeserializeOwned>(&self, builder: reqwest::RequestBuilder) -> Result<T, CloudError> {
        let response = builder.send().await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(CloudError::Http(status.as_u16(), truncate(&body, 300)));
        }
        let body = response.bytes().await?;
        serde_json::from_slice(&body).map_err(|e| CloudError::Decode(e.to_string()))
    }

    /// `POST /pair` — unauthenticated; exchanges the one-time code for a token.
    pub async fn pair(&self, request: &PairRequest) -> Result<PairResponse, CloudError> {
        self.send(self.request(Method::POST, paths::PAIR).json(request)).await
    }

    /// `POST /sync` — the long-poll heartbeat. The request timeout covers the
    /// cloud's hold window plus slack.
    pub async fn sync(&self, request: &SyncRequest) -> Result<SyncResponse, CloudError> {
        let builder = self
            .request(Method::POST, paths::SYNC)
            .json(request)
            .timeout(Duration::from_secs(u64::from(request.wait_seconds) + 30));
        self.send(builder).await
    }

    /// `GET /config` — the full desired configuration.
    pub async fn config(&self) -> Result<EdgeConfig, CloudError> {
        self.send(self.request(Method::GET, paths::CONFIG)).await
    }

    /// `POST /events` — a batch from one terminal.
    pub async fn post_events(&self, batch: &EventBatch) -> Result<EventBatchResponse, CloudError> {
        self.send(self.request(Method::POST, paths::EVENTS).json(batch)).await
    }

    /// `POST /capabilities` — what one terminal can do.
    pub async fn post_capabilities(&self, report: &CapabilityReport) -> Result<(), CloudError> {
        self.send_empty(self.request(Method::POST, paths::CAPABILITIES).json(report))
            .await
    }

    /// `POST /directory` — one page of the on-terminal directory snapshot.
    pub async fn post_directory(&self, page: &DirectoryPage) -> Result<(), CloudError> {
        self.send_empty(self.request(Method::POST, paths::DIRECTORY).json(page))
            .await
    }

    /// `POST /discovered` — terminals found on the LAN.
    pub async fn post_discovered(&self, report: &DiscoveryReport) -> Result<(), CloudError> {
        self.send_empty(self.request(Method::POST, paths::DISCOVERED).json(report))
            .await
    }

    /// `GET /update?target=…&version=…&channel=…`. `None` on 204 (current).
    pub async fn check_update(
        &self,
        target: &str,
        version: &str,
        channel: &str,
    ) -> Result<Option<UpdateOffer>, CloudError> {
        let response = self
            .request(Method::GET, paths::UPDATE)
            .query(&[("target", target), ("version", version), ("channel", channel)])
            .send()
            .await?;
        match response.status() {
            StatusCode::NO_CONTENT => Ok(None),
            status if status.is_success() => {
                let body = response.bytes().await?;
                serde_json::from_slice(&body)
                    .map(Some)
                    .map_err(|e| CloudError::Decode(e.to_string()))
            }
            status => {
                let body = response.text().await.unwrap_or_default();
                Err(CloudError::Http(status.as_u16(), truncate(&body, 300)))
            }
        }
    }

    /// Download an update artifact to a byte vector.
    pub async fn download(&self, url: &str) -> Result<bytes::Bytes, CloudError> {
        let response = self.http.get(url).timeout(Duration::from_secs(900)).send().await?;
        if !response.status().is_success() {
            return Err(CloudError::Http(
                response.status().as_u16(),
                "update download failed".to_string(),
            ));
        }
        Ok(response.bytes().await?)
    }

    async fn send_empty(&self, builder: reqwest::RequestBuilder) -> Result<(), CloudError> {
        let response = builder.send().await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(CloudError::Http(status.as_u16(), truncate(&body, 300)));
        }
        Ok(())
    }
}

fn truncate(body: &str, max: usize) -> String {
    if body.len() <= max {
        body.to_string()
    } else {
        format!("{}…", &body[..body.floor_char_boundary(max)])
    }
}
