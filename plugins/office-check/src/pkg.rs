//! The Open Packaging layer both formats share: the zip, `[Content_Types].xml`
//! and the `.rels` parts.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read};

use crate::xml::{self, Node};
use crate::{Problem, Severity};

/// Largest single part read; a bigger one is reported, not inflated.
const MAX_PART_BYTES: u64 = 128 * 1024 * 1024;
/// Largest total inflated size, against a zip bomb.
const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

pub struct Package {
    /// Part name (no leading slash) to its bytes.
    pub parts: BTreeMap<String, Vec<u8>>,
    /// Default content types by lower-case extension.
    defaults: BTreeMap<String, String>,
    /// Override content types by lower-case part name, no leading slash.
    overrides: BTreeMap<String, String>,
}

pub struct Rel {
    pub id: String,
    pub kind: String,
    /// The target resolved to a part name, or the raw target when external.
    pub target: String,
    pub external: bool,
}

impl Package {
    /// Opens the zip and reads every part. `Err` is a problem that stops
    /// the check: the file is not a package at all.
    pub fn open(bytes: &[u8], problems: &mut Vec<Problem>) -> Result<Package, Problem> {
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| {
            Problem::new(
                Severity::Breaks,
                "file",
                format!("not a valid zip package: {e}"),
            )
            .fix("write the file with a library that produces Office files, or rebuild it")
        })?;
        let mut parts = BTreeMap::new();
        let mut total = 0u64;
        for i in 0..zip.len() {
            let mut entry = match zip.by_index(i) {
                Ok(e) => e,
                Err(e) => {
                    problems.push(Problem::new(
                        Severity::Breaks,
                        "file",
                        format!("a zip entry cannot be read: {e}"),
                    ));
                    continue;
                }
            };
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().trim_start_matches('/').replace('\\', "/");
            if entry.size() > MAX_PART_BYTES
                || total.saturating_add(entry.size()) > MAX_TOTAL_BYTES
            {
                return Err(Problem::new(
                    Severity::Check,
                    name,
                    "this part is too large to check",
                ));
            }
            let cap = (entry.size() as usize).min(1024 * 1024);
            let mut buf = Vec::with_capacity(cap);
            if let Err(e) = (&mut entry).take(MAX_PART_BYTES + 1).read_to_end(&mut buf) {
                problems.push(Problem::new(
                    Severity::Breaks,
                    name,
                    format!("this part cannot be decompressed: {e}"),
                ));
                continue;
            }
            if buf.len() as u64 > MAX_PART_BYTES
                || total.saturating_add(buf.len() as u64) > MAX_TOTAL_BYTES
            {
                return Err(Problem::new(
                    Severity::Check,
                    name,
                    "this part is too large to check",
                ));
            }
            total = total.saturating_add(buf.len() as u64);
            parts.insert(name, buf);
        }
        let mut pkg = Package {
            parts,
            defaults: BTreeMap::new(),
            overrides: BTreeMap::new(),
        };
        let Some(ct) = pkg.part("[Content_Types].xml") else {
            return Err(Problem::new(
                Severity::Breaks,
                "[Content_Types].xml",
                "the package has no [Content_Types].xml, so it is not an Office file",
            ));
        };
        match xml::parse(ct) {
            Ok(root) => {
                for n in root.elems() {
                    match n.local() {
                        "Default" => {
                            if let (Some(e), Some(t)) = (n.attr("Extension"), n.attr("ContentType"))
                            {
                                pkg.defaults.insert(e.to_ascii_lowercase(), t.to_string());
                            }
                        }
                        "Override" => {
                            if let (Some(p), Some(t)) = (n.attr("PartName"), n.attr("ContentType"))
                            {
                                pkg.overrides.insert(
                                    p.trim_start_matches('/').to_ascii_lowercase(),
                                    t.to_string(),
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
            Err(e) => {
                return Err(Problem::new(
                    Severity::Breaks,
                    "[Content_Types].xml",
                    format!("not well-formed XML: {e}"),
                ))
            }
        }
        // An override naming a part that is not there makes Word and Excel
        // refuse the file.
        let names: BTreeSet<String> = pkg.parts.keys().map(|k| k.to_ascii_lowercase()).collect();
        for p in pkg.overrides.keys() {
            if !names.contains(p) {
                problems.push(
                    Problem::new(
                        Severity::Breaks,
                        "[Content_Types].xml",
                        format!("declares a part /{p} that the package does not contain"),
                    )
                    .fix("remove the Override, or add the part"),
                );
            }
        }
        Ok(pkg)
    }

    pub fn part(&self, name: &str) -> Option<&[u8]> {
        if let Some(b) = self.parts.get(name) {
            return Some(b);
        }
        let lower = name.to_ascii_lowercase();
        self.parts
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_slice())
    }

    /// The part's content type, from its Override or its extension's Default.
    pub fn content_type(&self, name: &str) -> Option<&str> {
        let lower = name.trim_start_matches('/').to_ascii_lowercase();
        if let Some(t) = self.overrides.get(&lower) {
            return Some(t);
        }
        let ext = lower.rsplit('.').next()?;
        self.defaults.get(ext).map(String::as_str)
    }

    /// Parses an XML part, reporting a parse failure as a breaking problem.
    pub fn xml(&self, name: &str, problems: &mut Vec<Problem>) -> Option<Node> {
        let bytes = self.part(name)?;
        if let Some(p) = encoding_problem(name, bytes) {
            problems.push(p);
            return None;
        }
        let decoded = decode_utf16_if_bom(bytes);
        let xml_bytes = decoded.as_deref().unwrap_or(bytes);
        match xml::parse(xml_bytes) {
            Ok(n) => Some(n),
            Err(e) => {
                problems.push(
                    Problem::new(Severity::Breaks, name, format!("not well-formed XML: {e}"))
                        .fix("the XML must be rebuilt; escape &, < and > in text"),
                );
                None
            }
        }
    }

    /// Every XML and .rels part must be well-formed; reports those that are
    /// not and are not otherwise parsed.
    pub fn check_all_xml(&self, skip: &BTreeSet<String>, problems: &mut Vec<Problem>) {
        for (name, bytes) in &self.parts {
            let lower = name.to_ascii_lowercase();
            if skip.contains(&lower) || !(lower.ends_with(".xml") || lower.ends_with(".rels")) {
                continue;
            }
            if let Some(p) = encoding_problem(name, bytes) {
                problems.push(p);
            } else {
                let decoded = decode_utf16_if_bom(bytes);
                let xml_bytes = decoded.as_deref().unwrap_or(bytes);
                if let Err(e) = xml::parse(xml_bytes) {
                    problems.push(Problem::new(
                        Severity::Breaks,
                        name.clone(),
                        format!("not well-formed XML: {e}"),
                    ));
                }
            }
        }
    }

    /// The relationships of `source` (a part name; "" for the package),
    /// with each target resolved against the source's folder. A target
    /// that is missing, or has no content type, is reported.
    pub fn rels(&self, source: &str, problems: &mut Vec<Problem>) -> Vec<Rel> {
        let (dir, file) = match source.rfind('/') {
            Some(i) => (&source[..i + 1], &source[i + 1..]),
            None => ("", source),
        };
        let rels_name = format!("{dir}_rels/{file}.rels");
        let Some(root) = self.xml(&rels_name, problems) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for r in root.elems().filter(|n| n.local() == "Relationship") {
            let id = r.attr("Id").unwrap_or_default().to_string();
            let kind = r.attr("Type").unwrap_or_default().to_string();
            let raw = r.attr("Target").unwrap_or_default();
            let external = r.attr("TargetMode") == Some("External");
            let target = if external {
                raw.to_string()
            } else {
                resolve(dir, raw)
            };
            if !external {
                if self.part(&target).is_none() {
                    problems.push(
                        Problem::new(
                            Severity::Breaks,
                            rels_name.clone(),
                            format!("relationship {id} points to /{target}, which is not in the package"),
                        )
                        .fix("remove the relationship or add the part"),
                    );
                } else if self.content_type(&target).is_none() {
                    problems.push(
                        Problem::new(
                            Severity::Breaks,
                            "[Content_Types].xml",
                            format!("/{target} has no content type"),
                        )
                        .fix("add an Override for the part, or a Default for its extension"),
                    );
                }
            }
            out.push(Rel {
                id,
                kind,
                target,
                external,
            });
        }
        out
    }
}

/// A part that is not valid UTF-8 (and is not UTF-16 with its byte-order
/// mark) is refused: Word calls the file corrupt. The usual cause is a
/// script that wrote the XML in the system's code page, as Windows
/// PowerShell 5.1's `Set-Content` and `Out-File` do.
fn encoding_problem(name: &str, bytes: &[u8]) -> Option<Problem> {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return None;
    }
    let err = std::str::from_utf8(bytes).err()?;
    let at = err.valid_up_to();
    let before = String::from_utf8_lossy(&bytes[at.saturating_sub(40)..at]).into_owned();
    let before = before.rsplit('>').next().unwrap_or("").trim().to_string();
    Some(
        Problem::new(
            Severity::Breaks,
            name.to_string(),
            format!(
                "not valid UTF-8 at byte {at}{}: the XML was saved in another encoding",
                if before.is_empty() {
                    String::new()
                } else {
                    format!(" (after \"{before}\")")
                }
            ),
        )
        .fix(
            "write the part as UTF-8; in PowerShell use [IO.File]::WriteAllText(path, text, \
             [Text.UTF8Encoding]::new($false)), not Set-Content or Out-File",
        ),
    )
}

fn decode_utf16_if_bom(bytes: &[u8]) -> Option<Vec<u8>> {
    let (rest, le) = if let Some(r) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        (r, true)
    } else if let Some(r) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        (r, false)
    } else {
        return None;
    };
    let units = rest.chunks_exact(2).map(|c| {
        if le {
            u16::from_le_bytes([c[0], c[1]])
        } else {
            u16::from_be_bytes([c[0], c[1]])
        }
    });
    let text: String = char::decode_utf16(units)
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .collect();
    Some(text.into_bytes())
}

fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Resolves a relationship target against the source part's folder.
fn resolve(dir: &str, target: &str) -> String {
    let target = percent_decode(target);
    let joined = if let Some(abs) = target.strip_prefix('/') {
        abs.to_string()
    } else {
        format!("{dir}{target}")
    };
    let mut segs: Vec<&str> = Vec::new();
    for s in joined.split('/') {
        match s {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            s => segs.push(s),
        }
    }
    segs.join("/")
}

/// The relationship type's last path segment (`worksheet`, `styles`).
pub fn rel_kind(kind: &str) -> &str {
    kind.rsplit('/').next().unwrap_or(kind)
}

#[cfg(test)]
mod tests {
    use super::resolve;

    #[test]
    fn resolves_relative_and_absolute_targets() {
        assert_eq!(
            resolve("xl/", "worksheets/sheet1.xml"),
            "xl/worksheets/sheet1.xml"
        );
        assert_eq!(
            resolve("xl/worksheets/", "../tables/table1.xml"),
            "xl/tables/table1.xml"
        );
        assert_eq!(resolve("xl/", "/xl/styles.xml"), "xl/styles.xml");
        assert_eq!(
            resolve("xl/", "media/my%20image.png"),
            "xl/media/my image.png"
        );
    }
}
