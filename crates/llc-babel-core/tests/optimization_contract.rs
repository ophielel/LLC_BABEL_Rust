use async_trait::async_trait;
use llc_babel_core::dns::{CandidateDiscovery, DnsError};
use llc_babel_core::optimization::{OptimizationError, OptimizationService};
use llc_babel_core::probe::Endpoint;
use llc_babel_core::selector::{EndpointSelection, SelectionError, SelectionResult};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct FakeDiscovery {
    candidates: HashMap<String, Result<Vec<Ipv4Addr>, DnsError>>,
}

#[async_trait]
impl CandidateDiscovery for FakeDiscovery {
    async fn candidates(
        &self,
        domain: &str,
        _cancel: &CancellationToken,
    ) -> Result<Vec<Ipv4Addr>, DnsError> {
        self.candidates
            .get(domain)
            .cloned()
            .expect("configured domain")
    }
}

struct FakeSelection {
    results: HashMap<Endpoint, Result<Option<SelectionResult>, SelectionError>>,
    delays: HashMap<Endpoint, Duration>,
    observed_candidates: Mutex<HashMap<Endpoint, Vec<Ipv4Addr>>>,
}

#[async_trait]
impl EndpointSelection for FakeSelection {
    async fn select_endpoint(
        &self,
        endpoint: Endpoint,
        candidates: &[Ipv4Addr],
        _progress: Option<mpsc::UnboundedSender<llc_babel_core::selector::SelectionProgress>>,
        cancel: &CancellationToken,
    ) -> Result<Option<SelectionResult>, SelectionError> {
        self.observed_candidates
            .lock()
            .unwrap()
            .insert(endpoint, candidates.to_vec());
        let delay = self.delays.get(&endpoint).copied().unwrap_or_default();
        tokio::select! {
            () = cancel.cancelled() => Err(SelectionError::Canceled),
            () = tokio::time::sleep(delay) => self.results
                .get(&endpoint)
                .copied()
                .expect("configured endpoint"),
        }
    }
}

fn ip(last: u8) -> Ipv4Addr {
    Ipv4Addr::new(18, 65, 25, last)
}

fn selection(endpoint: Endpoint, address: Ipv4Addr, millis: u64) -> SelectionResult {
    SelectionResult {
        endpoint,
        ip: address,
        median_latency: Duration::from_millis(millis),
        worst_latency: Duration::from_millis(millis + 5),
        success_count: 3,
    }
}

#[test]
fn production_service_composition_is_valid() {
    OptimizationService::cloudfront_default().expect("valid embedded production configuration");
}

#[tokio::test]
async fn uses_per_domain_candidates_and_returns_independent_results() {
    let discovery = Arc::new(FakeDiscovery {
        candidates: HashMap::from([
            (Endpoint::Api.domain().to_owned(), Ok(vec![ip(1)])),
            (Endpoint::Notice.domain().to_owned(), Ok(vec![ip(2)])),
        ]),
    });
    let selector = Arc::new(FakeSelection {
        results: HashMap::from([
            (Endpoint::Api, Ok(Some(selection(Endpoint::Api, ip(1), 10)))),
            (
                Endpoint::Notice,
                Ok(Some(selection(Endpoint::Notice, ip(2), 20))),
            ),
        ]),
        delays: HashMap::new(),
        observed_candidates: Mutex::new(HashMap::new()),
    });
    let service =
        OptimizationService::new(discovery, selector.clone(), Duration::from_secs(1)).unwrap();

    let result = service
        .optimize(None, &CancellationToken::new())
        .await
        .unwrap();

    assert!(!result.timed_out);
    assert_eq!(result.selections[&Endpoint::Api].ip, ip(1));
    assert_eq!(result.selections[&Endpoint::Notice].ip, ip(2));
    let observed = selector.observed_candidates.lock().unwrap();
    assert_eq!(observed[&Endpoint::Api], vec![ip(1)]);
    assert_eq!(observed[&Endpoint::Notice], vec![ip(2)]);
}

#[tokio::test]
async fn one_endpoint_failure_does_not_discard_other_result() {
    let discovery = Arc::new(FakeDiscovery {
        candidates: HashMap::from([
            (Endpoint::Api.domain().to_owned(), Ok(vec![ip(1)])),
            (
                Endpoint::Notice.domain().to_owned(),
                Err(DnsError::Source("fixture".into())),
            ),
        ]),
    });
    let selector = Arc::new(FakeSelection {
        results: HashMap::from([(Endpoint::Api, Ok(Some(selection(Endpoint::Api, ip(1), 10))))]),
        delays: HashMap::new(),
        observed_candidates: Mutex::new(HashMap::new()),
    });
    let service = OptimizationService::new(discovery, selector, Duration::from_secs(1)).unwrap();

    let result = service
        .optimize(None, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(result.selections.len(), 1);
    assert!(result.selections.contains_key(&Endpoint::Api));
    assert!(!result.selections.contains_key(&Endpoint::Notice));
}

#[tokio::test]
async fn overall_timeout_keeps_only_results_completed_before_deadline() {
    let discovery = Arc::new(FakeDiscovery {
        candidates: HashMap::from([
            (Endpoint::Api.domain().to_owned(), Ok(vec![ip(1)])),
            (Endpoint::Notice.domain().to_owned(), Ok(vec![ip(2)])),
        ]),
    });
    let selector = Arc::new(FakeSelection {
        results: HashMap::from([
            (Endpoint::Api, Ok(Some(selection(Endpoint::Api, ip(1), 10)))),
            (
                Endpoint::Notice,
                Ok(Some(selection(Endpoint::Notice, ip(2), 20))),
            ),
        ]),
        delays: HashMap::from([
            (Endpoint::Api, Duration::from_millis(1)),
            (Endpoint::Notice, Duration::from_secs(30)),
        ]),
        observed_candidates: Mutex::new(HashMap::new()),
    });
    let service = OptimizationService::new(discovery, selector, Duration::from_millis(30)).unwrap();

    let result = service
        .optimize(None, &CancellationToken::new())
        .await
        .unwrap();

    assert!(result.timed_out);
    assert_eq!(result.selections.len(), 1);
    assert!(result.selections.contains_key(&Endpoint::Api));
}

#[tokio::test]
async fn caller_cancellation_is_propagated() {
    let discovery = Arc::new(FakeDiscovery {
        candidates: HashMap::from([
            (Endpoint::Api.domain().to_owned(), Ok(vec![ip(1)])),
            (Endpoint::Notice.domain().to_owned(), Ok(vec![ip(2)])),
        ]),
    });
    let selector = Arc::new(FakeSelection {
        results: HashMap::new(),
        delays: HashMap::from([
            (Endpoint::Api, Duration::from_secs(30)),
            (Endpoint::Notice, Duration::from_secs(30)),
        ]),
        observed_candidates: Mutex::new(HashMap::new()),
    });
    let service = OptimizationService::new(discovery, selector, Duration::from_secs(60)).unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();

    let error = service.optimize(None, &cancel).await.unwrap_err();

    assert_eq!(error, OptimizationError::Canceled);
}
