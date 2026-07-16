use async_trait::async_trait;
use llc_babel_core::probe::{Endpoint, Probe, ProbeError, ProbeFailure, ProbeResult};
use llc_babel_core::selector::{EndpointSelector, SelectionStage, median};
use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct ScriptedProbe {
    scripts: Mutex<HashMap<Ipv4Addr, VecDeque<(bool, Duration)>>>,
    calls: Mutex<Vec<Ipv4Addr>>,
}

impl ScriptedProbe {
    fn new(scripts: impl IntoIterator<Item = (Ipv4Addr, Vec<(bool, u64)>)>) -> Self {
        Self {
            scripts: Mutex::new(
                scripts
                    .into_iter()
                    .map(|(ip, outcomes)| {
                        (
                            ip,
                            outcomes
                                .into_iter()
                                .map(|(success, millis)| (success, Duration::from_millis(millis)))
                                .collect(),
                        )
                    })
                    .collect(),
            ),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<Ipv4Addr> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Probe for ScriptedProbe {
    async fn probe(
        &self,
        endpoint: Endpoint,
        ip: Ipv4Addr,
        _cancel: &CancellationToken,
    ) -> Result<ProbeResult, ProbeError> {
        self.calls.lock().unwrap().push(ip);
        let (success, elapsed) = self
            .scripts
            .lock()
            .unwrap()
            .get_mut(&ip)
            .and_then(VecDeque::pop_front)
            .expect("scripted probe result");
        Ok(ProbeResult {
            endpoint,
            ip,
            success,
            elapsed,
            status: Some(200),
            failure: if success {
                ProbeFailure::None
            } else {
                ProbeFailure::Network
            },
            error_summary: None,
        })
    }
}

fn ip(last: u8) -> Ipv4Addr {
    Ipv4Addr::new(18, 65, 25, last)
}

#[tokio::test]
async fn qualification_probes_each_unique_candidate_once() {
    let probe = Arc::new(ScriptedProbe::new([
        (ip(1), vec![(true, 10), (true, 11), (true, 12), (true, 13)]),
        (ip(2), vec![(false, 20)]),
    ]));
    let selector = EndpointSelector::new(probe.clone(), 6, 5, 3).unwrap();

    let result = selector
        .select(
            Endpoint::Api,
            &[ip(1), ip(1), ip(2)],
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();

    assert_eq!(result.ip, ip(1));
    assert_eq!(probe.calls(), vec![ip(1), ip(2), ip(1), ip(1), ip(1)]);
}

#[tokio::test]
async fn only_fastest_five_receive_three_final_probes() {
    let scripts = (1..=6)
        .map(|last| {
            let qualification = u64::from(last) * 10;
            (
                ip(last),
                vec![
                    (true, qualification),
                    (true, qualification + 1),
                    (true, qualification + 2),
                    (true, qualification + 3),
                ],
            )
        })
        .collect::<Vec<_>>();
    let probe = Arc::new(ScriptedProbe::new(scripts));
    let selector = EndpointSelector::new(probe.clone(), 6, 5, 3).unwrap();

    selector
        .select(
            Endpoint::Api,
            &(1..=6).map(ip).collect::<Vec<_>>(),
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap();

    let calls = probe.calls();
    for finalist in 1..=5 {
        assert_eq!(
            calls
                .iter()
                .filter(|called| **called == ip(finalist))
                .count(),
            4
        );
    }
    assert_eq!(calls.iter().filter(|called| **called == ip(6)).count(), 1);
}

#[tokio::test]
async fn finalist_requires_at_least_two_successes() {
    let probe = Arc::new(ScriptedProbe::new([
        (
            ip(1),
            vec![(true, 10), (true, 10), (false, 11), (false, 12)],
        ),
        (ip(2), vec![(true, 20), (true, 20), (true, 21), (false, 22)]),
    ]));
    let selector = EndpointSelector::new(probe, 6, 5, 3).unwrap();

    let result = selector
        .select(
            Endpoint::Notice,
            &[ip(1), ip(2)],
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();

    assert_eq!(result.ip, ip(2));
    assert_eq!(result.success_count, 2);
}

#[tokio::test]
async fn ranks_by_median_then_worst_then_successes_then_ip() {
    let probe = Arc::new(ScriptedProbe::new([
        (ip(3), vec![(true, 1), (true, 10), (true, 20), (true, 30)]),
        (ip(2), vec![(true, 2), (true, 20), (true, 20), (false, 99)]),
        (ip(1), vec![(true, 3), (true, 20), (true, 20), (true, 20)]),
    ]));
    let selector = EndpointSelector::new(probe, 6, 5, 3).unwrap();

    let result = selector
        .select(
            Endpoint::Api,
            &[ip(3), ip(2), ip(1)],
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();

    assert_eq!(result.ip, ip(1));
    assert_eq!(result.median_latency, Duration::from_millis(20));
    assert_eq!(result.worst_latency, Duration::from_millis(20));
    assert_eq!(result.success_count, 3);
}

#[tokio::test]
async fn reports_qualification_and_final_progress() {
    let probe = Arc::new(ScriptedProbe::new([(
        ip(1),
        vec![(true, 10), (true, 10), (true, 11), (true, 12)],
    )]));
    let selector = EndpointSelector::new(probe, 6, 5, 3).unwrap();
    let (sender, mut receiver) = mpsc::unbounded_channel();

    selector
        .select(
            Endpoint::Api,
            &[ip(1)],
            Some(sender),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

    let mut progress = Vec::new();
    while let Ok(value) = receiver.try_recv() {
        progress.push(value);
    }
    assert_eq!(progress.len(), 4);
    assert_eq!(progress[0].stage, SelectionStage::Qualification);
    assert_eq!((progress[0].completed, progress[0].total), (1, 1));
    assert_eq!(progress[1].stage, SelectionStage::Finals);
    assert_eq!((progress[3].completed, progress[3].total), (3, 3));
}

#[test]
fn median_averages_even_values_without_float_rounding() {
    assert_eq!(
        median(&[Duration::from_nanos(10), Duration::from_nanos(11)]).unwrap(),
        Duration::from_nanos(10)
    );
    assert_eq!(
        median(&[
            Duration::from_nanos(1),
            Duration::from_nanos(7),
            Duration::from_nanos(9),
        ])
        .unwrap(),
        Duration::from_nanos(7)
    );
}
