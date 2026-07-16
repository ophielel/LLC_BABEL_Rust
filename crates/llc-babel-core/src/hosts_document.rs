use crate::domain::{HostMapping, ManagedTarget, normalize_mappings};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
const UTF16_LE_BOM: &[u8] = b"\xFF\xFE";
const UTF16_BE_BOM: &[u8] = b"\xFE\xFF";
const UTF32_LE_BOM: &[u8] = b"\xFF\xFE\x00\x00";
const UTF32_BE_BOM: &[u8] = b"\x00\x00\xFE\xFF";
const WINDOWS_NEWLINE: &str = "\r\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Utf32Le,
    Utf32Be,
}

impl TextEncoding {
    const fn bom(self) -> &'static [u8] {
        match self {
            Self::Utf8 => b"",
            Self::Utf8Bom => UTF8_BOM,
            Self::Utf16Le => UTF16_LE_BOM,
            Self::Utf16Be => UTF16_BE_BOM,
            Self::Utf32Le => UTF32_LE_BOM,
            Self::Utf32Be => UTF32_BE_BOM,
        }
    }

    fn decode(self, bytes: &[u8]) -> String {
        match self {
            Self::Utf8 | Self::Utf8Bom => String::from_utf8_lossy(bytes).into_owned(),
            Self::Utf16Le => decode_utf16(bytes, u16::from_le_bytes),
            Self::Utf16Be => decode_utf16(bytes, u16::from_be_bytes),
            Self::Utf32Le => decode_utf32(bytes, u32::from_le_bytes),
            Self::Utf32Be => decode_utf32(bytes, u32::from_be_bytes),
        }
    }

    fn encode(self, text: &str) -> Vec<u8> {
        match self {
            Self::Utf8 | Self::Utf8Bom => text.as_bytes().to_vec(),
            Self::Utf16Le => encode_utf16(text, u16::to_le_bytes),
            Self::Utf16Be => encode_utf16(text, u16::to_be_bytes),
            Self::Utf32Le => encode_utf32(text, u32::to_le_bytes),
            Self::Utf32Be => encode_utf32(text, u32::to_be_bytes),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostsDocumentError {
    UnsupportedEncoding,
}

impl Display for HostsDocumentError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("unsupported hosts text encoding")
    }
}

impl Error for HostsDocumentError {}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HostsLine {
    content: String,
    terminator: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostsDocument {
    encoding: TextEncoding,
    lines: Vec<HostsLine>,
}

impl HostsDocument {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            encoding: TextEncoding::Utf8,
            lines: Vec::new(),
        }
    }

    /// Parses hosts bytes while retaining the BOM and each line terminator.
    ///
    /// # Errors
    ///
    /// Reserved for encodings that cannot be decoded safely. UTF-8 input is
    /// decoded with replacement characters, matching the legacy application.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, HostsDocumentError> {
        let (encoding, body) = if let Some(body) = bytes.strip_prefix(UTF32_BE_BOM) {
            (TextEncoding::Utf32Be, body)
        } else if let Some(body) = bytes.strip_prefix(UTF32_LE_BOM) {
            (TextEncoding::Utf32Le, body)
        } else if let Some(body) = bytes.strip_prefix(UTF8_BOM) {
            (TextEncoding::Utf8Bom, body)
        } else if let Some(body) = bytes.strip_prefix(UTF16_BE_BOM) {
            (TextEncoding::Utf16Be, body)
        } else if let Some(body) = bytes.strip_prefix(UTF16_LE_BOM) {
            (TextEncoding::Utf16Le, body)
        } else {
            (TextEncoding::Utf8, bytes)
        };
        let text = encoding.decode(body);
        Ok(Self {
            encoding,
            lines: parse_lines(&text),
        })
    }

    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let text = render(&self.lines);
        let encoded = self.encoding.encode(&text);
        let mut bytes = Vec::with_capacity(self.encoding.bom().len() + encoded.len());
        bytes.extend_from_slice(self.encoding.bom());
        bytes.extend_from_slice(&encoded);
        bytes
    }

    #[must_use]
    pub fn rewrite_managed_blocks(&mut self, mappings: &[HostMapping]) -> bool {
        let before = self.to_bytes();
        let normalized = normalize_mappings(mappings);
        for target in ManagedTarget::ALL {
            let target_mappings = normalized
                .iter()
                .filter(|mapping| mapping.target() == target)
                .collect::<Vec<_>>();
            rewrite_target_block(&mut self.lines, target, &target_mappings);
        }
        self.to_bytes() != before
    }
}

