use super::{DnsError, DnsSource};
use async_trait::async_trait;
use reqwest::header::ACCEPT;
use serde::Deserialize;
use std::collections::HashSet;
use std::fmt::{self, Debug, Formatter};
use std::net::Ipv4Addr;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const MAX_CNAME_REDIRECTS: usize = 5;
const MAX_DOH_BODY_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DohHttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

#[async_trait]
pub trait DohTransport: Send + Sync {
    async fn get(&self, url: &str, cancel: &CancellationToken)
    -> Result<DohHttpResponse, DnsError>;
}

struct ReqwestDohTransport {
    client: reqwest::Client,
}

impl ReqwestDohTransport {
    fn new() -> Result<Self, DnsError> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| DnsError::InvalidConfiguration)?;
        Ok(Self { client })
    }
}

#[async_trait]
impl DohTransport for ReqwestDohTransport {
    async fn get(
        &self,
        url: &str,
        cancel: &CancellationToken,
    ) -> Result<DohHttpResponse, DnsError> {
        let request = self.client.get(url).header(ACCEPT, "application/dns-json");
        let mut response = tokio::select! {
            () = cancel.cancelled() => return Err(DnsError::Canceled),
            result = request.send() => result.map_err(|_| DnsError::Source(
                "DoH HTTP request failed".to_owned(),
            ))?,
        };
        let status = response.status().as_u16();
        let mut body = Vec::new();
        loop {
            let chunk = tokio::select! {
                () = cancel.cancelled() => return Err(DnsError::Canceled),
                result = response.chunk() => result.map_err(|_| DnsError::Source(
                    "DoH response read failed".to_owned(),
                ))?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            if body.len().saturating_add(chunk.len()) > MAX_DOH_BODY_BYTES {
                return Err(DnsError::ResponseTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(DohHttpResponse { status, body })
    }
}

pub struct DohJsonSource {
    name: String,
    endpoint: reqwest::Url,
    transport: Arc<dyn DohTransport>,
}

impl Debug for DohJsonSource {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DohJsonSource")
            .field("name", &self.name)
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl DohJsonSource {
    /// Creates a production `DoH` source using a hardened reqwest client.
    ///
    /// # Errors
    ///
    /// Returns [`DnsError::InvalidConfiguration`] for a blank name or client
    /// construction failure, and [`DnsError::InvalidEndpoint`] unless the
    /// endpoint is an absolute HTTPS URL.
    pub fn new(name: &str, endpoint: &str) -> Result<Self, DnsError> {
        Self::with_transport(name, endpoint, Arc::new(ReqwestDohTransport::new()?))
    }

    /// Creates a `DoH` source with an injected transport for deterministic tests.
    ///
    /// # Errors
    ///
    /// Returns [`DnsError::InvalidConfiguration`] for a blank name and
    /// [`DnsError::InvalidEndpoint`] unless the endpoint is absolute HTTPS.
    pub fn with_transport(
        name: &str,
        endpoint: &str,
        transport: Arc<dyn DohTransport>,
    ) -> Result<Self, DnsError> {
        if name.trim().is_empty() {
            return Err(DnsError::InvalidConfiguration);
        }
        let endpoint = reqwest::Url::parse(endpoint).map_err(|_| DnsError::InvalidEndpoint)?;
        if endpoint.scheme() != "https" || endpoint.host_str().is_none() {
            return Err(DnsError::InvalidEndpoint);
        }
        Ok(Self {
            name: name.to_owned(),
            endpoint,
            transport,
        })
    }

    fn request_url(&self, name: &str) -> String {
        let mut url = self.endpoint.clone();
        url.query_pairs_mut()
            .append_pair("name", name)
            .append_pair("type", "A");
        url.into()
    }
}

#[async_trait]
impl DnsSource for DohJsonSource {
    fn name(&self) -> &str {
        &self.name
    }

    async fn resolve_ipv4(
        &self,
        domain: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Ipv4Addr>, DnsError> {
        let mut current = normalize_dns_name(domain);
        if current.is_empty() {
            return Err(DnsError::InvalidDomain);
        }
        let mut visited = HashSet::from([current.clone()]);
        let mut redirects = 0;

        loop {
            if cancel.is_cancelled() {
                return Err(DnsError::Canceled);
            }
            let response = self
                .transport
                .get(&self.request_url(&current), cancel)
                .await?;
            if !(200..300).contains(&response.status) {
                return Err(DnsError::HttpStatus(response.status));
            }
            if response.body.len() > MAX_DOH_BODY_BYTES {
                return Err(DnsError::ResponseTooLarge);
            }
            let parsed: WireResponse =
                serde_json::from_slice(&response.body).map_err(|_| DnsError::InvalidResponse)?;
            let status = parsed.status.ok_or(DnsError::InvalidResponse)?;
            if status != 0 {
                return Err(DnsError::DnsStatus(status));
            }

            let records = parsed
                .answers
                .into_iter()
                .filter_map(WireAnswer::into_record)
                .collect::<Vec<_>>();
            let mut reachable = current.clone();
            let mut followed_cname = false;
            loop {
                let addresses = records
                    .iter()
                    .filter(|record| record.kind == 1 && record.owner == reachable)
                    .filter_map(|record| record.data.parse::<Ipv4Addr>().ok())
                    .collect::<Vec<_>>();
                if !addresses.is_empty() {
                    return Ok(addresses);
                }

                let cname = records
                    .iter()
                    .find(|record| record.kind == 5 && record.owner == reachable)
                    .map(|record| normalize_dns_name(&record.data))
                    .filter(|target| !target.is_empty());
                let Some(cname) = cname else {
                    if !followed_cname {
                        return Ok(Vec::new());
                    }
                    current = reachable;
                    break;
                };
                if !visited.insert(cname.clone()) {
                    return Err(DnsError::CnameLoop);
                }
                redirects += 1;
                if redirects > MAX_CNAME_REDIRECTS {
                    return Err(DnsError::CnameDepth);
                }
                reachable = cname;
                followed_cname = true;
            }
        }
    }
}

#[derive(Deserialize)]
struct WireResponse {
    #[serde(rename = "Status")]
    status: Option<i32>,
    #[serde(rename = "Answer", default)]
    answers: Vec<WireAnswer>,
}

#[derive(Deserialize)]
struct WireAnswer {
    name: Option<String>,
    #[serde(rename = "type")]
    kind: Option<u16>,
    data: Option<String>,
}

impl WireAnswer {
    fn into_record(self) -> Option<AnswerRecord> {
        let owner = normalize_dns_name(&self.name?);
        let kind = self.kind?;
        let data = self.data?.trim().to_owned();
        (!owner.is_empty()).then_some(AnswerRecord { owner, kind, data })
    }
}

struct AnswerRecord {
    owner: String,
    kind: u16,
    data: String,
}

fn normalize_dns_name(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}
