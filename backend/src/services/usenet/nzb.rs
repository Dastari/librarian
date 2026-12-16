//! NZB parsing (design.md Q158).
//!
//! An NZB is untrusted input from an indexer. Parsing is bounded and fails closed:
//!
//! - no DTD or external entity is ever resolved (quick-xml does not fetch anything);
//! - at most [`MAX_FILES`] files and [`MAX_SEGMENTS`] segments in all;
//! - every message id must be a plain token that cannot smuggle an NNTP command
//!   ([`valid_message_id`]);
//! - every file name must be one plain name with no folder part ([`safe_file_name`]): a name
//!   with `..`, a slash, a drive prefix or a control character fails the whole NZB.

use std::collections::BTreeMap;

use anyhow::{Result, anyhow, bail};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

/// Most files one NZB may list.
pub const MAX_FILES: usize = 10_000;
/// Most segments (articles) one NZB may list, across all files.
pub const MAX_SEGMENTS: usize = 2_000_000;
/// Longest message id accepted (RFC 3977 allows 250 octets).
pub const MAX_MESSAGE_ID: usize = 250;
/// Longest file name accepted.
pub const MAX_FILE_NAME: usize = 255;
/// Largest single segment an NZB may declare (yEnc articles are usually under 1 MiB).
pub const MAX_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;

/// One article of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NzbSegment {
    /// 1-based position in the file.
    pub number: u32,
    /// Encoded size the NZB declares (an estimate, not trusted for anything but progress).
    pub bytes: u64,
    /// Message id without angle brackets.
    pub message_id: String,
}

/// One file of a release, in segment order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NzbFile {
    pub subject: String,
    pub poster: Option<String>,
    pub groups: Vec<String>,
    /// File name read from the subject. Checked with [`safe_file_name`].
    pub name: String,
    pub segments: Vec<NzbSegment>,
}

impl NzbFile {
    pub fn declared_bytes(&self) -> u64 {
        self.segments.iter().map(|segment| segment.bytes).sum()
    }

    pub fn is_par2(&self) -> bool {
        self.name.to_ascii_lowercase().ends_with(".par2")
    }
}

/// A parsed NZB.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Nzb {
    /// `<head><meta type="...">` values, lower-cased keys.
    pub meta: BTreeMap<String, String>,
    pub files: Vec<NzbFile>,
}

impl Nzb {
    pub fn declared_bytes(&self) -> u64 {
        self.files.iter().map(NzbFile::declared_bytes).sum()
    }

    pub fn segment_count(&self) -> usize {
        self.files.iter().map(|file| file.segments.len()).sum()
    }

    /// The release password the NZB carries, if any. Password-protected archives are refused
    /// by extraction, so this is only reported.
    pub fn password(&self) -> Option<&str> {
        self.meta.get("password").map(String::as_str)
    }
}

/// Whether a message id can be sent in a `BODY <id>` command as it is: printable ASCII, no
/// spaces, no angle brackets, not empty and not too long. Anything else (a CR/LF in particular)
/// could end the command early and start another.
pub fn valid_message_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_MESSAGE_ID
        && id.contains('@')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'<' && byte != b'>')
}

/// A file name that is one plain name, safe to join to a job folder. Rejects (rather than
/// cleans) anything else: a name that tries to climb out of the folder is a hostile NZB, and a
/// guessed "cleaned" name could collide with a real file.
pub fn safe_file_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        bail!("a file has no name");
    }
    if name.len() > MAX_FILE_NAME {
        bail!("a file name is longer than {MAX_FILE_NAME} characters");
    }
    if name == "." || name == ".." || name.starts_with("..") {
        bail!("a file name tries to leave its folder");
    }
    if name.contains('/') || name.contains('\\') {
        bail!("a file name has a folder in it");
    }
    if name.chars().any(|c| c.is_control()) {
        bail!("a file name has a control character in it");
    }
    // `C:name` on Windows is relative to drive C's current folder.
    if name.len() >= 2 && name.as_bytes()[1] == b':' && name.as_bytes()[0].is_ascii_alphabetic() {
        bail!("a file name has a drive in it");
    }
    if name.contains(':') {
        bail!("a file name has a colon in it");
    }
    Ok(name.to_string())
}

