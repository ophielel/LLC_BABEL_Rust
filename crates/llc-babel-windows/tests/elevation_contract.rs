use llc_babel_core::domain::{HostMapping, ManagedTarget};
use llc_babel_windows::elevation::{
    HostsOperation, create_request_json, is_helper_invocation, validate_request_json,
};

fn mapping() -> HostMapping {
    HostMapping::parse(
        ManagedTarget::CloudFront,
        "notice.limbuscompanyapi.com",
        "18.65.25.42",
    )
    .unwrap()
}

#[test]
fn signed_update_round_trips_to_validated_mappings() {
    let json = create_request_json(HostsOperation::Update, &[mapping()]).unwrap();
    let request = validate_request_json(json.as_bytes()).unwrap();

    assert_eq!(request.operation, HostsOperation::Update);
    assert_eq!(request.mappings, vec![mapping()]);
}

#[test]
fn changed_payload_is_rejected_by_digest_check() {
    let json = create_request_json(HostsOperation::Update, &[mapping()]).unwrap();
    let changed = json.replace("18.65.25.42", "18.65.25.43");

    assert!(validate_request_json(changed.as_bytes()).is_err());
}

#[test]
fn unknown_domain_is_rejected_even_with_recomputed_envelope_unavailable() {
    let json = create_request_json(HostsOperation::Update, &[mapping()]).unwrap();
    let changed = json.replace(
        "notice.limbuscompanyapi.com",
        "attacker.invalid.example.com",
    );

    assert!(validate_request_json(changed.as_bytes()).is_err());
}

#[test]
fn oversized_request_is_rejected_before_json_parsing() {
    let bytes = vec![b' '; 65_537];
    assert!(validate_request_json(&bytes).is_err());
}

#[test]
fn helper_invocation_requires_exact_command_shape() {
    assert!(is_helper_invocation(&[
        "--llc-babel-write-hosts".to_owned(),
        "request.json".to_owned(),
    ]));
    assert!(!is_helper_invocation(&[
        "--llc-babel-write-hosts".to_owned()
    ]));
    assert!(!is_helper_invocation(&[
        "--different".to_owned(),
        "request.json".to_owned(),
    ]));
}

#[test]
fn private_or_ipv6_mappings_never_cross_the_elevation_boundary() {
    let private = HostMapping::parse(
        ManagedTarget::Cloudflare,
        "download.limbuscompanycdn.org",
        "127.0.0.1",
    )
    .unwrap();
    let ipv6 = HostMapping::parse(
        ManagedTarget::Cloudflare,
        "download.limbuscompanycdn.org",
        "2606:4700:4700::1111",
    )
    .unwrap();

    assert!(create_request_json(HostsOperation::Update, &[private]).is_err());
    assert!(create_request_json(HostsOperation::Update, &[ipv6]).is_err());
}
