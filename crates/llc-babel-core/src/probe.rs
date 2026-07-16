use async_trait::async_trait;
use reqwest::header::USER_AGENT;
use std::error::Error;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

const MAX_NOTICE_BODY_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Endpoint {
    Api,
    Notice,
}

impl Endpoint {
    pub const ALL: [Self; 2] = [Self::Api, Self::Notice];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Api => "www",
            Self::Notice => "notice",
        }
    }

    #[must_use]
    pub const fn domain(self) -> &'static str {
        match self {
            Self::Api => "www.limbuscompanyapi.com",
            Self::Notice => "notice.limbuscompanyapi.com",
        }
    }

    #[must_use]
    pub const fn url(self) -> &'static str {
        match self {
            Self::Api => "https://www.limbuscompanyapi.com/",
            Self::Notice => "https://notice.limbuscompanyapi.com/",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeFailure {
    None,
    Connection,
    Timeout,
    Tls,
    HttpStatus,
    BusinessContent,
    Canceled,
    Network,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportFailure {
    Connection,
    Tls,
    Canceled,
    Network,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeHttpResponse {
    pub status: u16,
    pub has_api_gateway_header: bool,
    pub body: Vec<u8>,
    pub elapsed: Duration,
}

#[async_trait]
pub trait ProbeTransport: Send + Sync {
    async fn send(
        &self,
        endpoint: Endpoint,
        ip: Ipv4Addr,
        cancel: &CancellationToken,
    ) -> Result<ProbeHttpResponse, TransportFailure>;
}

#[async_trait]
pub trait Probe: Send + Sync {
    async fn probe(
        &self,
        endpoint: Endpoint,
        ip: Ipv4Addr,
        cancel: &CancellationToken,
    ) -> Result<ProbeResult, ProbeError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeResult {
    pub endpoint: Endpoint,
    pub ip: Ipv4Addr,
    pub success: bool,
    pub elapsed: Duration,
    pub status: Option<u16>,
    pub failure: ProbeFailure,
    pub error_summary: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum ProbeError {
    #[error("probe was canceled by its caller")]
    Canceled,
    #[error("probe timeout must be positive")]
    InvalidTimeout,
}

pub struct EndpointProbe {
    transport: Arc<dyn ProbeTransport>,
    timeout: Duration,
}

impl EndpointProbe {
    /// Creates the production pinned-IP HTTPS probe.
    ///
    /// # Errors
    ///
    /// Returns [`ProbeError::InvalidTimeout`] when `timeout` is zero.
    pub fn new(timeout: Duration) -> Result<Self, ProbeError> {
        Self::with_transport(Arc::new(ReqwestPinnedTransport), timeout)
    }

    /// Creates a probe with an injected transport.
    ///
    /// # Errors
    ///
    /// Returns [`ProbeError::InvalidTimeout`] when `timeout` is zero.
    pub fn with_transport(
        transport: Arc<dyn ProbeTransport>,
        timeout: Duration,
    ) -> Result<Self, ProbeError> {
        if timeout.is_zero() {
            return Err(ProbeError::InvalidTimeout);
        }
        Ok(Self { transport, timeout })
    }

    /// Probes a fixed business endpoint through one candidate IPv4 address.
    ///
    /// # Errors
    ///
    /// Returns [`ProbeError::Canceled`] only for caller cancellation. Expected
    /// endpoint and transport failures are represented in [`ProbeResult`].
    pub async fn probe(
        &self,
        endpoint: Endpoint,
        ip: Ipv4Addr,
        cancel: &CancellationToken,
    ) -> Result<ProbeResult, ProbeError> {
        if cancel.is_cancelled() {
            return Err(ProbeError::Canceled);
        }
        let started = Instant::now();
        let work_cancel = cancel.child_token();
        let transport = self.transport.send(endpoint, ip, &work_cancel);
        let outcome = tokio::select! {
            () = cancel.cancelled() => {
                work_cancel.cancel();
                return Err(ProbeError::Canceled);
            }
            outcome = tokio::time::timeout(self.timeout, transport) => outcome,
        };
        match outcome {
            Err(_) => {
                work_cancel.cancel();
                Ok(failed_result(
                    endpoint,
                    ip,
                    started.elapsed(),
                    ProbeFailure::Timeout,
                ))
            }
            Ok(Err(TransportFailure::Canceled)) if cancel.is_cancelled() => {
                Err(ProbeError::Canceled)
            }
            Ok(Err(failure)) => Ok(failed_result(
                endpoint,
                ip,
                started.elapsed(),
                match failure {
                    TransportFailure::Connection => ProbeFailure::Connection,
                    TransportFailure::Tls => ProbeFailure::Tls,
                    TransportFailure::Canceled => ProbeFailure::Canceled,
                    TransportFailure::Network => ProbeFailure::Network,
                },
            )),
            Ok(Ok(response)) => {
                let failure = validate_response(endpoint, &response);
                Ok(ProbeResult {
                    endpoint,
                    ip,
                    success: failure == ProbeFailure::None,
                    elapsed: response.elapsed,
                    status: Some(response.status),
                    failure,
                    error_summary: error_summary(failure).map(str::to_owned),
                })
            }
        }
    }
}

#[async_trait]
impl Probe for EndpointProbe {
    async fn probe(
        &self,
        endpoint: Endpoint,
        ip: Ipv4Addr,
        cancel: &CancellationToken,
    ) -> Result<ProbeResult, ProbeError> {
        EndpointProbe::probe(self, endpoint, ip, cancel).await
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ReqwestPinnedTransport;

#[async_trait]
impl ProbeTransport for ReqwestPinnedTransport {
    async fn send(
        &self,
        endpoint: Endpoint,
        ip: Ipv4Addr,
        cancel: &CancellationToken,
    ) -> Result<ProbeHttpResponse, TransportFailure> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .pool_max_idle_per_host(0)
            .resolve(endpoint.domain(), SocketAddr::new(IpAddr::V4(ip), 443))
            .build()
            .map_err(|error| classify_reqwest_error(&error))?;
        let started = Instant::now();
        let mut response = tokio::select! {
            () = cancel.cancelled() => return Err(TransportFailure::Canceled),
            result = client
                .get(endpoint.url())
                .header(USER_AGENT, "LLC_BABEL/1.0")
                .send() => result.map_err(|error| classify_reqwest_error(&error))?,
        };
        let status = response.status().as_u16();
        let has_api_gateway_header = response.headers().contains_key("x-amz-apigw-id");
        let mut body = Vec::new();
        if endpoint == Endpoint::Notice && status == 200 {
            while body.len() <= MAX_NOTICE_BODY_BYTES {
                let chunk = tokio::select! {
                    () = cancel.cancelled() => return Err(TransportFailure::Canceled),
                    result = response.chunk() => result
                        .map_err(|error| classify_reqwest_error(&error))?,
                };
                let Some(chunk) = chunk else {
                    break;
                };
                let remaining = MAX_NOTICE_BODY_BYTES + 1 - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                if body.len() > MAX_NOTICE_BODY_BYTES {
                    break;
                }
            }
        }
        Ok(ProbeHttpResponse {
            status,
            has_api_gateway_header,
            body,
            elapsed: started.elapsed(),
        })
    }
}

fn classify_reqwest_error(error: &reqwest::Error) -> TransportFailure {
    let mut current: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(source) = current {
        if source.is::<rustls::Error>() {
            return TransportFailure::Tls;
        }
        current = source.source();
    }
    if error.is_connect() {
        TransportFailure::Connection
    } else {
        TransportFailure::Network
    }
}

fn validate_response(endpoint: Endpoint, response: &ProbeHttpResponse) -> ProbeFailure {
    match endpoint {
        Endpoint::Notice => {
            if response.status != 200 {
                return ProbeFailure::HttpStatus;
            }
            if response.body.len() > MAX_NOTICE_BODY_BYTES
                || !contains_bytes(&response.body, b"latestUpdateDate")
                || !contains_bytes(&response.body, b"noticeDetailList")
            {
                return ProbeFailure::BusinessContent;
            }
            ProbeFailure::None
        }
        Endpoint::Api => {
            if !(200..500).contains(&response.status) {
                ProbeFailure::HttpStatus
            } else if response.has_api_gateway_header {
                ProbeFailure::None
            } else {
                ProbeFailure::BusinessContent
            }
        }
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn failed_result(
    endpoint: Endpoint,
    ip: Ipv4Addr,
    elapsed: Duration,
    failure: ProbeFailure,
) -> ProbeResult {
    ProbeResult {
        endpoint,
        ip,
        success: false,
        elapsed,
        status: None,
        failure,
        error_summary: error_summary(failure).map(str::to_owned),
    }
}

const fn error_summary(failure: ProbeFailure) -> Option<&'static str> {
    match failure {
        ProbeFailure::None => None,
        ProbeFailure::Connection => Some("Connection to the endpoint failed."),
        ProbeFailure::Timeout => Some("The endpoint probe timed out."),
        ProbeFailure::Tls => Some("TLS negotiation or certificate validation failed."),
        ProbeFailure::HttpStatus => Some("The endpoint returned an unacceptable HTTP status."),
        ProbeFailure::BusinessContent => {
            Some("The endpoint response did not contain the required validation signals.")
        }
        ProbeFailure::Canceled => Some("The endpoint probe was canceled."),
        ProbeFailure::Network => Some("The endpoint probe failed due to a network error."),
    }
}
