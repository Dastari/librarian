//! yEnc decoding with checksum verification (design.md Q158).
//!
//! An article body is decoded into one part of a file: its bytes, where they go
//! (`=ypart begin`), and whether they are intact. A part whose CRC32 does not match, whose size
//! is wrong or whose trailer is missing is reported as damaged, never written as good data; PAR2
//! repairs it later if it can.

use anyhow::{Result, anyhow, bail};

/// One decoded article.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPart {
    /// Name from `=ybegin name=` (untrusted; checked by the caller before any use).
    pub name: Option<String>,
    /// Size of the whole file, from `=ybegin size=`.
    pub file_size: u64,
    /// Zero-based offset of these bytes in the file (`=ypart begin` is one-based).
    pub offset: u64,
    pub data: Vec<u8>,
    /// The part's own checksum matched (or none was given and the size matched).
    pub intact: bool,
}

fn header_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    // `name=` is always last and may contain spaces.
    if key == "name" {
        return line
            .find(" name=")
            .map(|index| line[index + 6..].trim_end());
    }
    line.split_whitespace()
        .find_map(|token| token.strip_prefix(key)?.strip_prefix('='))
}

fn parse_u64(line: &str, key: &str) -> Option<u64> {
    header_value(line, key).and_then(|value| value.parse().ok())
}

fn parse_crc(line: &str, key: &str) -> Option<u32> {
    header_value(line, key).and_then(|value| u32::from_str_radix(value, 16).ok())
}

/// Most bytes one decoded part may hold. Guards a hostile header claiming gigabytes.
pub const MAX_PART_BYTES: u64 = 32 * 1024 * 1024;

/// Decode one article body (already un-dot-stuffed, lines separated by `\n` or `\r\n`).
pub fn decode_article(body: &[u8]) -> Result<DecodedPart> {
    let mut lines = body
        .split(|byte| *byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line));

    let begin = loop {
        let line = lines
            .next()
            .ok_or_else(|| anyhow!("the article is not yEnc encoded"))?;
        if line.starts_with(b"=ybegin ") {
            break String::from_utf8_lossy(line).into_owned();
        }
    };
    let file_size = parse_u64(&begin, "size").ok_or_else(|| anyhow!("yEnc header has no size"))?;
    let name = header_value(&begin, "name").map(str::to_string);
    let multipart = header_value(&begin, "part").is_some();

    let mut offset = 0u64;
    let mut expected_part_size = file_size;
    let mut data = Vec::new();
    let mut trailer: Option<String> = None;
    let mut first_data_line = true;
    let mut overflowed = false;

    for line in lines {
        if first_data_line && multipart && line.starts_with(b"=ypart ") {
            let part = String::from_utf8_lossy(line);
            let begin_at =
                parse_u64(&part, "begin").ok_or_else(|| anyhow!("yEnc part has no begin"))?;
            let end_at = parse_u64(&part, "end").ok_or_else(|| anyhow!("yEnc part has no end"))?;
            if begin_at == 0 || end_at < begin_at || end_at > file_size {
                bail!("yEnc part range is outside the file");
            }
            offset = begin_at - 1;
            expected_part_size = end_at - begin_at + 1;
            first_data_line = false;
            continue;
        }
        first_data_line = false;
        if line.starts_with(b"=yend") {
            trailer = Some(String::from_utf8_lossy(line).into_owned());
            break;
        }
        let mut escaped = false;
        for &byte in line {
            if escaped {
                data.push(byte.wrapping_sub(64).wrapping_sub(42));
                escaped = false;
            } else if byte == b'=' {
                escaped = true;
            } else {
                data.push(byte.wrapping_sub(42));
            }
        }
        if data.len() as u64 > MAX_PART_BYTES {
            bail!("yEnc part is implausibly large");
        }
        if data.len() as u64 > expected_part_size {
            // A damaged escape can add bytes: keep what fits, and call the part damaged.
            overflowed = true;
            break;
        }
    }
    if overflowed {
        data.truncate(usize::try_from(expected_part_size).unwrap_or(usize::MAX));
    }

    if expected_part_size > MAX_PART_BYTES {
        bail!("yEnc part is implausibly large");
    }
    let intact = match trailer.as_deref() {
        _ if overflowed => false,
        None => false,
        Some(trailer) => {
            let size_ok = parse_u64(trailer, "size") == Some(data.len() as u64)
                && data.len() as u64 == expected_part_size;
            let crc_key = if multipart { "pcrc32" } else { "crc32" };
            let crc_ok = match parse_crc(trailer, crc_key) {
                Some(expected) => crc32fast::hash(&data) == expected,
                None => true,
            };
            size_ok && crc_ok
        }
    };
    Ok(DecodedPart {
        name,
        file_size,
        offset,
        data,
        intact,
    })
}

