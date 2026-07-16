use llc_babel_core::optimization::OptimizationService;
use llc_babel_core::probe::Endpoint;
use tokio_util::sync::CancellationToken;

#[tokio::test]
#[ignore = "requires live DNS, DoH, TLS, and Limbus Company endpoints"]
async fn selects_a_validated_ip_for_each_cloudfront_domain() {
    let service = OptimizationService::cloudfront_default().unwrap();

    let result = service
        .optimize(None, &CancellationToken::new())
        .await
        .unwrap();

    assert!(!result.timed_out, "live optimization timed out");
    for endpoint in Endpoint::ALL {
        let selection = result
            .selections
            .get(&endpoint)
            .unwrap_or_else(|| panic!("no live result for {}", endpoint.domain()));
        println!(
            "{}: {} ({:.0} ms)",
            endpoint.domain(),
            selection.ip,
            selection.median_latency.as_secs_f64() * 1000.0
        );
    }
}
