use llc_babel_core::domain::{HostMapping, ManagedTarget};
use llc_babel_core::hosts_document::HostsDocument;

fn mapping(target: ManagedTarget, domain: &str, ip: &str) -> HostMapping {
    HostMapping::parse(target, domain, ip).expect("valid test mapping")
}

#[test]
fn writes_independent_cloudfront_domain_ips() {
    let mut document = HostsDocument::empty();
    let changed = document.rewrite_managed_blocks(&[
        mapping(
            ManagedTarget::CloudFront,
            "www.limbuscompanyapi.com",
            "18.65.25.42",
        ),
        mapping(
            ManagedTarget::CloudFront,
            "notice.limbuscompanyapi.com",
            "3.167.227.5",
        ),
    ]);

    let text = String::from_utf8(document.to_bytes()).unwrap();
    assert!(changed);
    assert!(text.contains("18.65.25.42\twww.limbuscompanyapi.com"));
    assert!(text.contains("3.167.227.5\tnotice.limbuscompanyapi.com"));
}

#[test]
fn omitted_domain_is_removed_from_managed_block() {
    let original = concat!(
        "127.0.0.1 localhost\r\n",
        "# START-OF-LLC-BABEL-AMAZON\r\n",
        "2.2.2.2\twww.limbuscompanyapi.com\r\n",
        "2.2.2.2\tnotice.limbuscompanyapi.com\r\n",
        "# END-OF-LLC-BABEL-AMAZON\r\n",
    );
    let mut document = HostsDocument::from_bytes(original.as_bytes()).unwrap();

    let changed = document.rewrite_managed_blocks(&[mapping(
        ManagedTarget::CloudFront,
        "www.limbuscompanyapi.com",
        "18.65.25.42",
    )]);

    let text = String::from_utf8(document.to_bytes()).unwrap();
    assert!(changed);
    assert!(text.contains("18.65.25.42\twww.limbuscompanyapi.com"));
    assert!(!text.contains("notice.limbuscompanyapi.com"));
}

#[test]
fn empty_mappings_remove_managed_blocks_and_preserve_neighbors() {
    let original = concat!(
        "127.0.0.1 localhost\r\n",
        "# START-OF-LLC-BABEL-AMAZON\r\n",
        "2.2.2.2\twww.limbuscompanyapi.com\r\n",
        "# END-OF-LLC-BABEL-AMAZON\r\n",
        "192.0.2.10 unmanaged.example",
    );
    let mut document = HostsDocument::from_bytes(original.as_bytes()).unwrap();

    let changed = document.rewrite_managed_blocks(&[]);
    let text = String::from_utf8(document.to_bytes()).unwrap();

    assert!(changed);
    assert_eq!(text, "127.0.0.1 localhost\r\n192.0.2.10 unmanaged.example");
}

#[test]
fn empty_mappings_without_managed_blocks_are_an_exact_noop() {
    let original = b"\xEF\xBB\xBF127.0.0.1 localhost\r\n# unmanaged comment\r\n";
    let mut document = HostsDocument::from_bytes(original).unwrap();

    let changed = document.rewrite_managed_blocks(&[]);

    assert!(!changed);
    assert_eq!(document.to_bytes(), original);
}

#[test]
fn unmanaged_text_order_spacing_and_newlines_are_preserved() {
    let original = concat!(
        "# header with spacing  \r\n",
        "127.0.0.1 localhost\r\n",
        "# START-OF-LLC-BABEL-AMAZON\r\n",
        "2.2.2.2\twww.limbuscompanyapi.com\r\n",
        "2.2.2.2\tnotice.limbuscompanyapi.com\r\n",
        "# END-OF-LLC-BABEL-AMAZON\r\n",
        "\r\n",
        "# middle comment\r\n",
        "192.0.2.10 unmanaged.example\r\n",
    );
    let expected = concat!(
        "# header with spacing  \r\n",
        "127.0.0.1 localhost\r\n",
        "# START-OF-LLC-BABEL-AMAZON\r\n",
        "3.167.227.5\tnotice.limbuscompanyapi.com\r\n",
        "# END-OF-LLC-BABEL-AMAZON\r\n",
        "\r\n",
        "# middle comment\r\n",
        "192.0.2.10 unmanaged.example\r\n",
    );
    let mut document = HostsDocument::from_bytes(original.as_bytes()).unwrap();

    let changed = document.rewrite_managed_blocks(&[mapping(
        ManagedTarget::CloudFront,
        "notice.limbuscompanyapi.com",
        "3.167.227.5",
    )]);

    assert!(changed);
    assert_eq!(document.to_bytes(), expected.as_bytes());
}