/// The file name a Usenet subject carries: the text in double quotes when there is some
/// (`[01/12] - "Show.S01E01.mkv" yEnc (1/50)`), else the first word with an extension.
pub fn name_from_subject(subject: &str) -> Option<String> {
    if let Some(start) = subject.find('"') {
        let rest = &subject[start + 1..];
        if let Some(end) = rest.find('"') {
            let quoted = rest[..end].trim();
            if !quoted.is_empty() {
                return Some(quoted.to_string());
            }
        }
    }
    subject
        .split_whitespace()
        .find(|word| {
            let word = word.trim_matches(|c: char| c == '(' || c == ')' || c == '[' || c == ']');
            word.rsplit_once('.').is_some_and(|(stem, extension)| {
                !stem.is_empty()
                    && (2..=5).contains(&extension.len())
                    && extension.chars().all(|c| c.is_ascii_alphanumeric())
            })
        })
        .map(|word| {
            word.trim_matches(|c: char| c == '(' || c == ')' || c == '[' || c == ']')
                .to_string()
        })
}

fn attr(element: &BytesStart, key: &str) -> Option<String> {
    element
        .attributes()
        .flatten()
        .find(|attribute| attribute.key.local_name().as_ref() == key)
        .and_then(|attribute| {
            attribute
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .ok()
                .map(|value| value.to_string())
        })
}

fn local(element: &BytesStart) -> String {
    element.name().local_name().as_ref().to_ascii_lowercase()
}

#[derive(Default)]
struct PartialFile {
    subject: String,
    poster: Option<String>,
    groups: Vec<String>,
    segments: Vec<NzbSegment>,
}

