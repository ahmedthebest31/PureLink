//! The HTTP client: one request helper, and the short-link resolution on top of it.
//!
//! Everything that touches the network goes through [`http_request`], so the
//! timeout, the redirect policy and the response cap are decided in one place.
//!
//! On wasm32 there is no client: the request helper and the redirect hop are
//! compiled out, and [`resolve_url`] keeps a stub here that answers
//! [`Error::Unsupported`](crate::Error::Unsupported). That stub is the reason
//! this module is not itself gated off wasm32 - a caller there must still find
//! the function, and be told why it cannot work.

use crate::{Error, Result};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::OnceLock;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use url::Url;

/// Largest response body the HTTP helper accepts, in bytes.
///
/// A release binary is a few megabytes; the cap only exists so a broken or
/// hostile response cannot grow the process without a bound.
#[cfg(not(target_arch = "wasm32"))]
const MAX_RESPONSE_BYTES: u64 = 256 * 1024 * 1024;

/// HTTP verb used by the engine's few outbound requests.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Get,
    Head,
}

/// Minimal HTTP response: status, redirect target and the raw body.
///
/// The body stays bytes. Release binaries are downloaded through this type, and
/// decoding one as UTF-8 fails before a single byte reaches the disk.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    location: Option<String>,
    pub(crate) body: Vec<u8>,
}

#[cfg(not(target_arch = "wasm32"))]
impl HttpResponse {
    /// The body as text, for the two responses that really are text: the GitHub
    /// release payload and the rules file.
    ///
    /// A downloaded binary never goes through here.
    pub(crate) fn text(&self) -> Result<&str> {
        std::str::from_utf8(&self.body).map_err(|err| {
            Error::Message(format!(
                "network error: response was not valid UTF-8: {err}"
            ))
        })
    }
}

/// Install the rustls crypto provider once per process.
///
/// The client is built with `rustls-no-provider` so the binary does not pull in
/// a second TLS stack; the provider has to be registered before the first
/// HTTPS call.
#[cfg(not(target_arch = "wasm32"))]
fn ensure_crypto_provider() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        // rustls 0.23.48 marks the *ring* provider as deprecated because it
        // has no post-quantum key exchange. It is still the provider we want:
        // it builds everywhere without a C toolchain of its own, which keeps
        // the four release targets reproducible. Swapping providers is a
        // one-line change here if that trade-off ever needs revisiting.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn build_agent(timeout: Duration, max_redirects: u32) -> ureq::Agent {
    ensure_crypto_provider();
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(max_redirects)
        .http_status_as_error(false)
        .user_agent(concat!("PureLink/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn http_request(
    method: Method,
    url: &str,
    timeout: Duration,
    max_redirects: u32,
) -> Result<HttpResponse> {
    let agent = build_agent(timeout, max_redirects);
    let mut response = match method {
        Method::Get => agent.get(url).call(),
        Method::Head => agent.head(url).call(),
    }
    .map_err(|err| Error::Message(format!("network error: {err}")))?;
    let status = response.status().as_u16();
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());
    let body = match method {
        Method::Get => response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_vec()
            .map_err(|err| Error::Message(format!("network error: {err}")))?,
        Method::Head => Vec::new(),
    };
    Ok(HttpResponse {
        status,
        location,
        body,
    })
}

/// Follow one redirect hop without downloading the target body.
///
/// Mirrors the Go resolver: a HEAD request that refuses to follow redirects,
/// falling back to GET when HEAD fails at the transport level, and a 3 second
/// timeout. Returns the address to clean: the redirect target, or the short link
/// itself when the host does not redirect or cannot be reached.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn resolve_url(short_url: &str) -> Result<String> {
    let timeout = Duration::from_secs(3);
    let response = match http_request(Method::Head, short_url, timeout, 0) {
        Ok(response) => response,
        Err(_) => match http_request(Method::Get, short_url, timeout, 0) {
            Ok(response) => response,
            Err(_) => return Ok(short_url.to_string()),
        },
    };
    if (300..400).contains(&response.status) {
        if let Some(location) = response.location {
            if let Ok(base) = Url::parse(short_url) {
                if let Ok(target) = base.join(&location) {
                    // Only a real redirect to a different web page counts. A
                    // Location pointing at a non-http scheme, or back at the
                    // same address, leaves the original URL alone.
                    let is_web = matches!(target.scheme(), "http" | "https");
                    if is_web && target.as_str() != short_url {
                        return Ok(target.to_string());
                    }
                }
            }
        }
    }
    Ok(short_url.to_string())
}

/// Following a short link needs an HTTP client, and the browser target has none.
///
/// It answers with [`Error::Unsupported`] exactly like the three other network
/// helpers (`update_rules`, `check_for_updates`, `download_and_install`), so a
/// wasm32 host is never told "the shortener did not redirect" when the truth is
/// "this build cannot ask". That matters in a browser: a host that believes the
/// hop was tried and failed may try it itself, from the page's origin.
#[cfg(target_arch = "wasm32")]
pub(crate) fn resolve_url(_short_url: &str) -> Result<String> {
    Err(Error::Unsupported)
}
