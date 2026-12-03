//! ID3v2 封面和常用文本帧。只读文件头里的标签，不扫整首音频。

use std::fs::File;
use std::io::Read;
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Id3Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub cover: Option<Vec<u8>>,
}

const MAX_TAG: usize = 8 * 1024 * 1024;

pub fn read_path(path: &str) -> Id3Tags {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let Ok(mut file) = File::open(Path::new(path)) else {
        return Id3Tags::default();
    };
    let mut header = [0u8; 10];
    if file.read_exact(&mut header).is_err() || &header[..3] != b"ID3" {
        return Id3Tags::default();
    }
    let size = syncsafe(&header[6..10]);
    if size == 0 || size > MAX_TAG {
        return Id3Tags::default();
    }
    let mut raw = vec![0u8; size];
    if file.read_exact(&mut raw).is_err() {
        return Id3Tags::default();
    }
    parse_tag(header[3], header[5], &raw)
}

pub fn read_bytes(data: &[u8]) -> Id3Tags {
    if data.len() < 10 || &data[..3] != b"ID3" {
        return Id3Tags::default();
    }
    let size = syncsafe(&data[6..10]);
    let end = 10usize.saturating_add(size).min(data.len());
    if end <= 10 {
        return Id3Tags::default();
    }
    parse_tag(data[3], data[5], &data[10..end])
}

fn parse_tag(version: u8, flags: u8, body: &[u8]) -> Id3Tags {
    if !(2..=4).contains(&version) {
        return Id3Tags::default();
    }
    if version == 2 && flags & 0x40 != 0 {
        return Id3Tags::default();
    }
    let unsynced = if flags & 0x80 != 0 {
        Some(unsync(body))
    } else {
        None
    };
    let body = unsynced.as_deref().unwrap_or(body);
    let mut offset = 0usize;
    if flags & 0x40 != 0 {
        offset = extended_header_size(version, body);
        if offset > body.len() {
            return Id3Tags::default();
        }
    }
    let mut tags = Id3Tags::default();
    let mut cover_rank = 0u8;
    let frames = &body[offset..];
    let mut i = 0usize;
    while i + 6 <= frames.len() {
        if frames[i] == 0 {
            break;
        }
        if version == 2 {
            let id = [frames[i], frames[i + 1], frames[i + 2]];
            let size = be24(&frames[i + 3..i + 6]);
            i += 6;
            if size == 0 || i + size > frames.len() {
                break;
            }
            let data = &frames[i..i + size];
            i += size;
            apply_frame_v22(&id, data, &mut tags, &mut cover_rank);
        } else {
            if i + 10 > frames.len() {
                break;
            }
            let id = [frames[i], frames[i + 1], frames[i + 2], frames[i + 3]];
            if !id.iter().all(|b| b.is_ascii_alphanumeric()) {
                break;
            }
            let size = if version >= 4 {
                syncsafe(&frames[i + 4..i + 8])
            } else {
                u32::from_be_bytes(frames[i + 4..i + 8].try_into().unwrap_or([0; 4])) as usize
            };
            let frame_flags = [frames[i + 8], frames[i + 9]];
            i += 10;
            if size == 0 || i + size > frames.len() {
                break;
            }
            let data = &frames[i..i + size];
            i += size;
            if compressed_or_encrypted(version, frame_flags) {
                continue;
            }
            let data = prepare_frame(version, frame_flags, data);
            apply_frame_v23(&id, &data, &mut tags, &mut cover_rank);
        }
    }
    tags
}

fn prepare_frame(version: u8, flags: [u8; 2], data: &[u8]) -> Vec<u8> {
    let mut data = if version >= 4 && flags[1] & 0x02 != 0 {
        unsync(data)
    } else {
        data.to_vec()
    };
    let grouping = if version >= 4 {
        flags[1] & 0x40 != 0
    } else {
        flags[1] & 0x20 != 0
    };
    if grouping && !data.is_empty() {
        data.drain(..1);
    }
    if version >= 4 && flags[1] & 0x01 != 0 && data.len() >= 4 {
        data.drain(..4);
    }
    data
}

fn compressed_or_encrypted(version: u8, flags: [u8; 2]) -> bool {
    if version >= 4 {
        flags[1] & 0x0C != 0
    } else {
        flags[1] & 0xC0 != 0
    }
}