/// Parse an NZB document. Fails on anything malformed or unsafe; never returns a partial list.
pub fn parse(bytes: &[u8]) -> Result<Nzb> {
    let text = std::str::from_utf8(bytes)
        .map(std::borrow::Cow::Borrowed)
        // NZBs are often declared iso-8859-1; every byte maps to one char.
        .unwrap_or_else(|_| std::borrow::Cow::Owned(bytes.iter().map(|&b| b as char).collect()));
    let mut reader = Reader::from_str(&text);
    reader.config_mut().trim_text(false);

    let mut nzb = Nzb::default();
    let mut saw_root = false;
    let mut file: Option<PartialFile> = None;
    let mut meta_key: Option<String> = None;
    let mut segment: Option<(u32, u64)> = None;
    let mut in_group = false;
    let mut text_buf = String::new();
    let mut segments_total = 0usize;

    loop {
        let event = reader
            .read_event()
            .map_err(|error| anyhow!("the NZB is not valid XML: {error}"))?;
        match event {
            Event::Start(element) => {
                text_buf.clear();
                match local(&element).as_str() {
                    "nzb" => saw_root = true,
                    "meta" => meta_key = attr(&element, "type").map(|key| key.to_lowercase()),
                    "file" => {
                        if file.is_some() {
                            bail!("the NZB has a file inside a file");
                        }
                        if nzb.files.len() >= MAX_FILES {
                            bail!("the NZB lists more than {MAX_FILES} files");
                        }
                        file = Some(PartialFile {
                            subject: attr(&element, "subject").unwrap_or_default(),
                            poster: attr(&element, "poster"),
                            ..Default::default()
                        });
                    }
                    "group" => in_group = true,
                    "segment" => {
                        let number = attr(&element, "number")
                            .and_then(|value| value.trim().parse::<u32>().ok())
                            .filter(|number| *number > 0)
                            .ok_or_else(|| anyhow!("an NZB segment has no valid number"))?;
                        let bytes = attr(&element, "bytes")
                            .and_then(|value| value.trim().parse::<u64>().ok())
                            .unwrap_or(0);
                        if bytes > MAX_SEGMENT_BYTES {
                            bail!("an NZB segment declares an implausible size");
                        }
                        segment = Some((number, bytes));
                    }
                    _ => {}
                }
            }
            Event::Empty(element) if local(&element) == "file" => {
                bail!("the NZB has a file with no segments");
            }
            Event::Text(value) => {
                text_buf.push_str(&value.xml10_content());
            }
            Event::CData(value) => {
                text_buf.push_str(&value.xml10_content());
            }
            Event::GeneralRef(reference) => {
                if let Ok(Some(character)) = reference.resolve_char_ref() {
                    text_buf.push(character);
                } else if let Some(resolved) =
                    quick_xml::escape::resolve_predefined_entity(&reference)
                {
                    text_buf.push_str(resolved);
                } else {
                    bail!("the NZB uses an entity that is not part of XML");
                }
            }
            Event::End(element) => {
                let name = element.name().local_name().as_ref().to_ascii_lowercase();
                match name.as_str() {
                    "meta" => {
                        if let Some(key) = meta_key.take() {
                            nzb.meta.insert(key, text_buf.trim().to_string());
                        }
                    }
                    "group" => {
                        if let Some(file) = file.as_mut() {
                            let group = text_buf.trim();
                            if !group.is_empty() {
                                file.groups.push(group.to_string());
                            }
                        }
                        in_group = false;
                    }
                    "segment" => {
                        let (number, bytes) = segment
                            .take()
                            .ok_or_else(|| anyhow!("the NZB has a stray segment end"))?;
                        let message_id = text_buf
                            .trim()
                            .trim_start_matches('<')
                            .trim_end_matches('>')
                            .to_string();
                        if !valid_message_id(&message_id) {
                            bail!("an NZB segment has an unusable message id");
                        }
                        segments_total += 1;
                        if segments_total > MAX_SEGMENTS {
                            bail!("the NZB lists more than {MAX_SEGMENTS} segments");
                        }
                        let file = file
                            .as_mut()
                            .ok_or_else(|| anyhow!("the NZB has a segment outside a file"))?;
                        file.segments.push(NzbSegment {
                            number,
                            bytes,
                            message_id,
                        });
                    }
                    "file" => {
                        let partial = file
                            .take()
                            .ok_or_else(|| anyhow!("the NZB has a stray file end"))?;
                        nzb.files.push(finish_file(partial)?);
                    }
                    _ => {}
                }
                text_buf.clear();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let _ = in_group;
    if !saw_root {
        bail!("the document is not an NZB");
    }
    if nzb.files.is_empty() {
        bail!("the NZB lists no files");
    }
    let mut seen = std::collections::HashSet::new();
    for file in &nzb.files {
        if !seen.insert(file.name.to_ascii_lowercase()) {
            bail!("the NZB lists two files with the same name");
        }
    }
    Ok(nzb)
}

fn finish_file(partial: PartialFile) -> Result<NzbFile> {
    if partial.segments.is_empty() {
        bail!("the NZB has a file with no segments");
    }
    let raw_name = name_from_subject(&partial.subject)
        .ok_or_else(|| anyhow!("an NZB file's subject names no file"))?;
    let name = safe_file_name(&raw_name)?;
    let mut segments = partial.segments;
    segments.sort_by_key(|segment| segment.number);
    // A repeated number is a duplicate post of the same article: keep the first.
    segments.dedup_by_key(|segment| segment.number);
    if partial.groups.is_empty() {
        bail!("an NZB file lists no newsgroups");
    }
    Ok(NzbFile {
        subject: partial.subject,
        poster: partial.poster,
        groups: partial.groups,
        name,
        segments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const SAMPLE: &str = r#"<?xml version="1.0" encoding="iso-8859-1" ?>
<!DOCTYPE nzb PUBLIC "-//newzBin//DTD NZB 1.1//EN" "http://www.newzbin.com/DTD/nzb/nzb-1.1.dtd">
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
 <head>
   <meta type="title">Fixture Show S01E01</meta>
   <meta type="password">hunter2</meta>
 </head>
 <file poster="poster &lt;poster@example.invalid&gt;" date="1071674882" subject="[1/2] - &quot;Fixture.Show.S01E01.mkv&quot; yEnc (1/2)">
   <groups><group>alt.binaries.test</group></groups>
   <segments>
     <segment bytes="1000" number="2">part2of2.abc@example.invalid</segment>
     <segment bytes="1000" number="1">&lt;part1of2.abc@example.invalid&gt;</segment>
   </segments>
 </file>
 <file poster="p" date="1" subject="[2/2] - &quot;Fixture.Show.S01E01.par2&quot; yEnc (1/1)">
   <groups><group>alt.binaries.test</group></groups>
   <segments><segment bytes="10" number="1">par.abc@example.invalid</segment></segments>
 </file>
</nzb>"#;

    #[test]
    fn parses_files_segments_groups_and_meta_in_order() {
        let nzb = parse(SAMPLE.as_bytes()).expect("parse");
        assert_eq!(nzb.files.len(), 2);
        assert_eq!(nzb.password(), Some("hunter2"));
        assert_eq!(
            nzb.meta.get("title").map(String::as_str),
            Some("Fixture Show S01E01")
        );
        let video = &nzb.files[0];
        assert_eq!(video.name, "Fixture.Show.S01E01.mkv");
        assert_eq!(video.groups, vec!["alt.binaries.test".to_string()]);
        assert_eq!(
            video
                .segments
                .iter()
                .map(|segment| segment.message_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "part1of2.abc@example.invalid",
                "part2of2.abc@example.invalid"
            ]
        );
        assert_eq!(video.declared_bytes(), 2000);
        assert!(nzb.files[1].is_par2());
        assert_eq!(nzb.segment_count(), 3);
    }

    #[test]
    fn traversal_names_fail_the_whole_nzb() {
        for hostile in [
            "../../etc/passwd",
            "..\\..\\boot.ini",
            "/etc/shadow",
            "C:evil.exe",
            "sub/dir.mkv",
            "..hidden.mkv",
        ] {
            let xml = SAMPLE.replace("Fixture.Show.S01E01.mkv", hostile);
            let error = parse(xml.as_bytes()).expect_err(hostile).to_string();
            assert!(
                error.contains("file name") || error.contains("names no file"),
                "{hostile}: {error}"
            );
        }
    }

    #[test]
    fn message_ids_that_could_inject_commands_are_refused() {
        for hostile in ["a@b\r\nQUIT", "a b@c", "", "no-at-sign", "<nested>@x"] {
            assert!(!valid_message_id(hostile), "{hostile:?}");
        }
        let xml = SAMPLE.replace("part2of2.abc@example.invalid", "x@y&#13;&#10;QUIT");
        assert!(parse(xml.as_bytes()).is_err());
    }

    #[test]
    fn unknown_entities_and_non_nzb_documents_are_refused() {
        let xml = SAMPLE.replace("Fixture Show S01E01</meta>", "&xxe;</meta>");
        assert!(parse(xml.as_bytes()).is_err());
        assert!(parse(b"<rss><channel/></rss>").is_err());
        assert!(parse(b"not xml at all <").is_err());
    }

    #[test]
    fn names_come_from_quoted_subjects_or_the_first_word_with_an_extension() {
        assert_eq!(
            name_from_subject(r#"[01/12] - "Show.S01E01.mkv" yEnc (1/50)"#).as_deref(),
            Some("Show.S01E01.mkv")
        );
        assert_eq!(
            name_from_subject("Show.S01E01.part01.rar (1/40)").as_deref(),
            Some("Show.S01E01.part01.rar")
        );
        assert_eq!(name_from_subject("no file here (1/2)"), None);
    }
}
