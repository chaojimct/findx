//! Lightweight metadata extraction for archive formats.
//!
//! Everything here is best-effort: a malformed manifest must not fail the
//! archive listing or preview.

use std::io::Cursor;
use std::panic::AssertUnwindSafe;

use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::read_zip_name;

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ArchiveMetadata {
    /// Android package / .NET id / MSIX Identity Name / bundle id.
    #[serde(default)]
    pub package: Option<String>,
    /// versionName / nuspec version / MSIX Version / CFBundleShortVersionString.
    #[serde(default)]
    pub version: Option<String>,
    /// app label / EPUB title / DisplayName.
    #[serde(default)]
    pub app_name: Option<String>,
    /// Extra human-readable rows shown in the preview header.
    #[serde(default)]
    pub fields: Vec<(String, String)>,
}

impl ArchiveMetadata {
    fn field(mut self, key: &str, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.trim().is_empty() {
            self.fields.push((key.to_string(), value));
        }
        self
    }
}

pub(crate) fn extract(
    zip: &mut ZipArchive<std::fs::File>,
    format: &str,
) -> Result<ArchiveMetadata, String> {
    match format {
        "APK" => apk(zip),
        "JAR" => jar(zip),
        "EPUB" => epub(zip),
        "MSIX" | "APPX" => msix(zip),
        "IPA" => ipa(zip),
        "NUPKG" => nupkg(zip),
        _ => Ok(ArchiveMetadata::default()),
    }
}

fn apk(zip: &mut ZipArchive<std::fs::File>) -> Result<ArchiveMetadata, String> {
    let manifest = read_zip_name(zip, "AndroidManifest.xml", 8 << 20)?;
    let arsc = read_zip_name(zip, "resources.arsc", 64 << 20).unwrap_or_default();
    let decoded = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let decoder = abxml::decoder::Decoder::from_buffer(&arsc)?;
        decoder.xml_visitor(&manifest)?.into_string()
    }))
    .map_err(|_| "AXML 解析崩溃".to_string())?
    .map_err(|e| format!("AXML 解析失败: {e}"))?;
    Ok(parse_apk_xml(&decoded))
}