fn apply_frame_v22(id: &[u8; 3], data: &[u8], tags: &mut Id3Tags, cover_rank: &mut u8) {
    match id {
        b"TT2" => set_text(&mut tags.title, decode_text(data)),
        b"TP1" => set_text(&mut tags.artist, decode_text(data)),
        b"TAL" => set_text(&mut tags.album, decode_text(data)),
        b"PIC" => {
            if let Some((rank, bytes)) = decode_pic_v22(data) {
                if rank >= *cover_rank {
                    *cover_rank = rank;
                    tags.cover = Some(bytes);
                }
            }
        }
        _ => {}
    }
}

fn apply_frame_v23(id: &[u8; 4], data: &[u8], tags: &mut Id3Tags, cover_rank: &mut u8) {
    match id {
        b"TIT2" => set_text(&mut tags.title, decode_text(data)),
        b"TPE1" => set_text(&mut tags.artist, decode_text(data)),
        b"TALB" => set_text(&mut tags.album, decode_text(data)),
        b"APIC" => {
            if let Some((rank, bytes)) = decode_apic(data) {
                if rank >= *cover_rank {
                    *cover_rank = rank;
                    tags.cover = Some(bytes);
                }
            }
        }
        _ => {}
    }
}

fn set_text(slot: &mut Option<String>, value: String) {
    let value = value.trim().trim_matches('\0').to_string();
    if !value.is_empty() && slot.is_none() {
        *slot = Some(value);
    }
}

fn decode_text(data: &[u8]) -> String {
    if data.is_empty() {
        return String::new();
    }
    decode_encoded(data[0], &data[1..])
}

fn decode_encoded(enc: u8, bytes: &[u8]) -> String {
    let text = match enc {
        0 => bytes.iter().map(|&b| b as char).collect::<String>(),
        1 => decode_utf16(bytes, true),
        2 => decode_utf16(bytes, false),
        3 => String::from_utf8_lossy(bytes).into_owned(),
        _ => return String::new(),
    };
    text.trim_end_matches('\0').trim().to_string()
}

fn decode_utf16(bytes: &[u8], allow_bom: bool) -> String {
    if bytes.len() < 2 {
        return String::new();
    }
    let units = if allow_bom && bytes.starts_with(&[0xFE, 0xFF]) {
        utf16_be(&bytes[2..])
    } else if allow_bom && bytes.starts_with(&[0xFF, 0xFE]) {
        utf16_le(&bytes[2..])
    } else if allow_bom {
        utf16_le(bytes)
    } else {
        utf16_be(bytes)
    };
    String::from_utf16_lossy(&units)
        .trim_end_matches('\0')
        .to_string()
}

fn utf16_le(bytes: &[u8]) -> Vec<u16> {
    bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect()
}

fn utf16_be(bytes: &[u8]) -> Vec<u16> {
    bytes
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect()
}

fn decode_apic(data: &[u8]) -> Option<(u8, Vec<u8>)> {
    if data.len() < 4 {
        return None;
    }
    let enc = data[0];
    let rest = &data[1..];
    let mime_end = rest.iter().position(|&b| b == 0)?;
    let after = &rest[mime_end + 1..];
    if after.is_empty() {
        return None;
    }
    let pic_type = after[0];
    let payload = skip_terminated(enc, &after[1..])?;
    if payload.is_empty() {
        return None;
    }
    let rank = if pic_type == 3 { 2 } else { 1 };
    Some((rank, payload.to_vec()))
}

fn decode_pic_v22(data: &[u8]) -> Option<(u8, Vec<u8>)> {
    if data.len() < 6 {
        return None;
    }
    let enc = data[0];
    let pic_type = data[4];
    let payload = skip_terminated(enc, &data[5..])?;
    if payload.is_empty() {
        return None;
    }
    let rank = if pic_type == 3 { 2 } else { 1 };
    Some((rank, payload.to_vec()))
}

fn skip_terminated(enc: u8, data: &[u8]) -> Option<&[u8]> {
    if enc == 1 || enc == 2 {
        let mut i = 0;
        while i + 1 < data.len() {
            if data[i] == 0 && data[i + 1] == 0 {
                return Some(&data[i + 2..]);
            }
            i += 2;
        }
        None
    } else {
        let i = data.iter().position(|&b| b == 0)?;
        Some(&data[i + 1..])
    }
}

