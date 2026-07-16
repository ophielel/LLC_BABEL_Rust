use llc_babel_core::domain::{
    HostMapping, ManagedDomain, ManagedTarget, MappingError, normalize_mappings,
};
use std::net::{IpAddr, Ipv4Addr};

#[test]
fn managed_targets_expose_fixed_domains_in_canonical_order() {
    assert_eq!(ManagedTarget::Cloudflare.tag(), "CF");
    assert_eq!(
        ManagedTarget::Cloudflare.domains(),
        &[
            ManagedDomain::Download,
            ManagedDomain::DownloadCommon,
            ManagedDomain::DownloadFmod,
        ]
    );
    assert_eq!(ManagedTarget::CloudFront.tag(), "AMAZON");
    assert_eq!(
        ManagedTarget::CloudFront.domains(),
        &[ManagedDomain::Api, ManagedDomain::Notice]
    );
}

#[test]
fn mapping_parse_canonicalizes_domain_and_ip() {
    let mapping = HostMapping::parse(
        ManagedTarget::CloudFront,
        "  NOTICE.LIMBUSCOMPANYAPI.COM ",
        " 3.167.227.5 ",
    )
    .expect("valid mapping");

    assert_eq!(mapping.target(), ManagedTarget::CloudFront);
    assert_eq!(mapping.domain(), ManagedDomain::Notice);
    assert_eq!(mapping.domain_name(), "notice.limbuscompanyapi.com");
    assert_eq!(mapping.ip(), IpAddr::V4(Ipv4Addr::new(3, 167, 227, 5)));
}

#[test]
fn mapping_rejects_domain_outside_target() {
    let error = HostMapping::parse(
        ManagedTarget::CloudFront,
        "download.limbuscompanycdn.org",
        "18.65.25.42",
    )
    .expect_err("foreign domain must fail");

    assert_eq!(error, MappingError::DomainOutsideTarget);
}

#[test]
fn mapping_rejects_blank_and_invalid_ips() {
    for invalid in ["", "   ", "not-an-ip"] {
        let error = HostMapping::parse(
            ManagedTarget::CloudFront,
            "www.limbuscompanyapi.com",
            invalid,
        )
        .expect_err("invalid IP must fail");

        assert_eq!(error, MappingError::InvalidIp);
    }
}

#[test]
fn target_tag_parser_does_not_accept_forged_tags() {
    assert_eq!(
        ManagedTarget::from_tag("amazon"),
        Ok(ManagedTarget::CloudFront)
    );
    assert_eq!(
        ManagedTarget::from_tag("unknown"),
        Err(MappingError::UnknownTarget)
    );
}

#[test]
fn duplicate_mappings_use_last_value_and_canonical_domain_order() {
    let mappings = vec![
        HostMapping::parse(
            ManagedTarget::CloudFront,
            "notice.limbuscompanyapi.com",
            "3.167.227.4",
        )
        .unwrap(),
        HostMapping::parse(
            ManagedTarget::CloudFront,
            "www.limbuscompanyapi.com",
            "18.65.25.41",
        )
        .unwrap(),
        HostMapping::parse(
            ManagedTarget::CloudFront,
            "NOTICE.LIMBUSCOMPANYAPI.COM",
            "3.167.227.5",
        )
        .unwrap(),
        HostMapping::parse(
            ManagedTarget::CloudFront,
            "WWW.LIMBUSCOMPANYAPI.COM",
            "18.65.25.42",
        )
        .unwrap(),
    ];

    let normalized = normalize_mappings(&mappings);

    assert_eq!(normalized.len(), 2);
    assert_eq!(normalized[0].domain(), ManagedDomain::Api);
    assert_eq!(normalized[0].ip().to_string(), "18.65.25.42");
    assert_eq!(normalized[1].domain(), ManagedDomain::Notice);
    assert_eq!(normalized[1].ip().to_string(), "3.167.227.5");
}
