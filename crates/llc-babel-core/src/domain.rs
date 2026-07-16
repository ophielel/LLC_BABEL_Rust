use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::net::IpAddr;

const CLOUDFLARE_DOMAINS: [ManagedDomain; 3] = [
    ManagedDomain::Download,
    ManagedDomain::DownloadCommon,
    ManagedDomain::DownloadFmod,
];
const CLOUDFRONT_DOMAINS: [ManagedDomain; 2] = [ManagedDomain::Api, ManagedDomain::Notice];

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ManagedTarget {
    Cloudflare,
    CloudFront,
}

impl ManagedTarget {
    pub const ALL: [Self; 2] = [Self::Cloudflare, Self::CloudFront];

    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Cloudflare => "CF",
            Self::CloudFront => "AMAZON",
        }
    }

    #[must_use]
    pub fn start_marker(self) -> String {
        format!("# START-OF-LLC-BABEL-{}", self.tag())
    }

    #[must_use]
    pub fn end_marker(self) -> String {
        format!("# END-OF-LLC-BABEL-{}", self.tag())
    }

    #[must_use]
    pub const fn domains(self) -> &'static [ManagedDomain] {
        match self {
            Self::Cloudflare => &CLOUDFLARE_DOMAINS,
            Self::CloudFront => &CLOUDFRONT_DOMAINS,
        }
    }

    /// Resolves the fixed target associated with an elevated-helper tag.
    ///
    /// # Errors
    ///
    /// Returns [`MappingError::UnknownTarget`] for every non-managed tag.
    pub fn from_tag(tag: &str) -> Result<Self, MappingError> {
        if tag.eq_ignore_ascii_case(Self::Cloudflare.tag()) {
            Ok(Self::Cloudflare)
        } else if tag.eq_ignore_ascii_case(Self::CloudFront.tag()) {
            Ok(Self::CloudFront)
        } else {
            Err(MappingError::UnknownTarget)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ManagedDomain {
    Download,
    DownloadCommon,
    DownloadFmod,
    Api,
    Notice,
}

impl ManagedDomain {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Download => "download.limbuscompanycdn.org",
            Self::DownloadCommon => "downloadcommon.limbuscompanycdn.org",
            Self::DownloadFmod => "downloadfmod.limbuscompanycdn.org",
            Self::Api => "www.limbuscompanyapi.com",
            Self::Notice => "notice.limbuscompanyapi.com",
        }
    }

    #[must_use]
    pub const fn target(self) -> ManagedTarget {
        match self {
            Self::Download | Self::DownloadCommon | Self::DownloadFmod => ManagedTarget::Cloudflare,
            Self::Api | Self::Notice => ManagedTarget::CloudFront,
        }
    }

    fn parse_for_target(target: ManagedTarget, value: &str) -> Option<Self> {
        target
            .domains()
            .iter()
            .copied()
            .find(|domain| domain.as_str().eq_ignore_ascii_case(value))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MappingError {
    UnknownTarget,
    DomainOutsideTarget,
    InvalidIp,
}

impl Display for MappingError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::UnknownTarget => "unknown managed hosts target",
            Self::DomainOutsideTarget => "domain is outside the managed target",
            Self::InvalidIp => "invalid IP address",
        };
        formatter.write_str(message)
    }
}

impl Error for MappingError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostMapping {
    target: ManagedTarget,
    domain: ManagedDomain,
    ip: IpAddr,
}

impl HostMapping {
    /// Parses and validates a mapping at the external-input boundary.
    ///
    /// # Errors
    ///
    /// Returns [`MappingError::DomainOutsideTarget`] when `domain` is not in
    /// the target allowlist, or [`MappingError::InvalidIp`] when `ip` is not a
    /// syntactically valid IP address.
    pub fn parse(target: ManagedTarget, domain: &str, ip: &str) -> Result<Self, MappingError> {
        let domain = ManagedDomain::parse_for_target(target, domain.trim())
            .ok_or(MappingError::DomainOutsideTarget)?;
        let ip = ip.trim().parse().map_err(|_| MappingError::InvalidIp)?;
        Ok(Self { target, domain, ip })
    }

    #[must_use]
    pub const fn target(&self) -> ManagedTarget {
        self.target
    }

    #[must_use]
    pub const fn domain(&self) -> ManagedDomain {
        self.domain
    }

    #[must_use]
    pub const fn domain_name(&self) -> &'static str {
        self.domain.as_str()
    }

    #[must_use]
    pub const fn ip(&self) -> IpAddr {
        self.ip
    }
}

#[must_use]
pub fn normalize_mappings(mappings: &[HostMapping]) -> Vec<HostMapping> {
    let mut normalized = Vec::with_capacity(mappings.len().min(5));
    for target in ManagedTarget::ALL {
        for domain in target.domains() {
            if let Some(mapping) = mappings
                .iter()
                .rev()
                .find(|mapping| mapping.domain == *domain)
            {
                normalized.push(mapping.clone());
            }
        }
    }
    normalized
}
