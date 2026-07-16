use async_trait::async_trait;
use llc_babel_core::dns::{DnsError, DnsSource, DohHttpResponse, DohJsonSource, DohTransport};
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

struct StubTransport {
    responses: Mutex<VecDeque<Result<DohHttpResponse, DnsError>>>,
    requests: Mutex<Vec<String>>,
}

impl StubTransport {
    fn new(responses: Vec<Result<DohHttpResponse, DnsError>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl DohTransport for StubTransport {
    async fn get(
        &self,
        url: &str,
        _cancel: &CancellationToken,
    ) -> Result<DohHttpResponse, DnsError> {
        self.requests.lock().unwrap().push(url.to_owned());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("stub response")
    }
}

// The stub queue intentionally stores both transport successes and failures.
#[allow(clippy::unnecessary_wraps)]
fn response(status: u16, body: &str) -> Result<DohHttpResponse, DnsError> {
    Ok(DohHttpResponse {
        status,
        body: body.as_bytes().to_vec(),
    })
}

fn source(transport: Arc<StubTransport>) -> Result<DohJsonSource, DnsError> {
    DohJsonSource::with_transport("test DoH", "https://dns.example/resolve", transport)
}

#[tokio::test]
async fn returns_direct_a_records_for_queried_name() {
    let transport = Arc::new(StubTransport::new(vec![response(
        200,
        r#"{"Status":0,"Answer":[{"name":"www.example.","type":1,"data":"18.65.25.42"}]}"#,
    )]));
    let source = source(transport.clone()).unwrap();

    let addresses = source
        .resolve_ipv4("www.example", &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(addresses, vec!["18.65.25.42".parse::<Ipv4Addr>().unwrap()]);
    assert!(transport.requests()[0].contains("name=www.example&type=A"));
}

#[tokio::test]
async fn follows_only_cname_chain_reachable_from_queried_name() {
    let transport = Arc::new(StubTransport::new(vec![response(
        200,
        r#"{
            "Status":0,
            "Answer":[
                {"name":"unrelated.example.","type":1,"data":"1.1.1.1"},
                {"name":"www.example.","type":5,"data":"edge.example."},
                {"name":"other.example.","type":5,"data":"attacker.example."},
                {"name":"edge.example.","type":1,"data":"18.65.25.42"}
            ]
        }"#,
    )]));
    let source = source(transport).unwrap();

    let addresses = source
        .resolve_ipv4("www.example", &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(addresses, vec!["18.65.25.42".parse::<Ipv4Addr>().unwrap()]);
}

#[tokio::test]
async fn follows_cname_only_response_with_a_second_query() {
    let transport = Arc::new(StubTransport::new(vec![
        response(
            200,
            r#"{"Status":0,"Answer":[{"name":"www.example.","type":5,"data":"edge.example."}]}"#,
        ),
        response(
            200,
            r#"{"Status":0,"Answer":[{"name":"edge.example.","type":1,"data":"3.167.227.5"}]}"#,
        ),
    ]));
    let source = source(transport.clone()).unwrap();

    let addresses = source
        .resolve_ipv4("www.example", &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(addresses, vec!["3.167.227.5".parse::<Ipv4Addr>().unwrap()]);
    assert!(transport.requests()[1].contains("name=edge.example&type=A"));
}

#[tokio::test]
async fn rejects_cname_loops_and_chains_deeper_than_five() {
    let loop_transport = Arc::new(StubTransport::new(vec![response(
        200,
        r#"{
            "Status":0,
            "Answer":[
                {"name":"www.example.","type":5,"data":"edge.example."},
                {"name":"edge.example.","type":5,"data":"www.example."}
            ]
        }"#,
    )]));
    let error = source(loop_transport)
        .unwrap()
        .resolve_ipv4("www.example", &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error, DnsError::CnameLoop);

    let deep_transport = Arc::new(StubTransport::new(vec![response(
        200,
        r#"{
            "Status":0,
            "Answer":[
                {"name":"0.example.","type":5,"data":"1.example."},
                {"name":"1.example.","type":5,"data":"2.example."},
                {"name":"2.example.","type":5,"data":"3.example."},
                {"name":"3.example.","type":5,"data":"4.example."},
                {"name":"4.example.","type":5,"data":"5.example."},
                {"name":"5.example.","type":5,"data":"6.example."}
            ]
        }"#,
    )]));
    let error = source(deep_transport)
        .unwrap()
        .resolve_ipv4("0.example", &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error, DnsError::CnameDepth);
}

#[tokio::test]
async fn rejects_dns_status_http_status_and_oversized_body() {
    let dns_error = Arc::new(StubTransport::new(vec![response(200, r#"{"Status":3}"#)]));
    assert_eq!(
        source(dns_error)
            .unwrap()
            .resolve_ipv4("www.example", &CancellationToken::new())
            .await
            .unwrap_err(),
        DnsError::DnsStatus(3)
    );

    let http_error = Arc::new(StubTransport::new(vec![response(503, "unavailable")]));
    assert_eq!(
        source(http_error)
            .unwrap()
            .resolve_ipv4("www.example", &CancellationToken::new())
            .await
            .unwrap_err(),
        DnsError::HttpStatus(503)
    );

    let oversized = Arc::new(StubTransport::new(vec![Ok(DohHttpResponse {
        status: 200,
        body: vec![b' '; 65_537],
    })]));
    assert_eq!(
        source(oversized)
            .unwrap()
            .resolve_ipv4("www.example", &CancellationToken::new())
            .await
            .unwrap_err(),
        DnsError::ResponseTooLarge
    );
}

#[test]
fn constructor_requires_nonblank_name_and_https_absolute_endpoint() {
    let transport = Arc::new(StubTransport::new(vec![]));
    assert_eq!(
        DohJsonSource::with_transport("", "https://dns.example/resolve", transport.clone())
            .unwrap_err(),
        DnsError::InvalidConfiguration
    );
    assert_eq!(
        DohJsonSource::with_transport("test", "http://dns.example/resolve", transport.clone())
            .unwrap_err(),
        DnsError::InvalidEndpoint
    );
    assert_eq!(
        DohJsonSource::with_transport("test", "/relative", transport).unwrap_err(),
        DnsError::InvalidEndpoint
    );
}