/// Encode `data` as one yEnc article. Librarian never posts; this writes fixtures for the tests
/// and the mock news server they run against.
pub fn encode_article(
    name: &str,
    file_size: u64,
    part: Option<(u32, u32, u64)>,
    data: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    match part {
        Some((number, total, offset)) => {
            out.extend_from_slice(
                format!(
                    "=ybegin part={number} total={total} line=128 size={file_size} name={name}\r\n"
                )
                .as_bytes(),
            );
            out.extend_from_slice(
                format!(
                    "=ypart begin={} end={}\r\n",
                    offset + 1,
                    offset + data.len() as u64
                )
                .as_bytes(),
            );
        }
        None => out.extend_from_slice(
            format!("=ybegin line=128 size={file_size} name={name}\r\n").as_bytes(),
        ),
    }
    let mut column = 0;
    for (index, &byte) in data.iter().enumerate() {
        let encoded = byte.wrapping_add(42);
        let last_on_line = column >= 127 || index + 1 == data.len();
        let critical = matches!(encoded, 0 | b'\n' | b'\r' | b'=')
            || ((column == 0 || last_on_line) && matches!(encoded, b' ' | b'\t' | b'.'));
        if critical {
            out.push(b'=');
            out.push(encoded.wrapping_add(64));
            column += 2;
        } else {
            out.push(encoded);
            column += 1;
        }
        if column >= 128 {
            out.extend_from_slice(b"\r\n");
            column = 0;
        }
    }
    if column > 0 {
        out.extend_from_slice(b"\r\n");
    }
    let crc = crc32fast::hash(data);
    match part {
        Some((number, _, _)) => out.extend_from_slice(
            format!(
                "=yend size={} part={number} pcrc32={crc:08x}\r\n",
                data.len()
            )
            .as_bytes(),
        ),
        None => out
            .extend_from_slice(format!("=yend size={} crc32={crc:08x}\r\n", data.len()).as_bytes()),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_byte() -> Vec<u8> {
        (0..=255u8).cycle().take(1000).collect()
    }

    #[test]
    fn round_trips_every_byte_value_in_a_single_part() {
        let data = every_byte();
        let article = encode_article("file.bin", data.len() as u64, None, &data);
        let part = decode_article(&article).expect("decode");
        assert_eq!(part.data, data);
        assert_eq!(part.offset, 0);
        assert_eq!(part.name.as_deref(), Some("file.bin"));
        assert!(part.intact);
    }

    #[test]
    fn multipart_offsets_come_from_ypart_begin() {
        let data = every_byte();
        let article = encode_article("with spaces in name.mkv", 5000, Some((3, 5, 2000)), &data);
        let part = decode_article(&article).expect("decode");
        assert_eq!(part.offset, 2000);
        assert_eq!(part.file_size, 5000);
        assert_eq!(part.name.as_deref(), Some("with spaces in name.mkv"));
        assert!(part.intact);
    }

    #[test]
    fn a_flipped_byte_or_a_missing_trailer_is_damage_not_data() {
        let data = every_byte();
        let mut article = encode_article("f", data.len() as u64, Some((1, 1, 0)), &data);
        // Flip a data byte on the first line (after the two header lines).
        let first_data = article
            .windows(2)
            .enumerate()
            .filter(|(_, pair)| pair == b"\r\n")
            .nth(1)
            .map(|(index, _)| index + 2)
            .unwrap();
        article[first_data + 5] ^= 0x01;
        assert!(!decode_article(&article).unwrap().intact);

        let clean = encode_article("f", data.len() as u64, None, &data);
        let truncated: Vec<u8> = clean[..clean.len() - 30].to_vec();
        assert!(!decode_article(&truncated).unwrap().intact);
    }

    #[test]
    fn hostile_headers_are_refused() {
        assert!(decode_article(b"hello\r\nworld\r\n").is_err());
        assert!(
            decode_article(b"=ybegin part=1 size=10 name=x\r\n=ypart begin=5 end=50\r\n").is_err()
        );
        let huge = format!("=ybegin size={} name=x\r\n", MAX_PART_BYTES + 1);
        assert!(decode_article(huge.as_bytes()).is_err());
    }
}
