//! OCR text from images embedded in OOXML packages (`word/media`, `ppt/media`,
//! `xl/media`).
//!
//! The OCR engine is optional and already used for standalone images and
//! scanned PDF pages. This module only adds media discovery inside Office
//! packages: bounded reading, size/pixel filters, content-hash dedupe so a
//! repeated logo is recognized once, and a small global result cache.
//!
//! It never fails the document extraction: unavailable OCR, bad images or
//! limits simply produce no text.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use sha2::{Digest, Sha256};

/// Limits for one document's embedded images.
#[derive(Clone, Copy, Debug)]
pub struct MediaLimits {
    pub max_images: usize,
    pub min_image_bytes: u64,
    pub max_image_bytes: u64,
    pub max_ocr_chars: usize,
}

impl Default for MediaLimits {
    fn default() -> Self {
        Self {
            max_images: 50,
            min_image_bytes: 8 * 1024,
            max_image_bytes: 24 * 1024 * 1024,
            max_ocr_chars: 50_000,
        }
    }
}

const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "bmp", "tif", "tiff", "webp", "gif"];
const CACHE_MAX: usize = 512;

struct Cache {
    map: HashMap<[u8; 32], Option<String>>,
    order: VecDeque<[u8; 32]>,
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

fn cache() -> &'static Mutex<Cache> {
    CACHE.get_or_init(|| {
        Mutex::new(Cache {
            map: HashMap::new(),
            order: VecDeque::new(),
        })
    })
}

fn cache_get(hash: &[u8; 32]) -> Option<Option<String>> {
    cache().lock().ok()?.map.get(hash).cloned()
}

fn cache_put(hash: [u8; 32], text: Option<String>) {
    let Ok(mut c) = cache().lock() else { return };
    if c.map.insert(hash, text).is_none() {
        c.order.push_back(hash);
    }
    while c.order.len() > CACHE_MAX {
        if let Some(old) = c.order.pop_front() {
            c.map.remove(&old);
        }
    }
}

fn image_ext(name: &str) -> Option<&str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    IMAGE_EXTS.iter().copied().find(|e| *e == ext.as_str())
}

/// OCR every plausible image part under `prefixes` and return
/// `(text, images_with_text)`.
///
/// `prefixes` are package paths such as `["word/media/"]`. Non-image parts,
/// tiny icons, huge images and duplicate bytes are skipped.
pub fn ocr_zip_media(path: &Path, prefixes: &[&str], limits: &MediaLimits) -> (String, u32) {
    if !crate::ocr::enabled() || prefixes.is_empty() || limits.max_images == 0 {
        return (String::new(), 0);
    }
    let Ok(file) = std::fs::File::open(path) else {
        return (String::new(), 0);
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return (String::new(), 0);
    };

    let mut names: Vec<String> = zip
        .file_names()
        .filter_map(|n| n.ok())
        .filter(|n| !n.contains("/_rels/") && prefixes.iter().any(|p| n.starts_with(p)))
        .filter(|n| image_ext(n.as_ref()).is_some())
        .map(|s| s.to_string())
        .collect();
    names.sort();

    let mut out = String::new();
    let mut used = 0u32;
    let mut seen = 0usize;
    for name in names {
        if seen >= limits.max_images.saturating_mul(4) || used as usize >= limits.max_images {
            break;
        }
        seen += 1;
        let Ok(entry) = zip.by_name(&name) else {
            continue;
        };
        if entry.size() < limits.min_image_bytes || entry.size() > limits.max_image_bytes {
            continue;
        }
        let mut bytes = Vec::new();
        if entry
            .take(limits.max_image_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.is_empty()
            || bytes.len() as u64 > limits.max_image_bytes
        {
            continue;
        }
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        let text = if let Some(cached) = cache_get(&hash) {
            cached
        } else {
            let text = crate::ocr::ocr_bytes(&bytes)
                .ok()
                .filter(|t| t.trim().chars().count() >= 2);
            cache_put(hash, text.clone());
            text
        };
        let Some(text) = text else { continue };
        if out.len() + text.len() > limits.max_ocr_chars {
            break;
        }
        out.push_str(&text);
        out.push('\n');
        used += 1;
    }
    (out, used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_extension_filter() {
        assert_eq!(image_ext("word/media/image1.PNG"), Some("png"));
        assert_eq!(image_ext("ppt/media/image2.jpeg"), Some("jpeg"));
        assert_eq!(image_ext("word/media/image3.emf"), None);
        assert_eq!(image_ext("word/media/noext"), None);
    }

    #[test]
    fn disabled_ocr_is_a_noop() {
        let old = crate::ocr::enabled();
        crate::ocr::set_enabled(false);
        let (text, n) = ocr_zip_media(
            Path::new("does-not-exist.docx"),
            &["word/media/"],
            &MediaLimits::default(),
        );
        assert!(text.is_empty());
        assert_eq!(n, 0);
        crate::ocr::set_enabled(old);
    }
}
