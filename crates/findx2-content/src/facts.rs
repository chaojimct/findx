//! Cheap document facts read without a full parse.
//!
//! Mirrors the useful part of ApexDesk's `probe.rs`: package streams and
//! relationships are enough to know whether a document has macros, external
//! links, signatures, a password, or hidden/revision content. The full text
//! extractor still runs separately; this module only adds metadata.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DocFacts {
    pub old_format: bool,
    pub macros: bool,
    pub external_links: u32,
    pub signatures: u32,
    pub encrypted: bool,
    pub rights_managed: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DocProps {
    pub title: Option<String>,
    pub author: Option<String>,
    pub company: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ContentFlags {
    pub has_comments: bool,
    pub has_revisions: bool,
    pub has_hidden_text: bool,
    pub has_embedded: bool,
    pub has_headers: bool,
    pub partial: bool,
    pub partial_reasons: Vec<String>,
}

const OLD: &[&str] = &[
    "xls", "xlt", "xla", "doc", "dot", "ppt", "pps", "pot", "wk1", "wk3", "wk4", "wks", "wps",
    "wpt", "wpd", "wri", "sxc", "sxw", "sxi", "sxd", "stc", "stw", "123", "et", "ett",
];

const OLE_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// Facts of `path`; never fails: a damaged file simply yields defaults.
pub fn probe(path: &Path, ext: &str) -> DocFacts {
    let ext = ext.to_ascii_lowercase();
    let mut f = DocFacts {
        old_format: OLD.contains(&ext.as_str()),
        ..Default::default()
    };
    let Ok(mut file) = std::fs::File::open(path) else {
        return f;
    };
    let mut magic = [0u8; 8];
    let n = file.read(&mut magic).unwrap_or(0);
    if n < 4 {
        return f;
    }
    if magic[..8.min(n)] == OLE_MAGIC[..8.min(n)] {
        probe_ole(path, &ext, &mut f);
    } else if magic.starts_with(b"PK") {
        probe_zip(path, &mut f);
    } else if magic.starts_with(b"%PDF") {
        probe_pdf(&mut file, &mut f);
    }
    f
}

/// Office properties (`docProps/core.xml`, `docProps/app.xml`) and hidden
/// content flags. Only runs for ZIP packages.
pub fn props_and_flags(path: &Path, ext: &str) -> (DocProps, ContentFlags) {
    let mut props = DocProps::default();
    let mut flags = ContentFlags::default();
    if !matches!(
        ext.to_ascii_lowercase().as_str(),
        "docx"
            | "docm"
            | "dotx"
            | "dotm"
            | "xlsx"
            | "xlsm"
            | "xltx"
            | "xltm"
            | "pptx"
            | "pptm"
            | "potx"
            | "potm"
            | "ppsx"
            | "ppsm"
    ) {
        return (props, flags);
    }
    let Ok(file) = std::fs::File::open(path) else {
        return (props, flags);
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return (props, flags);
    };
    let names: Vec<String> = zip
        .file_names()
        .filter_map(|n| n.ok())
        .map(|s| s.to_string())
        .collect();

    for name in &names {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("word/comments") || lower.starts_with("xl/comments") {
            flags.has_comments = true;
        }
        if lower.starts_with("word/header") || lower.starts_with("word/footer") {
            flags.has_headers = true;
        }
        if lower.starts_with("word/embeddings/") || lower.starts_with("xl/embeddings/") {
            flags.has_embedded = true;
        }
    }

    if let Ok(xml) = read_part(&mut zip, "docProps/core.xml", 2 << 20) {
        props.title = xml_text_of(&xml, "title");
        props.author = xml_text_of(&xml, "creator");
    }
    if let Ok(xml) = read_part(&mut zip, "docProps/app.xml", 2 << 20) {
        props.company = xml_text_of(&xml, "Company");
    }

    // One bounded scan of the main body for revision/hidden/altChunk markers.
    let main = if names.iter().any(|n| n == "word/document.xml") {
        Some("word/document.xml")
    } else if names.iter().any(|n| n == "ppt/presentation.xml") {
        Some("ppt/presentation.xml")
    } else {
        None
    };
    if let Some(part) = main {
        if let Ok(xml) = read_part(&mut zip, part, 16 << 20) {
            if xml.contains("altChunk") {
                flags.partial = true;
                flags.partial_reasons.push("alt_chunk".into());
            }
            if xml.contains("<w:ins") || xml.contains("<w:del") || xml.contains("trackRevisions") {
                flags.has_revisions = true;
            }
            if xml.contains("<w:vanish") || xml.contains("hidden=\"1\"") {
                flags.has_hidden_text = true;
            }
        }
    }
    if flags.has_embedded {
        flags.partial = true;
        flags.partial_reasons.push("embedded_object".into());
    }
    (props, flags)
}

fn read_part(
    zip: &mut zip::ZipArchive<std::fs::File>,
    name: &str,
    cap: u64,
) -> std::result::Result<String, ()> {
    let mut f = zip.by_name(name).map_err(|_| ())?;
    if f.size() > cap {
        return Err(());
    }
    let mut s = String::new();
    f.take(cap.saturating_add(1))
        .read_to_string(&mut s)
        .map_err(|_| ())?;
    if s.len() as u64 > cap {
        return Err(());
    }
    Ok(s)
}

fn xml_text_of(xml: &str, local: &str) -> Option<String> {
    // Properties are usually namespaced (`dc:title`, `cp:coreProperties`), so
    // match the local name after a colon or at the start of the tag.
    let candidates = [
        format!(":{local}>"),
        format!(":{local} "),
        format!("<{local}>"),
        format!("<{local} "),
    ];
    for c in candidates {
        let Some(pos) = xml.find(&c) else { continue };
        let Some(rel) = xml[pos..].find('>') else {
            continue;
        };
        let after = pos + rel + 1;
        let Some(end_rel) = xml[after..].find("</") else {
            continue;
        };
        let text = xml[after..after + end_rel].trim();
        if !text.is_empty() {
            return Some(unescape(text));
        }
    }
    None
}

fn unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn probe_zip(path: &Path, f: &mut DocFacts) {
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return;
    };
    let names: Vec<String> = zip
        .file_names()
        .filter_map(|n| n.ok())
        .map(|s| s.to_string())
        .collect();
    for name in &names {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with("vbaproject.bin")
            || (lower.starts_with("basic/")
                && lower.ends_with(".xml")
                && !lower.ends_with("script-lc.xml")
                && !lower.ends_with("dialog-lc.xml"))
        {
            f.macros = true;
        }
        if lower.starts_with("_xmlsignatures/sig") || lower == "meta-inf/documentsignatures.xml" {
            f.signatures += 1;
        }
        if lower.ends_with(".rels") {
            if let Ok(mut e) = zip.by_name(name) {
                if e.size() <= 2 << 20 {
                    let mut xml = String::new();
                    if e.take(2 << 20).read_to_string(&mut xml).is_ok() {
                        f.external_links += xml
                            .split("<Relationship ")
                            .skip(1)
                            .filter(|r| {
                                r.contains("TargetMode=\"External\"") && !r.contains("/hyperlink\"")
                            })
                            .count() as u32;
                    }
                }
            }
        }
    }
}

