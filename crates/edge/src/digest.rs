//! RFC 7616 HTTP Digest authentication (MD5 and SHA-256, `qop=auth` plus the
//! legacy no-qop form). Hikvision ISAPI devices challenge once per connection
//! and then accept preemptive `Authorization` headers with an incrementing
//! nonce count.

use md5::Md5;
use sha2::{Digest, Sha256};

/// Hash algorithm offered by the challenge (with/without `-sess`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    Md5,
    Md5Sess,
    Sha256,
    Sha256Sess,
}

impl Algorithm {
    fn parse(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "sha-256-sess" => Self::Sha256Sess,
            "sha-256" => Self::Sha256,
            "md5-sess" => Self::Md5Sess,
            _ => Self::Md5,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Md5Sess => "MD5-sess",
            Self::Sha256 => "SHA-256",
            Self::Sha256Sess => "SHA-256-sess",
        }
    }

    fn hash(self, input: &str) -> String {
        match self {
            Self::Md5 | Self::Md5Sess => hex::encode(Md5::digest(input.as_bytes())),
            Self::Sha256 | Self::Sha256Sess => hex::encode(Sha256::digest(input.as_bytes())),
        }
    }

    fn is_sess(self) -> bool {
        matches!(self, Self::Md5Sess | Self::Sha256Sess)
    }
}

/// A parsed `WWW-Authenticate: Digest …` challenge.
#[derive(Clone, Debug)]
pub struct Challenge {
    pub realm: String,
    pub nonce: String,
    pub opaque: Option<String>,
    pub algorithm: Algorithm,
    /// `qop` options the server offered; we only ever use `auth`.
    pub qop_auth: bool,
    pub stale: bool,
}

