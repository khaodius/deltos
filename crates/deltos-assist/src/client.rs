//! The OpenAI-style chat API that Ollama, llama.cpp's server, LM Studio, vLLM and most
//! hosted services speak.

use std::time::Duration;

use serde_json::{Value as Json, json};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Setup(String),
    #[error("could not reach the model: {0}")]
    Network(#[from] reqwest::Error),
    #[error("the model's server answered {status}: {message}")]
    Status { status: u16, message: String },
    #[error("the model's answer could not be read: {0}")]
    Answer(String),
}

/// Where questions go.
#[derive(Clone, PartialEq, Eq)]
pub struct Provider {
    /// The API's base, such as `http://localhost:11434/v1`; `/chat/completions` is added.
    pub endpoint: String,
    pub model: String,
    pub api_key: Option<String>,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "…"))
            .finish()
    }
}

/// Longest a model may take to answer. Local models on a CPU are slow.
pub const TIMEOUT: Duration = Duration::from_secs(180);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest answer read.
const MAX_ANSWER: u64 = 2 * 1024 * 1024;

impl Provider {
    /// The chat URL, checked: `http` or `https`, and a key only ever goes over `https`
    /// or to this computer.
    pub fn url(&self) -> Result<url::Url, Error> {
        let base = self.endpoint.trim().trim_end_matches('/');
        let url = url::Url::parse(&format!("{base}/chat/completions"))
            .map_err(|e| Error::Setup(format!("The endpoint is not a URL: {e}")))?;
        match url.scheme() {
            "https" => {}
            "http" if is_local(&url) => {}
            "http" if self.api_key.is_none() && is_private(&url) => {}
            "http" if self.api_key.is_some() => {
                return Err(Error::Setup(
                    "An API key is only sent over https, or to this computer.".into(),
                ));
            }
            "http" => {
                return Err(Error::Setup(
                    "Use https for a model outside this computer and your network.".into(),
                ));
            }
            other => {
                return Err(Error::Setup(format!(
                    "{other} endpoints are not supported."
                )));
            }
        }
        if self.model.trim().is_empty() {
            return Err(Error::Setup("Choose a model in Settings.".into()));
        }
        Ok(url)
    }

    /// The host questions go to, for the panel to name.
    pub fn host(&self) -> Option<String> {
        let base = self.endpoint.trim();
        url::Url::parse(base)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
    }

    /// Sends `messages` and returns the answer's text. Runs on a Tokio runtime.
    pub async fn complete(&self, messages: Json) -> Result<String, Error> {
        let url = self.url()?;
        // No redirects: one could carry the schema, or the key, somewhere else.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(TIMEOUT)
            .build()?;
        let body = json!({
            "model": self.model.trim(),
            "messages": messages,
            "temperature": 0,
            "stream": false,
        });
        let mut request = client.post(url).json(&body);
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.trim().is_empty()) {
            request = request.bearer_auth(key.trim());
        }
        let mut response = request.send().await?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len() as u64 + chunk.len() as u64 > MAX_ANSWER {
                return Err(Error::Answer("it is too large".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        let parsed: Option<Json> = serde_json::from_slice(&bytes).ok();
        if !status.is_success() {
            let message = parsed
                .as_ref()
                .and_then(|j| {
                    j.pointer("/error/message")
                        .or_else(|| j.get("error"))
                        .and_then(Json::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned());
            let message: String = message
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .take(300)
                .collect();
            return Err(Error::Status {
                status: status.as_u16(),
                message,
            });
        }
        let parsed = parsed.ok_or_else(|| Error::Answer("it is not JSON".into()))?;
        parsed
            .pointer("/choices/0/message/content")
            .and_then(Json::as_str)
            .map(str::to_owned)
            .ok_or_else(|| Error::Answer("it has no message".into()))
    }
}

/// Whether `url` is on this computer or a private network, where plain http is usual
/// for a model server.
fn is_private(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => {
            let d = d.to_ascii_lowercase();
            d.ends_with(".local")
                || d.ends_with(".lan")
                || d.ends_with(".internal")
                || !d.contains('.')
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback() || (ip.segments()[0] & 0xFE00) == 0xFC00,
        None => false,
    }
}

/// The scheme, host and port of an endpoint, which a saved key is bound to.
pub fn origin(endpoint: &str) -> Option<String> {
    url::Url::parse(endpoint.trim())
        .ok()
        .map(|u| u.origin().ascii_serialization())
        .filter(|o| o != "null")
}

fn is_local(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(endpoint: &str, key: Option<&str>) -> Provider {
        Provider {
            endpoint: endpoint.into(),
            model: "m".into(),
            api_key: key.map(str::to_owned),
        }
    }

    #[test]
    fn keys_only_go_over_https_or_to_this_computer() {
        assert!(provider("http://localhost:11434/v1", None).url().is_ok());
        assert!(
            provider("http://127.0.0.1:8080/v1/", Some("k"))
                .url()
                .is_ok()
        );
        assert!(provider("http://192.168.1.5/v1", None).url().is_ok());
        assert!(provider("http://gpu-box:11434/v1", None).url().is_ok());
        assert!(
            provider("http://models.example.com/v1", None)
                .url()
                .is_err()
        );
        assert!(provider("http://192.168.1.5/v1", Some("k")).url().is_err());
        assert_eq!(
            origin("https://Example.com:8443/v1/").as_deref(),
            Some("https://example.com:8443")
        );
        assert_eq!(origin("nope"), None);
        assert!(provider("http://example.com/v1", Some("k")).url().is_err());
        assert!(provider("https://example.com/v1", Some("k")).url().is_ok());
        assert!(provider("ftp://example.com", None).url().is_err());
        assert!(provider("not a url", None).url().is_err());
        let mut no_model = provider("https://example.com/v1", None);
        no_model.model = " ".into();
        assert!(no_model.url().is_err());
        assert_eq!(
            provider("https://example.com/v1/", None)
                .url()
                .unwrap()
                .as_str(),
            "https://example.com/v1/chat/completions"
        );
        assert!(!format!("{:?}", provider("x", Some("secret"))).contains("secret"));
    }

    /// One HTTP exchange against a server on this machine.
    async fn serve_once(status: &str, body: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = s.read(&mut buf).await;
            s.write_all(response.as_bytes()).await.unwrap();
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn reads_answers_and_errors() {
        let ok = serve_once(
            "200 OK",
            r#"{"choices":[{"message":{"role":"assistant","content":"```sql\nSELECT 1\n```"}}]}"#,
        )
        .await;
        let text = provider(&ok, Some("k")).complete(json!([])).await.unwrap();
        assert!(text.contains("SELECT 1"));
        let bad = serve_once(
            "404 Not Found",
            r#"{"error":{"message":"model not found"}}"#,
        )
        .await;
        let e = provider(&bad, None).complete(json!([])).await.unwrap_err();
        assert_eq!(
            e.to_string(),
            "the model's server answered 404: model not found"
        );
        // A redirect is not followed, so nothing is posted twice or elsewhere.
        let moved = serve_once("307 Temporary Redirect", "").await;
        let e = provider(&moved, Some("k"))
            .complete(json!([]))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("307"), "{e}");
    }
}
