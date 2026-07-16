use async_trait::async_trait;
use llc_babel_core::dns::{
    CandidateProvider, DnsError, DnsSource, SourceFailure, SystemDnsSource, is_public_ipv4,
};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
enum Behavior {
    Immediate(Vec<Ipv4Addr>),
    Fails,
    Delayed(Duration, Vec<Ipv4Addr>),
    WaitForCancellation(Arc<Notify>),
}

struct FakeSource {
    name: &'static str,
    behavior: Behavior,
}

#[async_trait]
impl DnsSource for FakeSource {
    fn name(&self) -> &str {
        self.name
    }

    async fn resolve_ipv4(
        &self,
        _domain: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Ipv4Addr>, DnsError> {
        match &self.behavior {
            Behavior::Immediate(addresses) => Ok(addresses.clone()),
            Behavior::Fails => Err(DnsError::Source("fixture failure".into())),
            Behavior::Delayed(delay, addresses) => {
                tokio::select! {
                    () = cancel.cancelled() => Err(DnsError::Canceled),
                    () = tokio::time::sleep(*delay) => Ok(addresses.clone()),
                }
            }
            Behavior::WaitForCancellation(started) => {
                started.notify_one();
                cancel.cancelled().await;
                Err(DnsError::Canceled)
            }
        }
    }
}

fn source(name: &'static str, behavior: Behavior) -> Arc<dyn DnsSource> {
    Arc::new(FakeSource { name, behavior })
}

fn ip(value: &str) -> Ipv4Addr {
    value.parse().unwrap()
}

#[test]
fn production_dns_sources_have_stable_names() {
    let system = SystemDnsSource;
    assert_eq!(system.name(), "系统 DNS");

    let provider = CandidateProvider::cloudfront_default().unwrap();
    assert_eq!(
        provider.source_names(),
        vec!["系统 DNS", "阿里 DoH", "DNSPod DoH"]
    );
}

#[tokio::test]
async fn aggregates_sources_round_robin_and_deduplicates() {
    let provider = CandidateProvider::new(
        vec![
            source(
                "system",
                Behavior::Immediate(vec![ip("18.65.25.42"), ip("18.65.25.89")]),
            ),
            source(
                "alidns",
                Behavior::Immediate(vec![ip("3.167.227.5"), ip("18.65.25.42")]),
            ),
            source("dnspod", Behavior::Immediate(vec![ip("18.154.144.24")])),
        ],
        Duration::from_secs(1),
        24,
    )
    .unwrap();

    let report = provider
        .get_candidates("www.limbuscompanyapi.com", &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        report.candidates,
        vec![
            ip("18.65.25.42"),
            ip("3.167.227.5"),
            ip("18.154.144.24"),
            ip("18.65.25.89"),
        ]
    );
    assert_eq!(
        report
            .sources
            .iter()
            .map(|outcome| outcome.name.as_str())
            .collect::<Vec<_>>(),
        vec!["system", "alidns", "dnspod"]
    );
}

#[tokio::test]
async fn filters_non_public_addresses_before_round_robin_merge() {
    let provider = CandidateProvider::new(
        vec![
            source(
                "system",
                Behavior::Immediate(vec![ip("127.0.0.1"), ip("18.65.25.42")]),
            ),
            source(
                "alidns",
                Behavior::Immediate(vec![ip("10.0.0.1"), ip("3.167.227.5")]),
            ),
        ],
        Duration::from_secs(1),
        24,
    )
    .unwrap();

    let report = provider
        .get_candidates("notice.limbuscompanyapi.com", &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        report.candidates,
        vec![ip("18.65.25.42"), ip("3.167.227.5")]
    );
}

#[tokio::test]
async fn system_dns_failure_does_not_discard_successful_doh_candidates() {
    let provider = CandidateProvider::new(
        vec![
            source("system", Behavior::Fails),
            source("alidns", Behavior::Immediate(vec![ip("3.167.227.5")])),
            source("dnspod", Behavior::Immediate(Vec::new())),
        ],
        Duration::from_secs(1),
        24,
    )
    .unwrap();

    let report = provider
        .get_candidates("www.limbuscompanyapi.com", &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(report.candidates, vec![ip("3.167.227.5")]);
    assert!(matches!(
        report.sources[0].failure,
        Some(SourceFailure::Failed(_))
    ));
    assert_eq!(report.sources[1].failure, None);
    assert_eq!(report.sources[2].failure, None);
}

#[tokio::test]
async fn one_doh_failure_does_not_discard_two_successful_sources() {
    let provider = CandidateProvider::new(
        vec![
            source("system", Behavior::Immediate(vec![ip("18.65.25.42")])),
            source("alidns", Behavior::Fails),
            source("dnspod", Behavior::Immediate(vec![ip("18.154.144.24")])),
        ],
        Duration::from_secs(1),
        24,
    )
    .unwrap();

    let report = provider
        .get_candidates("www.limbuscompanyapi.com", &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        report.candidates,
        vec![ip("18.65.25.42"), ip("18.154.144.24")]
    );
    assert_eq!(report.sources[0].failure, None);
    assert!(matches!(
        report.sources[1].failure,
        Some(SourceFailure::Failed(_))
    ));
    assert_eq!(report.sources[2].failure, None);
}

#[tokio::test]
async fn two_source_failures_preserve_the_only_successful_source() {
    let provider = CandidateProvider::new(
        vec![
            source("system", Behavior::Fails),
            source("alidns", Behavior::Fails),
            source("dnspod", Behavior::Immediate(vec![ip("18.154.144.24")])),
        ],
        Duration::from_secs(1),
        24,
    )
    .unwrap();

    let report = provider
        .get_candidates("notice.limbuscompanyapi.com", &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(report.candidates, vec![ip("18.154.144.24")]);
    assert!(matches!(
        report.sources[0].failure,
        Some(SourceFailure::Failed(_))
    ));
    assert!(matches!(
        report.sources[1].failure,
        Some(SourceFailure::Failed(_))
    ));
    assert_eq!(report.sources[2].failure, None);
}

#[tokio::test]
async fn all_source_failures_produce_an_empty_report_for_fallback() {
    let provider = CandidateProvider::new(
        vec![
            source("system", Behavior::Fails),
            source("alidns", Behavior::Fails),
            source("dnspod", Behavior::Fails),
        ],
        Duration::from_secs(1),
        24,
    )
    .unwrap();

    let report = provider
        .get_candidates("notice.limbuscompanyapi.com", &CancellationToken::new())
        .await
        .unwrap();

    assert!(report.candidates.is_empty());
    assert!(
        report
            .sources
            .iter()
            .all(|source| matches!(source.failure, Some(SourceFailure::Failed(_))))
    );
}

#[test]
fn rejects_reserved_and_non_routable_ipv4_ranges() {
    for value in [
        "0.0.0.0",
        "10.0.0.1",
        "100.64.0.1",
        "127.0.0.1",
        "169.254.1.1",
        "172.16.0.1",
        "192.0.0.1",
        "192.0.2.1",
        "192.88.99.1",
        "192.168.1.1",
        "198.18.0.1",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.1",
        "255.255.255.255",
    ] {
        assert!(!is_public_ipv4(ip(value)), "{value}");
    }
    assert!(is_public_ipv4(ip("18.65.25.42")));
}

#[tokio::test]
async fn source_failure_and_timeout_do_not_discard_other_results() {
    let provider = CandidateProvider::new(
        vec![
            source("system", Behavior::Fails),
            source(
                "alidns",
                Behavior::Delayed(Duration::from_millis(100), vec![ip("3.167.227.5")]),
            ),
            source("dnspod", Behavior::Immediate(vec![ip("18.154.144.24")])),
        ],
        Duration::from_millis(20),
        24,
    )
    .unwrap();

    let report = provider
        .get_candidates("www.limbuscompanyapi.com", &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(report.candidates, vec![ip("18.154.144.24")]);
    assert!(matches!(
        report.sources[0].failure,
        Some(SourceFailure::Failed(_))
    ));
    assert_eq!(report.sources[1].failure, Some(SourceFailure::TimedOut));
    assert_eq!(report.sources[2].failure, None);
}

#[tokio::test]
async fn caller_cancellation_propagates() {
    let started = Arc::new(Notify::new());
    let provider = CandidateProvider::new(
        vec![source(
            "system",
            Behavior::WaitForCancellation(started.clone()),
        )],
        Duration::from_secs(60),
        24,
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let collection_cancel = cancel.clone();
    let collection = tokio::spawn(async move {
        provider
            .get_candidates("www.limbuscompanyapi.com", &collection_cancel)
            .await
    });

    started.notified().await;
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(1), collection)
        .await
        .expect("cancellation should stop collection promptly")
        .expect("candidate collection task should not panic")
        .unwrap_err();

    assert_eq!(error, DnsError::Canceled);
}

#[tokio::test]
async fn stops_at_configured_candidate_limit() {
    let provider = CandidateProvider::new(
        vec![source(
            "system",
            Behavior::Immediate(
                (1..=20)
                    .map(|last| Ipv4Addr::new(18, 65, 25, last))
                    .collect(),
            ),
        )],
        Duration::from_secs(1),
        5,
    )
    .unwrap();

    let report = provider
        .get_candidates("www.limbuscompanyapi.com", &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(report.candidates.len(), 5);
    assert_eq!(report.candidates[0], ip("18.65.25.1"));
    assert_eq!(report.candidates[4], ip("18.65.25.5"));
}