impl Challenge {
    /// Parse a `WWW-Authenticate` header value. `None` when it is not Digest.
    pub fn parse(header: &str) -> Option<Self> {
        let header = header.trim();
        let rest = header
            .strip_prefix("Digest")
            .or_else(|| header.strip_prefix("digest"))?;
        let params = parse_params(rest);
        Some(Self {
            realm: params.get("realm").cloned().unwrap_or_default(),
            nonce: params.get("nonce").cloned()?,
            opaque: params.get("opaque").cloned(),
            algorithm: params
                .get("algorithm")
                .map(|a| Algorithm::parse(a))
                .unwrap_or(Algorithm::Md5),
            qop_auth: params
                .get("qop")
                .map(|q| q.split(',').any(|p| p.trim() == "auth"))
                .unwrap_or(false),
            stale: params
                .get("stale")
                .map(|s| s.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
        })
    }

    /// The `Authorization` header value for one request.
    ///
    /// `uri` is the path plus query exactly as sent on the request line.
    pub fn authorize(&self, username: &str, password: &str, method: &str, uri: &str, nc: u32, cnonce: &str) -> String {
        let algorithm = self.algorithm;
        let mut ha1 = algorithm.hash(&format!("{username}:{}:{password}", self.realm));
        if algorithm.is_sess() {
            ha1 = algorithm.hash(&format!("{ha1}:{}:{cnonce}", self.nonce));
        }
        let ha2 = algorithm.hash(&format!("{method}:{uri}"));

        let mut fields = format!(
            "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\"",
            escape(username),
            escape(&self.realm),
            escape(&self.nonce),
        );
        let response = if self.qop_auth {
            let response = algorithm.hash(&format!("{ha1}:{}:{nc:08x}:{cnonce}:auth:{ha2}", self.nonce));
            fields += &format!(", qop=auth, nc={nc:08x}, cnonce=\"{cnonce}\"");
            response
        } else {
            algorithm.hash(&format!("{ha1}:{}:{ha2}", self.nonce))
        };
        fields += &format!(", response=\"{response}\"");
        if let Some(opaque) = &self.opaque {
            fields += &format!(", opaque=\"{}\"", escape(opaque));
        }
        // Only name the algorithm when it is not the default (MD5).
        if algorithm != Algorithm::Md5 {
            fields += &format!(", algorithm={}", algorithm.name());
        }
        fields
    }

    /// Server side: verify an `Authorization` header against credentials —
    /// recompute the expected response from the client's own uri/nc/cnonce.
    /// Used by mock terminals in tests.
    pub fn verify(&self, username: &str, password: &str, method: &str, header: &str) -> bool {
        let Some(rest) = header.trim().strip_prefix("Digest") else {
            return false;
        };
        let params = parse_params(rest);
        let (Some(uri), Some(client_response)) = (params.get("uri"), params.get("response")) else {
            return false;
        };
        if params.get("nonce") != Some(&self.nonce) {
            return false;
        }
        let nc = params
            .get("nc")
            .and_then(|v| u32::from_str_radix(v, 16).ok())
            .unwrap_or(0);
        let cnonce = params.get("cnonce").cloned().unwrap_or_default();
        let expected = self.authorize(username, password, method, uri, nc, &cnonce);
        let expected_params = parse_params(expected.strip_prefix("Digest").unwrap_or(&expected));
        expected_params.get("response") == Some(client_response)
    }
}

fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Parse `k=v, k2="v2"` pairs into a map. Handles quoted commas and escapes.
fn parse_params(input: &str) -> std::collections::HashMap<String, String> {
    let mut params = std::collections::HashMap::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    let n = bytes.len();
    while i < n {
        while i < n && (bytes[i] == b',' || bytes[i] == b' ') {
            i += 1;
        }
        let start = i;
        while i < n && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        let key = input[start..i].trim().to_ascii_lowercase();
        if i >= n || bytes[i] != b'=' {
            break;
        }
        i += 1;
        let value = if i < n && bytes[i] == b'"' {
            i += 1;
            let mut v = String::new();
            while i < n && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 1;
                }
                v.push(bytes[i] as char);
                i += 1;
            }
            i += 1;
            v
        } else {
            let start = i;
            while i < n && bytes[i] != b',' {
                i += 1;
            }
            input[start..i].trim().to_string()
        };
        if !key.is_empty() {
            params.insert(key, value);
        }
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 7616 MD5 example values (different credentials, same math).
    #[test]
    fn md5_digest_matches_rfc7616_math() {
        let challenge = Challenge::parse(
            "Digest realm=\"testrealm@host.com\", qop=\"auth,auth-int\", \
             nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", \
             opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"",
        )
        .unwrap();
        // Hand-computed: HA1 = md5("Mufasa:testrealm@host.com:Circle Of Life")
        let ha1 = hex::encode(Md5::digest(b"Mufasa:testrealm@host.com:Circle Of Life"));
        let ha2 = hex::encode(Md5::digest(b"GET:/dir/index.html"));
        let expected = hex::encode(Md5::digest(
            format!("{ha1}:dcd98b7102dd2f0e8b11d0f600bfb0c093:00000001:0a4f113b:auth:{ha2}").as_bytes(),
        ));
        let header = challenge.authorize("Mufasa", "Circle Of Life", "GET", "/dir/index.html", 1, "0a4f113b");
        assert!(header.contains(&format!("response=\"{expected}\"")));
        assert!(header.contains("nc=00000001"));
        assert!(header.contains("opaque=\"5ccc069c403ebaf9f0171e9517f40e41\""));
    }

    #[test]
    fn parses_sha256_and_no_qop() {
        let challenge =
            Challenge::parse("Digest realm=\"api\", nonce=\"abc\", algorithm=SHA-256, stale=false").unwrap();
        assert_eq!(challenge.algorithm, Algorithm::Sha256);
        assert!(!challenge.qop_auth);
        let header = challenge.authorize("u", "p", "GET", "/x", 1, "c");
        assert!(header.contains("algorithm=SHA-256"));
        assert!(!header.contains("qop="));
    }
}
