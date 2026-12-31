//! The HTTP client every ISAPI endpoint goes through: digest auth with a
//! cached challenge (preemptive after the first 401), `?format=json` on JSON
//! endpoints, and bodies decoded as JSON or XML.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use edge_protocol::DeviceConfig;
use reqwest::{Method, header};
use serde_json::Value;

use super::DriverError;
use crate::digest::Challenge;
use crate::retry;
use crate::xmlconv::xml_to_value;

/// One request body: JSON by default, XML for the few endpoints that insist.
#[derive(Clone)]
pub enum Body {
    Json(Value),
    Xml(String),
}

impl Body {
    fn content_type(&self) -> &'static str {
        match self {
            Body::Json(_) => "application/json",
            Body::Xml(_) => "application/xml",
        }
    }

    fn bytes(&self) -> Vec<u8> {
        match self {
            Body::Json(v) => serde_json::to_vec(v).unwrap_or_default(),
            Body::Xml(s) => s.as_bytes().to_vec(),
        }
    }
}

/// A raw response. `json()` decodes either JSON or XML bodies.
pub struct IsapiResponse {
    pub status: u16,
    body: bytes::Bytes,
    content_type: String,
}

impl IsapiResponse {
    pub fn json(&self) -> Result<Value, DriverError> {
        let trimmed = self
            .body
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map(|i| &self.body[i..])
            .unwrap_or(&[][..]);
        if trimmed.is_empty() {
            return Ok(Value::Null);
        }
        if trimmed.starts_with(b"{") || trimmed.starts_with(b"[") {
            return serde_json::from_slice(trimmed).map_err(|e| DriverError::BadResponse(format!("json: {e}")));
        }
        if trimmed.starts_with(b"<") || self.content_type.contains("xml") || self.content_type.contains("html") {
            return Ok(xml_to_value(trimmed)?);
        }
        serde_json::from_slice(trimmed)
            .or_else(|_| xml_to_value(trimmed))
            .map_err(|e| DriverError::BadResponse(format!("response body: {e}")))
    }

    /// Hikvision says "unsupported" several ways: 404 on a known resource,
    /// or a 4xx whose subStatusCode names a missing feature.
    pub fn unsupported(&self) -> bool {
        self.status == 404 || self.status == 405 || self.status == 501
    }
}

impl From<crate::xmlconv::XmlError> for DriverError {
    fn from(e: crate::xmlconv::XmlError) -> Self {
        DriverError::BadResponse(e.to_string())
    }
}

/// ISAPI over HTTP(S) with digest auth.
pub struct IsapiClient {
    http: reqwest::Client,
    base: String,
    username: String,
    password: String,
    challenge: Mutex<Option<Challenge>>,
    nonce_count: AtomicU32,
    timeout: Duration,
}

