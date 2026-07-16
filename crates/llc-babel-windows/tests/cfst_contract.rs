use llc_babel_windows::cfst::{build_cloudflare_arguments, parse_first_result, parse_progress};
use std::ffi::OsStr;

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

#[test]
fn cloudflare_arguments_preserve_download_test_contract() {
    let arguments = build_cloudflare_arguments(
        "https://cf.xiu2.xyz/url",
        OsStr::new("D:\\app\\CFST\\result_cf.csv"),
    );
    let display = arguments
        .iter()
        .map(|value| value.to_string_lossy())
        .collect::<Vec<_>>();

    assert_eq!(
        display,
        vec![
            "-f",
            "ip.txt",
            "-url",
            "https://cf.xiu2.xyz/url",
            "-t",
            "2",
            "-dn",
            "25",
            "-dt",
            "5",
            "-p",
            "0",
            "-o",
            "D:\\app\\CFST\\result_cf.csv",
        ]
    );
}

#[test]
fn progress_parser_uses_last_progress_in_chunk() {
    let progress = parse_progress("warming 1 / 100 testing 27/100").unwrap();

    assert_eq!(progress.current, 27);
    assert_eq!(progress.total, 100);
    assert_close(progress.percent(), 27.0);
    assert_eq!(progress.message, "warming 1 / 100 testing 27/100");
}

#[test]
fn progress_parser_rejects_missing_or_zero_total() {
    assert!(parse_progress("no progress").is_none());
    assert!(parse_progress("1/0").is_none());
}

#[test]
fn parses_first_cfst_csv_result() {
    let csv = concat!(
        "IP 地址,已发送,已接收,丢包率,平均延迟,下载速度 (MB/s),地区码\r\n",
        "18.65.25.42,4,4,0.00,32.50,18.75,US\r\n",
        "18.65.25.43,4,4,0.00,35.00,17.00,US\r\n",
    );

    let result = parse_first_result(csv.as_bytes()).unwrap().unwrap();

    assert_eq!(result.ip, "18.65.25.42");
    assert_close(result.loss_rate, 0.0);
    assert_close(result.average_latency_ms, 32.5);
    assert_close(result.download_megabytes_per_second, 18.75);
}