fn extended_header_size(version: u8, body: &[u8]) -> usize {
    if body.len() < 4 {
        return body.len();
    }
    if version >= 4 {
        syncsafe(&body[..4]).max(4)
    } else {
        let size = u32::from_be_bytes(body[..4].try_into().unwrap_or([0; 4])) as usize;
        size.saturating_add(4)
    }
}

fn unsync(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        out.push(data[i]);
        if data[i] == 0xFF && i + 1 < data.len() && data[i + 1] == 0x00 {
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}

fn syncsafe(bytes: &[u8]) -> usize {
    if bytes.len() < 4 {
        return 0;
    }
    ((bytes[0] as usize & 0x7f) << 21)
        | ((bytes[1] as usize & 0x7f) << 14)
        | ((bytes[2] as usize & 0x7f) << 7)
        | (bytes[3] as usize & 0x7f)
}

fn be24(bytes: &[u8]) -> usize {
    if bytes.len() < 3 {
        return 0;
    }
    ((bytes[0] as usize) << 16) | ((bytes[1] as usize) << 8) | bytes[2] as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syncsafe_size(size: usize) -> [u8; 4] {
        [
            ((size >> 21) & 0x7f) as u8,
            ((size >> 14) & 0x7f) as u8,
            ((size >> 7) & 0x7f) as u8,
            (size & 0x7f) as u8,
        ]
    }

    fn text_frame(id: &[u8; 4], text: &str) -> Vec<u8> {
        let mut data = vec![3u8];
        data.extend(text.as_bytes());
        let mut frame = id.to_vec();
        frame.extend((data.len() as u32).to_be_bytes());
        frame.extend([0, 0]);
        frame.extend(data);
        frame
    }

    fn wrap(frames: &[u8]) -> Vec<u8> {
        let mut tag = b"ID3".to_vec();
        tag.extend([3, 0, 0]);
        tag.extend(syncsafe_size(frames.len()));
        tag.extend(frames);
        tag
    }

    #[test]
    fn reads_utf8_text_frames() {
        let mut frames = text_frame(b"TIT2", "夜曲");
        frames.extend(text_frame(b"TPE1", "某人"));
        frames.extend(text_frame(b"TALB", "专辑"));
        let tags = read_bytes(&wrap(&frames));
        assert_eq!(tags.title.as_deref(), Some("夜曲"));
        assert_eq!(tags.artist.as_deref(), Some("某人"));
        assert_eq!(tags.album.as_deref(), Some("专辑"));
    }

    #[test]
    fn prefers_front_cover_bytes() {
        let mut other = vec![0u8];
        other.extend(b"image/jpeg\0");
        other.push(0);
        other.push(0);
        other.extend(b"\xFF\xD8other");
        let mut front = vec![0u8];
        front.extend(b"image/jpeg\0");
        front.push(3);
        front.push(0);
        front.extend(b"\xFF\xD8front");
        let mut frames = b"APIC".to_vec();
        frames.extend((other.len() as u32).to_be_bytes());
        frames.extend([0, 0]);
        frames.extend(&other);
        frames.extend(b"APIC");
        frames.extend((front.len() as u32).to_be_bytes());
        frames.extend([0, 0]);
        frames.extend(&front);
        let tags = read_bytes(&wrap(&frames));
        assert_eq!(tags.cover.as_deref(), Some(&b"\xFF\xD8front"[..]));
    }

    #[test]
    fn reads_utf16_artist() {
        let mut data = vec![1u8, 0xFF, 0xFE];
        data.extend("阿也".encode_utf16().flat_map(|u| u.to_le_bytes()));
        let mut frame = b"TPE1".to_vec();
        frame.extend((data.len() as u32).to_be_bytes());
        frame.extend([0, 0]);
        frame.extend(data);
        let tags = read_bytes(&wrap(&frame));
        assert_eq!(tags.artist.as_deref(), Some("阿也"));
    }

    #[test]
    fn ignores_non_id3() {
        assert_eq!(read_bytes(b"not a tag"), Id3Tags::default());
    }
}