impl IsapiClient {
    pub fn new(config: &DeviceConfig) -> Self {
        let scheme = if config.https { "https" } else { "http" };
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .danger_accept_invalid_certs(config.https)
            .build()
            .expect("reqwest client builds");
        Self {
            http,
            base: format!("{scheme}://{}:{}", config.host, config.port),
            username: config.username.clone().unwrap_or_default(),
            password: config.password.clone().unwrap_or_default(),
            challenge: Mutex::new(None),
            nonce_count: AtomicU32::new(0),
            timeout: Duration::from_secs(15),
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// `GET path?format=json` (plus `query`).
    pub async fn get_json(&self, path: &str) -> Result<Value, DriverError> {
        self.get_json_q(path, &[]).await
    }

    pub async fn get_json_q(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, DriverError> {
        let response = self.request(Method::GET, path, query, None, self.timeout).await?;
        self.ensure_ok(&response, path)?;
        response.json()
    }

    /// `POST path?format=json` with a JSON body, decoded response.
    pub async fn post_json(&self, path: &str, body: Value) -> Result<Value, DriverError> {
        let response = self
            .request(Method::POST, path, &[], Some(Body::Json(body)), self.timeout)
            .await?;
        self.ensure_ok(&response, path)?;
        response.json()
    }

    pub async fn put_json(&self, path: &str, body: Value) -> Result<Value, DriverError> {
        let response = self
            .request(Method::PUT, path, &[], Some(Body::Json(body)), self.timeout)
            .await?;
        self.ensure_ok(&response, path)?;
        response.json()
    }

    /// `PUT` with an XML body (door control, time, httpHosts).
    pub async fn put_xml(&self, path: &str, xml: String) -> Result<Value, DriverError> {
        let response = self
            .request(Method::PUT, path, &[], Some(Body::Xml(xml)), self.timeout)
            .await?;
        self.ensure_ok(&response, path)?;
        response.json()
    }

    /// `POST` with an XML body (fingerprint capture).
    pub async fn post_xml(&self, path: &str, xml: String) -> Result<Value, DriverError> {
        let response = self
            .request(Method::POST, path, &[], Some(Body::Xml(xml)), self.timeout)
            .await?;
        self.ensure_ok(&response, path)?;
        response.json()
    }

    /// A long-blocking request (remote card/finger capture).
    pub async fn get_json_wait(&self, path: &str, timeout: Duration) -> Result<Value, DriverError> {
        let response = self.request(Method::GET, path, &[], None, timeout).await?;
        self.ensure_ok(&response, path)?;
        response.json()
    }

    /// A long-blocking `POST` with an XML body.
    pub async fn post_xml_wait(&self, path: &str, xml: String, timeout: Duration) -> Result<Value, DriverError> {
        let response = self
            .request(Method::POST, path, &[], Some(Body::Xml(xml)), timeout)
            .await?;
        self.ensure_ok(&response, path)?;
        response.json()
    }

    /// `DELETE` with a JSON body (UserInfo/CardInfo deletes take conditions).
    pub async fn request_delete(&self, path: &str, body: Value) -> Result<Value, DriverError> {
        let response = self
            .request(Method::DELETE, path, &[], Some(Body::Json(body)), self.timeout)
            .await?;
        self.ensure_ok(&response, path)?;
        response.json()
    }

    /// The raw status + body, for endpoints where 4xx carries meaning.
    pub async fn post_raw(&self, path: &str, body: Value) -> Result<IsapiResponse, DriverError> {
        self.request(Method::POST, path, &[], Some(Body::Json(body)), self.timeout)
            .await
    }

    pub async fn get_raw(&self, path: &str) -> Result<IsapiResponse, DriverError> {
        self.request(Method::GET, path, &[], None, self.timeout).await
    }

    fn ensure_ok(&self, response: &IsapiResponse, path: &str) -> Result<(), DriverError> {
        if (200..300).contains(&response.status) {
            return Ok(());
        }
        let body = response.json().unwrap_or(Value::Null);
        let message = body
            .get("statusString")
            .or_else(|| body.get("subStatusCode"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("{path} failed"));
        Err(classify_status(response.status, message))
    }

    /// One request, retrying once after a fresh digest challenge.
    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Body>,
        timeout: Duration,
    ) -> Result<IsapiResponse, DriverError> {
        let mut query_full: Vec<(&str, &str)> = query.to_vec();
        if !query_full.iter().any(|(k, _)| *k == "format") {
            query_full.push(("format", "json"));
        }
        let uri = format!("{path}?{}", encode_query(&query_full));
        let url = format!("{}{}", self.base, uri);

        // First attempt: preemptive auth if we already hold a challenge.
        let response = self.send(&method, &url, &uri, body.clone(), timeout, true).await?;
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            return self.finish(response).await;
        }

        // 401: harvest the challenge, then retry with a fresh Authorization.
        let challenge = response
            .headers()
            .get_all(header::WWW_AUTHENTICATE)
            .iter()
            .filter_map(|h| h.to_str().ok())
            .find_map(Challenge::parse);
        let Some(challenge) = challenge else {
            return Err(DriverError::Protocol {
                status: 401,
                message: "unauthorized (no digest challenge)".into(),
            });
        };
        {
            let mut cached = self.challenge.lock().unwrap();
            // A non-stale 401 with a cached nonce usually means the nonce went
            // stale: reset the count either way.
            *cached = Some(challenge);
        }
        self.nonce_count.store(0, Ordering::Relaxed);
        let response = self.send(&method, &url, &uri, body, timeout, true).await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(DriverError::Auth);
        }
        self.finish(response).await
    }

    async fn send(
        &self,
        method: &Method,
        url: &str,
        uri: &str,
        body: Option<Body>,
        timeout: Duration,
        preemptive: bool,
    ) -> Result<reqwest::Response, DriverError> {
        let mut builder = self
            .http
            .request(method.clone(), url)
            .timeout(timeout)
            .header(header::ACCEPT, "application/json, application/xml");
        if let Some(challenge) = self.cached_challenge() {
            if preemptive && !self.username.is_empty() {
                let nc = self.nonce_count.fetch_add(1, Ordering::Relaxed) + 1;
                let cnonce = retry::rand_hex(16);
                builder = builder.header(
                    header::AUTHORIZATION,
                    challenge.authorize(&self.username, &self.password, method.as_str(), uri, nc, &cnonce),
                );
            }
        } else if self.username.is_empty() {
            // No credentials configured: send unauthenticated.
        }
        if let Some(body) = body {
            builder = builder
                .header(header::CONTENT_TYPE, body.content_type())
                .body(body.bytes());
        }
        builder.send().await.map_err(classify_transport)
    }

    fn cached_challenge(&self) -> Option<Challenge> {
        self.challenge.lock().unwrap().clone()
    }

    async fn finish(&self, response: reqwest::Response) -> Result<IsapiResponse, DriverError> {
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let body = response.bytes().await.map_err(classify_transport)?;
        Ok(IsapiResponse {
            status,
            body,
            content_type,
        })
    }
}

fn encode_query(query: &[(&str, &str)]) -> String {
    query
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn classify_transport(error: reqwest::Error) -> DriverError {
    if error.is_timeout() {
        DriverError::Timeout(error.to_string())
    } else {
        DriverError::Offline(error.to_string())
    }
}

fn classify_status(status: u16, message: String) -> DriverError {
    match status {
        401 | 403 => DriverError::Auth,
        404 | 405 | 501 => DriverError::Unsupported(message),
        _ => DriverError::Protocol { status, message },
    }
}
