use llc_babel_core::domain::{HostMapping, ManagedTarget};
use llc_babel_windows::atomic_hosts::AtomicHostsWriter;
use std::fs;

fn mapping(target: ManagedTarget, domain: &str, ip: &str) -> HostMapping {
    HostMapping::parse(target, domain, ip).unwrap()
}

#[test]
fn empty_update_does_not_create_a_missing_hosts_file() {
    let directory = tempfile::tempdir().unwrap();
    let hosts = directory.path().join("hosts");
    let outcome = AtomicHostsWriter::new(&hosts).update(&[]).unwrap();

    assert!(!outcome.changed);
    assert!(!hosts.exists());
}

#[test]
fn creates_a_missing_hosts_file_without_a_backup() {
    let directory = tempfile::tempdir().unwrap();
    let hosts = directory.path().join("hosts");
    let writer = AtomicHostsWriter::new(&hosts);
    let outcome = writer
        .update(&[mapping(
            ManagedTarget::Cloudflare,
            "download.limbuscompanycdn.org",
            "1.1.1.1",
        )])
        .unwrap();

    assert!(outcome.changed);
    assert!(outcome.backup_path.is_none());
    assert!(
        fs::read_to_string(&hosts)
            .unwrap()
            .contains("1.1.1.1\tdownload.limbuscompanycdn.org")
    );
    assert!(!writer.backup_path().exists());
}

#[test]
fn atomically_replaces_existing_hosts_and_keeps_exact_backup() {
    let directory = tempfile::tempdir().unwrap();
    let hosts = directory.path().join("hosts");
    let original = b"127.0.0.1 localhost\r\n";
    fs::write(&hosts, original).unwrap();
    let writer = AtomicHostsWriter::new(&hosts);

    let outcome = writer
        .update(&[mapping(
            ManagedTarget::CloudFront,
            "notice.limbuscompanyapi.com",
            "18.65.25.42",
        )])
        .unwrap();

    assert!(outcome.changed);
    assert_eq!(outcome.backup_path.as_deref(), Some(writer.backup_path()));
    assert_eq!(fs::read(writer.backup_path()).unwrap(), original);
    let updated = fs::read_to_string(hosts).unwrap();
    assert!(updated.starts_with("127.0.0.1 localhost\r\n"));
    assert!(updated.contains("18.65.25.42\tnotice.limbuscompanyapi.com"));
}

#[test]
fn empty_update_removes_existing_managed_blocks() {
    let directory = tempfile::tempdir().unwrap();
    let hosts = directory.path().join("hosts");
    fs::write(
        &hosts,
        concat!(
            "127.0.0.1 localhost\r\n",
            "# START-OF-LLC-BABEL-CF\r\n",
            "1.1.1.1\tdownload.limbuscompanycdn.org\r\n",
            "# END-OF-LLC-BABEL-CF\r\n",
        ),
    )
    .unwrap();

    let outcome = AtomicHostsWriter::new(&hosts).update(&[]).unwrap();

    assert!(outcome.changed);
    assert_eq!(
        fs::read_to_string(hosts).unwrap(),
        "127.0.0.1 localhost\r\n"
    );
}

#[test]
fn restore_uses_backup_without_consuming_it() {
    let directory = tempfile::tempdir().unwrap();
    let hosts = directory.path().join("hosts");
    let writer = AtomicHostsWriter::new(&hosts);
    fs::write(&hosts, b"changed").unwrap();
    fs::write(writer.backup_path(), b"original").unwrap();

    writer.restore_backup().unwrap();

    assert_eq!(fs::read(&hosts).unwrap(), b"original");
    assert_eq!(fs::read(writer.backup_path()).unwrap(), b"original");
}