fn probe_ole(path: &Path, ext: &str, f: &mut DocFacts) {
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    let Ok(c) = cfb::CompoundFile::open(file) else {
        return;
    };
    if c.is_stream("/EncryptionInfo") && c.is_stream("/EncryptedPackage") {
        f.encrypted = true;
        return;
    }
    if c.is_storage("/_VBA_PROJECT_CUR") || c.is_storage("/Macros") {
        f.macros = true;
    }
    if !matches!(ext, "doc" | "xls" | "ppt") {
        f.old_format = true;
    }
    for p in [
        "/_xmlsignatures",
        "/_signatures",
        "/\u{5}DigitalSignature",
        "/MsoDigitalSignature",
    ] {
        if c.exists(p) {
            f.signatures += 1;
        }
    }
}

fn probe_pdf(file: &mut std::fs::File, f: &mut DocFacts) {
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let tail_len = len.min(1 << 20);
    if tail_len == 0 {
        return;
    }
    if file.seek(SeekFrom::End(-(tail_len as i64))).is_err() {
        return;
    }
    let mut tail = Vec::with_capacity(tail_len as usize);
    if file.take(tail_len).read_to_end(&mut tail).is_err() {
        return;
    }
    if tail.windows(8).any(|w| w == b"/Encrypt") {
        f.encrypted = true;
    }
    f.signatures += tail.windows(10).filter(|w| *w == b"/ByteRange").count() as u32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn xml_text_and_unescape() {
        let xml = "<cp:coreProperties><dc:title>A &amp; B</dc:title><dc:creator>张三</dc:creator></cp:coreProperties>";
        assert_eq!(xml_text_of(xml, "title").as_deref(), Some("A & B"));
        assert_eq!(xml_text_of(xml, "creator").as_deref(), Some("张三"));
        assert_eq!(xml_text_of(xml, "missing"), None);
    }

    #[test]
    fn old_format_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.xls");
        std::fs::write(&p, b"not really a file").unwrap();
        let f = probe(&p, "xls");
        assert!(f.old_format);
    }

    #[test]
    fn zip_macros_and_external_links() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.docx");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&p).unwrap());
        let opt = zip::write::SimpleFileOptions::default();
        z.start_file("word/document.xml", opt).unwrap();
        z.write_all(b"<w:document/>").unwrap();
        z.start_file("word/_rels/document.xml.rels", opt).unwrap();
        z.write_all(br#"<Relationships><Relationship Id="r1" Target="file:///C:/x.xlsx" TargetMode="External"/><Relationship Id="r2" Type="http://x/hyperlink" Target="https://x" TargetMode="External"/></Relationships>"#).unwrap();
        z.start_file("word/vbaProject.bin", opt).unwrap();
        z.write_all(b"x").unwrap();
        z.start_file("_xmlsignatures/sig1.xml", opt).unwrap();
        z.write_all(b"<Signature/>").unwrap();
        z.finish().unwrap();
        let f = probe(&p, "docx");
        assert!(f.macros);
        assert_eq!(f.external_links, 1);
        assert_eq!(f.signatures, 1);
    }

    #[test]
    fn flags_from_bounded_body_scan() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.docx");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&p).unwrap());
        let opt = zip::write::SimpleFileOptions::default();
        z.start_file("word/document.xml", opt).unwrap();
        z.write_all(br#"<w:document><w:ins/><w:vanish/><w:altChunk/></w:document>"#)
            .unwrap();
        z.start_file("word/comments.xml", opt).unwrap();
        z.write_all(b"<comments/>").unwrap();
        z.start_file("word/embeddings/ole1.bin", opt).unwrap();
        z.write_all(b"x").unwrap();
        z.finish().unwrap();
        let (_props, flags) = props_and_flags(&p, "docx");
        assert!(flags.has_comments);
        assert!(flags.has_revisions);
        assert!(flags.has_hidden_text);
        assert!(flags.has_embedded);
        assert!(flags.partial);
    }
}