fn parse_apk_xml(xml: &str) -> ArchiveMetadata {
    let mut meta = ArchiveMetadata::default();
    let mut permissions: Vec<String> = Vec::new();
    let mut activities: Vec<String> = Vec::new();
    let mut min_sdk = String::new();
    let mut target_sdk = String::new();
    let mut label = None;
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let tag = e.local_name().as_ref().to_string();
                let mut attrs: Vec<(String, String)> = Vec::new();
                for attr in e.attributes().flatten() {
                    let key = attr.key.local_name().as_ref().to_string();
                    let val = attr.value.to_string();
                    attrs.push((key, val));
                }
                let get = |k: &str| {
                    attrs
                        .iter()
                        .find(|(key, _)| key == k)
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default()
                };
                match tag.as_str() {
                    "manifest" => {
                        let pkg = get("package");
                        if !pkg.is_empty() {
                            meta.package = Some(pkg);
                        }
                        let vn = get("versionName");
                        if !vn.is_empty() {
                            meta.version = Some(vn);
                        }
                        let vc = get("versionCode");
                        if !vc.is_empty() {
                            meta.fields.push(("versionCode".into(), vc));
                        }
                    }
                    "uses-sdk" => {
                        min_sdk = get("minSdkVersion");
                        target_sdk = get("targetSdkVersion");
                    }
                    "application" => {
                        let l = get("label");
                        if !l.is_empty() && !l.starts_with('@') {
                            label = Some(l);
                        }
                    }
                    "uses-permission" => {
                        let n = get("name");
                        if !n.is_empty() && !permissions.contains(&n) {
                            permissions.push(n);
                        }
                    }
                    "activity" | "activity-alias" => {
                        let n = get("name");
                        if !n.is_empty() && activities.len() < 8 && !activities.contains(&n) {
                            activities.push(n);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    meta.app_name = label;
    if !min_sdk.is_empty() || !target_sdk.is_empty() {
        meta.fields.push((
            "SDK".into(),
            format!(
                "min {} / target {}",
                if min_sdk.is_empty() { "?" } else { &min_sdk },
                if target_sdk.is_empty() {
                    "?"
                } else {
                    &target_sdk
                }
            ),
        ));
    }
    if !permissions.is_empty() {
        let mut shown = permissions.iter().take(6).cloned().collect::<Vec<_>>();
        if permissions.len() > shown.len() {
            shown.push(format!("… 共 {} 项", permissions.len()));
        }
        meta.fields.push(("权限".into(), shown.join("、")));
    }
    if !activities.is_empty() {
        meta.fields.push(("Activity".into(), activities.join("、")));
    }
    meta
}

fn jar(zip: &mut ZipArchive<std::fs::File>) -> Result<ArchiveMetadata, String> {
    let raw = read_zip_name(zip, "META-INF/MANIFEST.MF", 1 << 20)?;
    let text = String::from_utf8_lossy(&raw);
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(' ') {
            current.push_str(rest);
            continue;
        }
        if let Some((k, v)) = line.split_once(": ") {
            match k.to_ascii_lowercase().as_str() {
                "main-class" => fields.push(("Main-Class".into(), v.into())),
                "implementation-title" => fields.push(("实现".into(), v.into())),
                "implementation-version" => fields.push(("版本".into(), v.into())),
                "implementation-vendor" => fields.push(("厂商".into(), v.into())),
                _ => {}
            }
            current = v.into();
        }
    }
    let mut meta = ArchiveMetadata::default();
    for (k, v) in &fields {
        if k == "实现" {
            meta.app_name = Some(v.clone());
        } else if k == "版本" {
            meta.version = Some(v.clone());
        }
    }
    meta.fields = fields;
    Ok(meta)
}

fn epub(zip: &mut ZipArchive<std::fs::File>) -> Result<ArchiveMetadata, String> {
    let container = read_zip_name(zip, "META-INF/container.xml", 1 << 20)?;
    let container = String::from_utf8_lossy(&container).into_owned();
    let opf_path = first_attr(&container, "rootfile", "full-path")
        .ok_or_else(|| "EPUB 缺少 rootfile".to_string())?;
    let opf = read_zip_name(zip, &opf_path, 4 << 20)?;
    let opf = String::from_utf8_lossy(&opf).into_owned();
    let mut meta = ArchiveMetadata::default();
    let mut reader = Reader::from_str(&opf);
    reader.config_mut().trim_text(true);
    let mut current = String::new();
    let mut text = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                current = e.local_name().as_ref().to_string();
                text.clear();
            }
            Ok(Event::Text(t)) => {
                text.push_str(t.as_ref());
            }
            Ok(Event::End(_)) => {
                let v = text.trim().to_string();
                match current.as_str() {
                    "title" if meta.app_name.is_none() => meta.app_name = Some(v),
                    "creator" => meta.fields.push(("作者".into(), v)),
                    "language" => meta.version = Some(v),
                    _ => {}
                }
                current.clear();
                text.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    Ok(meta)
}

fn msix(zip: &mut ZipArchive<std::fs::File>) -> Result<ArchiveMetadata, String> {
    let raw = read_zip_name(zip, "AppxManifest.xml", 4 << 20)?;
    let xml = String::from_utf8_lossy(&raw).into_owned();
    let mut meta = ArchiveMetadata::default();
    let mut reader = Reader::from_str(&xml);
    reader.config_mut().trim_text(true);
    let mut in_display = false;
    let mut text = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let tag = e.local_name().as_ref().to_string();
                if tag == "Identity" {
                    for attr in e.attributes().flatten() {
                        let key = attr.key.local_name().as_ref().to_string();
                        let val = attr.value.to_string();
                        match key.as_str() {
                            "Name" => meta.package = Some(val),
                            "Version" => meta.version = Some(val),
                            "Publisher" => meta.fields.push(("Publisher".into(), val)),
                            _ => {}
                        }
                    }
                }
                in_display = tag == "DisplayName";
                text.clear();
            }
            Ok(Event::Text(t)) => {
                if in_display {
                    text.push_str(t.as_ref());
                }
            }
            Ok(Event::End(_)) => {
                if in_display && meta.app_name.is_none() {
                    let v = text.trim().to_string();
                    if !v.is_empty() {
                        meta.app_name = Some(v);
                    }
                }
                in_display = false;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    Ok(meta)
}

fn ipa(zip: &mut ZipArchive<std::fs::File>) -> Result<ArchiveMetadata, String> {
    let name = zip
        .file_names()
        .filter_map(|n| n.ok())
        .map(|n| n.into_owned())
        .find(|n| n.starts_with("Payload/") && n.ends_with(".app/Info.plist"))
        .ok_or_else(|| "IPA 缺少 Info.plist".to_string())?;
    let raw = read_zip_name(zip, &name, 4 << 20)?;
    let value = plist::Value::from_reader(Cursor::new(raw))
        .map_err(|e| format!("Info.plist 解析失败: {e}"))?;
    let dict = value.as_dictionary().ok_or("Info.plist 根不是字典")?;
    let get = |k: &str| dict.get(k).and_then(|v| v.as_string()).map(str::to_string);
    let mut meta = ArchiveMetadata::default();
    meta.package = get("CFBundleIdentifier");
    meta.version = get("CFBundleShortVersionString");
    meta.app_name = get("CFBundleDisplayName").or_else(|| get("CFBundleName"));
    if let Some(v) = get("CFBundleVersion") {
        meta.fields.push(("Build".into(), v));
    }
    if let Some(v) = get("MinimumOSVersion") {
        meta.fields.push(("最低 iOS".into(), v));
    }
    Ok(meta)
}

fn nupkg(zip: &mut ZipArchive<std::fs::File>) -> Result<ArchiveMetadata, String> {
    let name = zip
        .file_names()
        .filter_map(|n| n.ok())
        .map(|n| n.into_owned())
        .find(|n| n.ends_with(".nuspec"))
        .ok_or_else(|| "nupkg 缺少 nuspec".to_string())?;
    let raw = read_zip_name(zip, &name, 2 << 20)?;
    let xml = String::from_utf8_lossy(&raw).into_owned();
    let mut meta = ArchiveMetadata::default();
    let mut reader = Reader::from_str(&xml);
    reader.config_mut().trim_text(true);
    let mut current = String::new();
    let mut text = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                current = e.local_name().as_ref().to_string();
                text.clear();
            }
            Ok(Event::Text(t)) => {
                text.push_str(t.as_ref());
            }
            Ok(Event::End(_)) => {
                let v = text.trim().to_string();
                match current.as_str() {
                    "id" => meta.package = Some(v),
                    "version" => meta.version = Some(v),
                    "authors" => meta.app_name = Some(v),
                    _ => {}
                }
                current.clear();
                text.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    Ok(meta)
}

fn first_attr(xml: &str, tag: &str, key: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == tag {
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == key {
                            return Some(attr.value.to_string());
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_plain_manifest_xml() {
        let xml = r#"<manifest package="com.example.app" android:versionName="1.2.3" android:versionCode="123" xmlns:android="http://schemas.android.com/apk/res/android"><uses-sdk android:minSdkVersion="24" android:targetSdkVersion="34"/><uses-permission android:name="android.permission.INTERNET"/><application android:label="Demo"><activity android:name=".MainActivity"/></application></manifest>"#;
        let m = parse_apk_xml(xml);
        assert_eq!(m.package.as_deref(), Some("com.example.app"));
        assert_eq!(m.version.as_deref(), Some("1.2.3"));
        assert_eq!(m.app_name.as_deref(), Some("Demo"));
        assert!(m.fields.iter().any(|(k, _)| k == "权限"));
        assert!(m.fields.iter().any(|(k, _)| k == "Activity"));
    }

    #[test]
    fn parses_jar_manifest() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.jar");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&p).unwrap());
        z.start_file(
            "META-INF/MANIFEST.MF",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        use std::io::Write;
        z.write_all(b"Manifest-Version: 1.0\r\nMain-Class: com.example.Main\r\nImplementation-Version: 9.1\r\n\r\n")
            .unwrap();
        z.finish().unwrap();
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&p).unwrap()).unwrap();
        let m = jar(&mut archive).unwrap();
        assert_eq!(m.version.as_deref(), Some("9.1"));
        assert!(m
            .fields
            .iter()
            .any(|(k, v)| k == "Main-Class" && v == "com.example.Main"));
    }
}