fn decode_utf16(bytes: &[u8], decode_unit: fn([u8; 2]) -> u16) -> String {
    let mut chunks = bytes.chunks_exact(2);
    let units = chunks
        .by_ref()
        .map(|chunk| decode_unit([chunk[0], chunk[1]]));
    let mut text: String = char::decode_utf16(units)
        .map(|result| result.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    if !chunks.remainder().is_empty() {
        text.push(char::REPLACEMENT_CHARACTER);
    }
    text
}

fn decode_utf32(bytes: &[u8], decode_unit: fn([u8; 4]) -> u32) -> String {
    let mut chunks = bytes.chunks_exact(4);
    let mut text: String = chunks
        .by_ref()
        .map(|chunk| decode_unit([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .map(|unit| char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    if !chunks.remainder().is_empty() {
        text.push(char::REPLACEMENT_CHARACTER);
    }
    text
}

fn encode_utf16(text: &str, encode_unit: fn(u16) -> [u8; 2]) -> Vec<u8> {
    text.encode_utf16().flat_map(encode_unit).collect()
}

fn encode_utf32(text: &str, encode_unit: fn(u32) -> [u8; 4]) -> Vec<u8> {
    text.chars()
        .flat_map(|character| encode_unit(u32::from(character)))
        .collect()
}

fn rewrite_target_block(
    lines: &mut Vec<HostsLine>,
    target: ManagedTarget,
    mappings: &[&HostMapping],
) {
    let new_block = (!mappings.is_empty()).then(|| build_block(target, mappings));
    let start_marker = target.start_marker();
    let end_marker = target.end_marker();
    let mut inserted = false;
    let mut index = 0;

    while index < lines.len() {
        if !is_marker(&lines[index], &start_marker) {
            index += 1;
            continue;
        }

        let end = find_marker(lines, index, &end_marker);
        let last = end.unwrap_or(lines.len() - 1);
        if let Some(block) = new_block.as_ref().filter(|_| !inserted) {
            let newline = preferred_newline(lines, index, last);
            let terminal = lines[last].terminator.clone();
            let replacement = create_block_lines(block, &newline, &terminal);
            let replacement_len = replacement.len();
            lines.splice(index..=last, replacement);
            index += replacement_len;
            inserted = true;
        } else {
            lines.drain(index..=last);
        }
    }

    if let Some(block) = new_block.filter(|_| !inserted) {
        append_block(lines, &block);
    }
}

fn build_block(target: ManagedTarget, mappings: &[&HostMapping]) -> Vec<String> {
    let mut block = Vec::with_capacity(mappings.len() + 2);
    block.push(target.start_marker());
    block.extend(
        mappings
            .iter()
            .map(|mapping| format!("{}\t{}", mapping.ip(), mapping.domain_name())),
    );
    block.push(target.end_marker());
    block
}

fn append_block(lines: &mut Vec<HostsLine>, block: &[String]) {
    let newline = preferred_newline(lines, 0, lines.len().saturating_sub(1));
    if let Some(last) = lines.last_mut() {
        if last.terminator.is_empty() {
            last.terminator.clone_from(&newline);
        }
        if !last.content.trim().is_empty() {
            lines.push(HostsLine {
                content: String::new(),
                terminator: newline.clone(),
            });
        }
    }
    lines.extend(block.iter().cloned().map(|content| HostsLine {
        content,
        terminator: newline.clone(),
    }));
}

fn create_block_lines(block: &[String], newline: &str, terminal: &str) -> Vec<HostsLine> {
    let last_index = block.len() - 1;
    block
        .iter()
        .enumerate()
        .map(|(index, content)| HostsLine {
            content: content.clone(),
            terminator: if index == last_index {
                terminal.to_owned()
            } else {
                newline.to_owned()
            },
        })
        .collect()
}

fn find_marker(lines: &[HostsLine], start: usize, marker: &str) -> Option<usize> {
    lines[start..]
        .iter()
        .position(|line| is_marker(line, marker))
        .map(|offset| start + offset)
}

fn is_marker(line: &HostsLine, marker: &str) -> bool {
    line.content.trim() == marker
}

fn preferred_newline(lines: &[HostsLine], start: usize, end: usize) -> String {
    if !lines.is_empty() && start <= end {
        let bounded_end = end.min(lines.len() - 1);
        if let Some(line) = lines[start.min(bounded_end)..=bounded_end]
            .iter()
            .find(|line| !line.terminator.is_empty())
        {
            return line.terminator.clone();
        }
    }
    lines
        .iter()
        .find(|line| !line.terminator.is_empty())
        .map_or_else(
            || WINDOWS_NEWLINE.to_owned(),
            |line| line.terminator.clone(),
        )
}

fn parse_lines(text: &str) -> Vec<HostsLine> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut line_start = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'\r' && bytes[index] != b'\n' {
            index += 1;
            continue;
        }
        let terminator_len = usize::from(
            bytes[index] == b'\r' && index + 1 < bytes.len() && bytes[index + 1] == b'\n',
        ) + 1;
        lines.push(HostsLine {
            content: text[line_start..index].to_owned(),
            terminator: text[index..index + terminator_len].to_owned(),
        });
        index += terminator_len;
        line_start = index;
    }
    if line_start < text.len() {
        lines.push(HostsLine {
            content: text[line_start..].to_owned(),
            terminator: String::new(),
        });
    }
    lines
}

fn render(lines: &[HostsLine]) -> String {
    let capacity = lines
        .iter()
        .map(|line| line.content.len() + line.terminator.len())
        .sum();
    let mut text = String::with_capacity(capacity);
    for line in lines {
        text.push_str(&line.content);
        text.push_str(&line.terminator);
    }
    text
}
