use async_trait::async_trait;
use llc_babel_core::probe::{
    Endpoint, EndpointProbe, ProbeError, ProbeFailure, ProbeHttpResponse, ProbeTransport,
    TransportFailure,
};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
enum Behavior {
    Response(ProbeHttpResponse),
    Failure(TransportFailure),
    Delayed(Duration, ProbeHttpResponse),
}

struct StubTransport {
    behavior: Behavior,
}

#[async_trait]
impl ProbeTransport for StubTransport {
    async fn send(
        &self,
        _endpoint: Endpoint,
        _ip: Ipv4Addr,
        cancel: &CancellationToken,
    ) -> Result<ProbeHttpResponse, TransportFailure> {
        match &self.behavior {
            Behavior::Response(response) => Ok(response.clone()),
            Behavior::Failure(failure) => Err(*failure),
            Behavior::Delayed(delay, response) => tokio::select! {
                () = cancel.cancelled() => Err(TransportFailure::Canceled),
                () = tokio::time::sleep(*delay) => Ok(response.clone()),
            },
        }
    }
}

fn response(status: u16, gateway_header: bool, body: &str) -> ProbeHttpResponse {
    ProbeHttpResponse {
        status,
        has_api_gateway_header: gateway_header,
        body: body.as_bytes().to_vec(),
        elapsed: Duration::from_millis(25),
    }
}

fn probe(behavior: Behavior, timeout: Duration) -> EndpointProbe {
    EndpointProbe::with_transport(Arc::new(StubTransport { behavior }), timeout).unwrap()
}

fn candidate() -> Ipv4Addr {
    Ipv4Addr::new(18, 65, 25, 42)
}

#[tokio::test]
async fn notice_requires_ok_status_and_both_business_markers() {
    let success = probe(
        Behavior::Response(response(
            200,
            false,
            r#"{"latestUpdateDate":"today","noticeDetailList":[]}"#,
        )),
        Duration::from_secs(1),
    )
    .probe(Endpoint::Notice, candidate(), &CancellationToken::new())
    .await
    .unwrap();
    assert!(success.success);
    assert_eq!(success.failure, ProbeFailure::None);
    assert_eq!(success.status, Some(200));

    for (status, body, expected) in [
        (
            503,
            "latestUpdateDate noticeDetailList",
            ProbeFailure::HttpStatus,
        ),
        (200, "latestUpdateDate", ProbeFailure::BusinessContent),
        (200, "noticeDetailList", ProbeFailure::BusinessContent),
    ] {
        let result = probe(
            Behavior::Response(response(status, false, body)),
            Duration::from_secs(1),
        )
        .probe(Endpoint::Notice, candidate(), &CancellationToken::new())
        .await
        .unwrap();
        assert!(!result.success);
        assert_eq!(result.failure, expected);
    }
}

#[tokio::test]
async fn api_accepts_statuses_200_through_499_only_with_gateway_header() {
    for status in [200, 404, 499] {
        let result = probe(
            Behavior::Response(response(status, true, "ignored")),
            Duration::from_secs(1),
        )
        .probe(Endpoint::Api, candidate(), &CancellationToken::new())
        .await
        .unwrap();
        assert!(result.success, "status {status}");
    }

    for (status, header, expected) in [
        (199, true, ProbeFailure::HttpStatus),
        (500, true, ProbeFailure::HttpStatus),
        (200, false, ProbeFailure::BusinessContent),
    ] {
        let result = probe(
            Behavior::Response(response(status, header, "ignored")),
            Duration::from_secs(1),
        )
        .probe(Endpoint::Api, candidate(), &CancellationToken::new())
        .await
        .unwrap();
        assert_eq!(result.failure, expected);
    }
}

#[tokio::test]
async fn notice_body_larger_than_32_kib_is_rejected() {
    let mut body = vec![b'x'; 32 * 1024 + 1];
    body[..16].copy_from_slice(b"latestUpdateDate");
    let result = probe(
        Behavior::Response(ProbeHttpResponse {
            status: 200,
            has_api_gateway_header: false,
            body,
            elapsed: Duration::from_millis(25),
        }),
        Duration::from_secs(1),
    )
    .probe(Endpoint::Notice, candidate(), &CancellationToken::new())
    .await
    .unwrap();

    assert_eq!(result.failure, ProbeFailure::BusinessContent);
}

#[tokio::test]
async fn typed_transport_failures_use_fixed_safe_summaries() {
    let cases = [
        (TransportFailure::Connection, ProbeFailure::Connection),
        (TransportFailure::Tls, ProbeFailure::Tls),
        (TransportFailure::Network, ProbeFailure::Network),
        (TransportFailure::Canceled, ProbeFailure::Canceled),
    ];
    for (transport_failure, expected) in cases {
        let result = probe(Behavior::Failure(transport_failure), Duration::from_secs(1))
            .probe(Endpoint::Api, candidate(), &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(result.failure, expected);
        assert!(!result.error_summary.as_deref().unwrap().contains("fixture"));
    }
}

#[tokio::test]
async fn internal_deadline_returns_timeout_result() {
    let result = probe(
        Behavior::Delayed(Duration::from_secs(10), response(200, true, "")),
        Duration::from_millis(20),
    )
    .probe(Endpoint::Api, candidate(), &CancellationToken::new())
    .await
    .unwrap();

    assert!(!result.success);
    assert_eq!(result.failure, ProbeFailure::Timeout);
}

#[tokio::test]
async fn caller_cancellation_is_propagated_not_converted_to_result() {
    let cancel = CancellationToken::new();
    cancel.cancel();

    let error = probe(
        Behavior::Delayed(Duration::from_secs(10), response(200, true, "")),
        Duration::from_secs(20),
    )
    .probe(Endpoint::Api, candidate(), &cancel)
    .await
    .unwrap_err();

    assert_eq!(error, ProbeError::Canceled);
}

#[test]
fn endpoints_are_fixed_https_business_domains() {
    assert_eq!(Endpoint::Api.label(), "www");
    assert_eq!(Endpoint::Api.domain(), "www.limbuscompanyapi.com");
    assert_eq!(Endpoint::Api.url(), "https://www.limbuscompanyapi.com/");
    assert_eq!(Endpoint::Notice.label(), "notice");
    assert_eq!(
        Endpoint::Notice.url(),
        "https://notice.limbuscompanyapi.com/"
    );
}
