use async_trait::async_trait;
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

mod doh;

pub use doh::{DohHttpResponse, DohJsonSource, DohTransport};

#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum DnsError {
    #[error("DNS operation was canceled")]
    Canceled,
    #[error("domain must not be blank")]
    InvalidDomain,
    #[error("candidate provider configuration is invalid")]
    InvalidConfiguration,
    #[error("DNS source failed: {0}")]
    Source(String),
    #[error("DNS source task failed")]
    TaskFailed,
    #[error("DoH endpoint must be an absolute HTTPS URL")]
    InvalidEndpoint,
    #[error("DoH response returned HTTP status {0}")]
    HttpStatus(u16),
    #[error("DoH response exceeded the size limit")]
    ResponseTooLarge,
    #[error("DoH response was invalid")]
    InvalidResponse,
    #[error("DoH DNS status was {0}")]
    DnsStatus(i32),
    #[error("DoH CNAME chain contains a loop")]
    CnameLoop,
    #[error("DoH CNAME chain exceeded five redirects")]
    CnameDepth,
}

#[async_trait]
pub trait DnsSource: Send + Sync {
    fn name(&self) -> &str;

    async fn resolve_ipv4(
        &self,
        domain: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Ipv4Addr>, DnsError>;
}

#[async_trait]
pub trait CandidateDiscovery: Send + Sync {
    async fn candidates(
        &self,
        domain: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Ipv4Addr>, DnsError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SourceFailure {
    TimedOut,
    Failed(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceOutcome {
    pub name: String,
    pub addresses: Vec<Ipv4Addr>,
    pub failure: Option<SourceFailure>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CandidateReport {
    pub candidates: Vec<Ipv4Addr>,
    pub sources: Vec<SourceOutcome>,
}

pub struct CandidateProvider {
    sources: Vec<Arc<dyn DnsSource>>,
    source_timeout: Duration,
    max_candidates: usize,
}

impl CandidateProvider {
    /// Creates the production system DNS, Ali `DoH`, and `DNSPod` `DoH` provider.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if an embedded `DoH` endpoint cannot be
    /// constructed.
    pub fn cloudfront_default() -> Result<Self, DnsError> {
        Self::new(
            vec![
                Arc::new(SystemDnsSource),
                Arc::new(DohJsonSource::new(
                    "阿里 DoH",
                    "https://dns.alidns.com/resolve",
                )?),
                Arc::new(DohJsonSource::new(
                    "DNSPod DoH",
                    "https://doh.pub/dns-query",
                )?),
            ],
            Duration::from_secs(3),
            24,
        )
    }

    /// Creates a bounded candidate provider.
    ///
    /// # Errors
    ///
    /// Returns [`DnsError::InvalidConfiguration`] when the timeout is zero or
    /// when `max_candidates` is zero.
    pub fn new(
        sources: Vec<Arc<dyn DnsSource>>,
        source_timeout: Duration,
        max_candidates: usize,
    ) -> Result<Self, DnsError> {
        if source_timeout.is_zero() || max_candidates == 0 {
            return Err(DnsError::InvalidConfiguration);
        }
        Ok(Self {
            sources,
            source_timeout,
            max_candidates,
        })
    }

    #[must_use]
    pub fn source_names(&self) -> Vec<&str> {
        self.sources.iter().map(|source| source.name()).collect()
    }

    /// Resolves all sources concurrently and performs a stable round-robin merge.
    ///
    /// # Errors
    ///
    /// Returns [`DnsError::InvalidDomain`] for blank domains and
    /// [`DnsError::Canceled`] when the caller cancellation token fires.
    pub async fn get_candidates(
        &self,
        domain: &str,
        cancel: &CancellationToken,
    ) -> Result<CandidateReport, DnsError> {
        if domain.trim().is_empty() {
            return Err(DnsError::InvalidDomain);
        }
        if cancel.is_cancelled() {
            return Err(DnsError::Canceled);
        }

        let mut tasks = JoinSet::new();
        for (index, source) in self.sources.iter().cloned().enumerate() {
            let domain = domain.to_owned();
            let caller_cancel = cancel.clone();
            let timeout = self.source_timeout;
            tasks.spawn(async move {
                let result = resolve_source(source, &domain, timeout, &caller_cancel).await;
                (index, result)
            });
        }

        let mut ordered = Vec::with_capacity(self.sources.len());
        ordered.resize_with(self.sources.len(), || None);
        while let Some(completed) = tasks.join_next().await {
            let (index, result) = completed.map_err(|_| DnsError::TaskFailed)?;
            match result {
                Ok(outcome) => ordered[index] = Some(outcome),
                Err(DnsError::Canceled) => {
                    tasks.abort_all();
                    return Err(DnsError::Canceled);
                }
                Err(error) => return Err(error),
            }
        }
        if cancel.is_cancelled() {
            return Err(DnsError::Canceled);
        }

        let sources = ordered
            .into_iter()
            .map(|outcome| outcome.ok_or(DnsError::TaskFailed))
            .collect::<Result<Vec<_>, _>>()?;
        let candidates = round_robin_candidates(&sources, self.max_candidates);
        Ok(CandidateReport {
            candidates,
            sources,
        })
    }
}

#[async_trait]
impl CandidateDiscovery for CandidateProvider {
    async fn candidates(
        &self,
        domain: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Ipv4Addr>, DnsError> {
        Ok(self.get_candidates(domain, cancel).await?.candidates)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemDnsSource;

#[async_trait]
impl DnsSource for SystemDnsSource {
    fn name(&self) -> &'static str {
        "系统 DNS"
    }

    async fn resolve_ipv4(
        &self,
        domain: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Ipv4Addr>, DnsError> {
        if domain.trim().is_empty() {
            return Err(DnsError::InvalidDomain);
        }
        let addresses = tokio::select! {
            () = cancel.cancelled() => return Err(DnsError::Canceled),
            result = tokio::net::lookup_host((domain, 0)) => result.map_err(|_| {
                DnsError::Source("system DNS resolution failed".to_owned())
            })?,
        };
        Ok(addresses
            .filter_map(|address| match address.ip() {
                std::net::IpAddr::V4(address) => Some(address),
                std::net::IpAddr::V6(_) => None,
            })
            .collect())
    }
}

async fn resolve_source(
    source: Arc<dyn DnsSource>,
    domain: &str,
    timeout: Duration,
    caller_cancel: &CancellationToken,
) -> Result<SourceOutcome, DnsError> {
    let source_cancel = caller_cancel.child_token();
    let source_name = source.name().to_owned();
    tokio::select! {
        () = caller_cancel.cancelled() => Err(DnsError::Canceled),
        timed = tokio::time::timeout(
            timeout,
            source.resolve_ipv4(domain, &source_cancel),
        ) => {
            match timed {
                Ok(Ok(addresses)) => Ok(SourceOutcome {
                    name: source_name,
                    addresses,
                    failure: None,
                }),
                Ok(Err(DnsError::Canceled)) if caller_cancel.is_cancelled() => {
                    Err(DnsError::Canceled)
                }
                Ok(Err(error)) => Ok(SourceOutcome {
                    name: source_name,
                    addresses: Vec::new(),
                    failure: Some(SourceFailure::Failed(error.to_string())),
                }),
                Err(_) => {
                    source_cancel.cancel();
                    Ok(SourceOutcome {
                        name: source_name,
                        addresses: Vec::new(),
                        failure: Some(SourceFailure::TimedOut),
                    })
                }
            }
        }
    }
}

fn round_robin_candidates(sources: &[SourceOutcome], limit: usize) -> Vec<Ipv4Addr> {
    let filtered = sources
        .iter()
        .map(|source| {
            source
                .addresses
                .iter()
                .copied()
                .filter(|address| is_public_ipv4(*address))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let mut indexes = vec![0; filtered.len()];
    let mut candidates = Vec::with_capacity(limit.min(filtered.len() * 4));
    let mut seen = HashSet::new();

    while candidates.len() < limit {
        let mut added_this_round = false;
        for (source_index, addresses) in filtered.iter().enumerate() {
            while indexes[source_index] < addresses.len() {
                let address = addresses[indexes[source_index]];
                indexes[source_index] += 1;
                if !seen.insert(address) {
                    continue;
                }
                candidates.push(address);
                added_this_round = true;
                break;
            }
            if candidates.len() == limit {
                break;
            }
        }
        if !added_this_round {
            break;
        }
    }
    candidates
}

#[must_use]
pub fn is_public_ipv4(address: Ipv4Addr) -> bool {
    let [first, second, third, _] = address.octets();
    if first == 0 || first == 10 || first == 127 {
        return false;
    }
    if first == 100 && (64..=127).contains(&second) {
        return false;
    }
    if first == 169 && second == 254 {
        return false;
    }
    if first == 172 && (16..=31).contains(&second) {
        return false;
    }
    if first == 192
        && (second == 168
            || (second == 0 && (third == 0 || third == 2))
            || (second == 88 && third == 99))
    {
        return false;
    }
    if first == 198 && (second == 18 || second == 19 || (second == 51 && third == 100)) {
        return false;
    }
    if first == 203 && second == 0 && third == 113 {
        return false;
    }
    first < 224
}