#[test]
fn existing_utf8_bom_is_preserved_after_update() {
    let original = b"\xEF\xBB\xBF# original\r\n127.0.0.1 localhost\r\n";
    let mut document = HostsDocument::from_bytes(original).unwrap();

    let changed = document.rewrite_managed_blocks(&[mapping(
        ManagedTarget::CloudFront,
        "www.limbuscompanyapi.com",
        "18.65.25.42",
    )]);

    let bytes = document.to_bytes();
    assert!(changed);
    assert!(bytes.starts_with(b"\xEF\xBB\xBF"));
    assert!(
        String::from_utf8(bytes[3..].to_vec())
            .unwrap()
            .contains("18.65.25.42\twww.limbuscompanyapi.com")
    );
}

#[test]
fn missing_end_marker_is_cleaned_to_end_of_file() {
    let original = concat!(
        "127.0.0.1 localhost\n",
        "# START-OF-LLC-BABEL-AMAZON\n",
        "2.2.2.2\twww.limbuscompanyapi.com\n",
        "stale trailing content",
    );
    let mut document = HostsDocument::from_bytes(original.as_bytes()).unwrap();

    let changed = document.rewrite_managed_blocks(&[]);

    assert!(changed);
    assert_eq!(document.to_bytes(), b"127.0.0.1 localhost\n");
}

#[test]
fn utf16_and_utf32_byte_order_marks_survive_updates() {
    for encoding in [
        TestEncoding::Utf16Le,
        TestEncoding::Utf16Be,
        TestEncoding::Utf32Le,
        TestEncoding::Utf32Be,
    ] {
        let original = encoding.encode("# original\r\n127.0.0.1 localhost\r\n");
        let mut document = HostsDocument::from_bytes(&original).unwrap();

        let changed = document.rewrite_managed_blocks(&[mapping(
            ManagedTarget::CloudFront,
            "www.limbuscompanyapi.com",
            "18.65.25.42",
        )]);
        let bytes = document.to_bytes();

        assert!(changed, "{encoding:?}");
        assert!(bytes.starts_with(encoding.bom()), "{encoding:?}");
        assert!(
            encoding
                .decode(&bytes[encoding.bom().len()..])
                .contains("18.65.25.42\twww.limbuscompanyapi.com"),
            "{encoding:?}"
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum TestEncoding {
    Utf16Le,
    Utf16Be,
    Utf32Le,
    Utf32Be,
}

impl TestEncoding {
    const fn bom(self) -> &'static [u8] {
        match self {
            Self::Utf16Le => b"\xFF\xFE",
            Self::Utf16Be => b"\xFE\xFF",
            Self::Utf32Le => b"\xFF\xFE\x00\x00",
            Self::Utf32Be => b"\x00\x00\xFE\xFF",
        }
    }

    fn encode(self, text: &str) -> Vec<u8> {
        let mut bytes = self.bom().to_vec();
        match self {
            Self::Utf16Le | Self::Utf16Be => {
                for unit in text.encode_utf16() {
                    let encoded = match self {
                        Self::Utf16Le => unit.to_le_bytes(),
                        _ => unit.to_be_bytes(),
                    };
                    bytes.extend_from_slice(&encoded);
                }
            }
            Self::Utf32Le | Self::Utf32Be => {
                for character in text.chars() {
                    let unit = u32::from(character);
                    let encoded = match self {
                        Self::Utf32Le => unit.to_le_bytes(),
                        _ => unit.to_be_bytes(),
                    };
                    bytes.extend_from_slice(&encoded);
                }
            }
        }
        bytes
    }

    fn decode(self, bytes: &[u8]) -> String {
        match self {
            Self::Utf16Le | Self::Utf16Be => {
                let units = bytes.chunks_exact(2).map(|chunk| match self {
                    Self::Utf16Le => u16::from_le_bytes([chunk[0], chunk[1]]),
                    _ => u16::from_be_bytes([chunk[0], chunk[1]]),
                });
                char::decode_utf16(units)
                    .map(|result| result.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect()
            }
            Self::Utf32Le | Self::Utf32Be => bytes
                .chunks_exact(4)
                .map(|chunk| match self {
                    Self::Utf32Le => u32::from_le_bytes(chunk.try_into().unwrap()),
                    _ => u32::from_be_bytes(chunk.try_into().unwrap()),
                })
                .map(|unit| char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect(),
        }
    }
}
