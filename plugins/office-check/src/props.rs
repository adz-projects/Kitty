//! The document-properties parts (`docProps/core.xml`, `docProps/app.xml`),
//! which Word and Excel validate strictly: tested, each of a wrong root
//! namespace, an element the schema does not have, a date without
//! `xsi:type="dcterms:W3CDTF"` or not in that format, and a count or flag
//! that is not a number or boolean makes both refuse the file. Scripts that
//! write a package by hand get these wrong (one benchmark document was
//! refused for `app.xml`'s namespace alone).

use std::collections::{BTreeMap, BTreeSet};

use crate::pkg::{rel_kind, Package, Rel};
use crate::xml::{self, Node};
use crate::{Problem, Severity};

const CORE_NS: &str = "http://schemas.openxmlformats.org/package/2006/metadata/core-properties";
const DC_NS: &str = "http://purl.org/dc/elements/1.1/";
const DCTERMS_NS: &str = "http://purl.org/dc/terms/";
const XSI_NS: &str = "http://www.w3.org/2001/XMLSchema-instance";
const APP_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/extended-properties";

const CORE_ELEMENTS: &[(&str, &str)] = &[
    (DC_NS, "title"),
    (DC_NS, "subject"),
    (DC_NS, "creator"),
    (DC_NS, "description"),
    (DC_NS, "language"),
    (DC_NS, "identifier"),
    (CORE_NS, "keywords"),
    (CORE_NS, "category"),
    (CORE_NS, "contentStatus"),
    (CORE_NS, "contentType"),
    (CORE_NS, "lastModifiedBy"),
    (CORE_NS, "lastPrinted"),
    (CORE_NS, "revision"),
    (CORE_NS, "version"),
    (DCTERMS_NS, "created"),
    (DCTERMS_NS, "modified"),
];

const APP_INTEGERS: &[&str] = &[
    "Pages",
    "Words",
    "Characters",
    "Lines",
    "Paragraphs",
    "Slides",
    "Notes",
    "TotalTime",
    "HiddenSlides",
    "MMClips",
    "CharactersWithSpaces",
    "DocSecurity",
];
const APP_BOOLEANS: &[&str] = &[
    "ScaleCrop",
    "LinksUpToDate",
    "SharedDoc",
    "HyperlinksChanged",
];
const APP_OTHERS: &[&str] = &[
    "Template",
    "Manager",
    "Company",
    "PresentationFormat",
    "HeadingPairs",
    "TitlesOfParts",
    "HyperlinkBase",
    "HLinks",
    "DigSig",
    "Application",
    "AppVersion",
];

pub fn check(
    pkg: &Package,
    root_rels: &[Rel],
    parsed: &mut BTreeSet<String>,
    problems: &mut Vec<Problem>,
) {
    for rel in root_rels.iter().filter(|r| !r.external) {
        let kind = rel_kind(&rel.kind);
        if kind != "core-properties" && kind != "extended-properties" {
            continue;
        }
        parsed.insert(rel.target.to_ascii_lowercase());
        let Some(root) = pkg.xml(&rel.target, problems) else {
            continue;
        };
        if kind == "core-properties" {
            core(&rel.target, &root, problems);
        } else {
            app(&rel.target, &root, problems);
        }
    }
}

/// Prefix → namespace, from the element's own declarations over its root's.
fn namespaces<'a>(root: &'a Node, node: &'a Node) -> BTreeMap<&'a str, &'a str> {
    let mut map = BTreeMap::new();
    for n in [root, node] {
        for (k, v) in &n.attrs {
            if k == "xmlns" {
                map.insert("", v.as_str());
            } else if let Some(p) = k.strip_prefix("xmlns:") {
                map.insert(p, v.as_str());
            }
        }
    }
    map
}

fn ns_of<'a>(map: &BTreeMap<&'a str, &'a str>, qualified: &str) -> &'a str {
    let prefix = qualified.split_once(':').map(|(p, _)| p).unwrap_or("");
    map.get(prefix).copied().unwrap_or("")
}

fn wrong(part: &str, what: String, fix: &str) -> Problem {
    Problem::new(Severity::Breaks, part.to_string(), what).fix(fix.to_string())
}

fn core(part: &str, root: &Node, problems: &mut Vec<Problem>) {
    let ns = namespaces(root, root);
    if root.local() != "coreProperties" || ns_of(&ns, &root.name) != CORE_NS {
        problems.push(wrong(
            part,
            format!(
                "the root is <{}> in namespace \"{}\", not <cp:coreProperties> in {CORE_NS}",
                root.name,
                ns_of(&ns, &root.name)
            ),
            "write the core properties in their own namespace, or leave the part out",
        ));
        return;
    }
    for el in root.elems() {
        let map = namespaces(root, el);
        let uri = ns_of(&map, &el.name);
        if !CORE_ELEMENTS.contains(&(uri, el.local())) {
            problems.push(wrong(
                part,
                format!("<{}> is not a core property", el.name),
                "use only dc:title, dc:subject, dc:creator, cp:keywords, dc:description, cp:lastModifiedBy, dcterms:created, dcterms:modified and the other schema properties",
            ));
            continue;
        }
        if uri == DCTERMS_NS {
            let typed = el.attrs.iter().any(|(k, v)| {
                xml::local(k) == "type" && ns_of(&map, k) == XSI_NS && xml::local(v) == "W3CDTF"
            });
            if !typed {
                problems.push(wrong(
                    part,
                    format!("<{}> has no xsi:type=\"dcterms:W3CDTF\"", el.name),
                    "write dates as <dcterms:created xsi:type=\"dcterms:W3CDTF\">2025-06-27T10:00:00Z</dcterms:created>",
                ));
            } else if !is_w3cdtf(el.text().trim()) {
                problems.push(wrong(
                    part,
                    format!(
                        "<{}> holds \"{}\", which is not a W3C date",
                        el.name,
                        el.text().trim()
                    ),
                    "write the date as 2025-06-27 or 2025-06-27T10:00:00Z",
                ));
            }
        }
    }
}

fn app(part: &str, root: &Node, problems: &mut Vec<Problem>) {
    let ns = namespaces(root, root);
    if root.local() != "Properties" || ns_of(&ns, &root.name) != APP_NS {
        problems.push(wrong(
            part,
            format!(
                "the root is <{}> in namespace \"{}\", not <Properties> in {APP_NS}",
                root.name,
                ns_of(&ns, &root.name)
            ),
            "use xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\", or leave the part out",
        ));
        return;
    }
    for el in root.elems() {
        let name = el.local();
        let value = el.text();
        let value = value.trim();
        if APP_INTEGERS.contains(&name) {
            if value.parse::<i64>().is_err() {
                problems.push(wrong(
                    part,
                    format!("<{name}> holds \"{value}\", which is not a whole number"),
                    "write a whole number, or leave the element out",
                ));
            }
        } else if APP_BOOLEANS.contains(&name) {
            if !matches!(value, "true" | "false" | "1" | "0") {
                problems.push(wrong(
                    part,
                    format!("<{name}> holds \"{value}\", which is not true or false"),
                    "write true or false, or leave the element out",
                ));
            }
        } else if !APP_OTHERS.contains(&name) {
            problems.push(wrong(
                part,
                format!("<{name}> is not an extended property"),
                "leave it out (the author is dc:creator in docProps/core.xml)",
            ));
        }
    }
}

/// `YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or that with `Thh:mm[:ss[.s]]` and a
/// zone (`Z` or `±hh:mm`).
fn is_w3cdtf(s: &str) -> bool {
    let digits = |t: &str, n: usize| t.len() == n && t.bytes().all(|b| b.is_ascii_digit());
    let (date, time) = match s.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let parts: Vec<&str> = date.split('-').collect();
    let date_ok = match parts.as_slice() {
        [y] => digits(y, 4),
        [y, m] => digits(y, 4) && digits(m, 2),
        [y, m, d] => digits(y, 4) && digits(m, 2) && digits(d, 2),
        _ => false,
    };
    if !date_ok {
        return false;
    }
    let Some(time) = time else { return true };
    if parts.len() != 3 {
        return false;
    }
    let (clock, zone) = if let Some(c) = time.strip_suffix('Z') {
        (c, "Z")
    } else if let Some(i) = time.rfind(['+', '-']) {
        (&time[..i], &time[i..])
    } else {
        return false;
    };
    let zone_ok = zone == "Z" || {
        let z = &zone[1..];
        z.len() == 5 && digits(&z[..2], 2) && &z[2..3] == ":" && digits(&z[3..], 2)
    };
    let c: Vec<&str> = clock.split(':').collect();
    let clock_ok = match c.as_slice() {
        [h, m] => digits(h, 2) && digits(m, 2),
        [h, m, sec] => {
            let (whole, frac) = sec.split_once('.').unwrap_or((sec, "0"));
            digits(h, 2)
                && digits(m, 2)
                && digits(whole, 2)
                && !frac.is_empty()
                && frac.bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
    };
    zone_ok && clock_ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problems_for(core_or_app: &str, xml_text: &str) -> Vec<Problem> {
        let root = xml::parse(xml_text.as_bytes()).unwrap();
        let mut p = Vec::new();
        if core_or_app == "core" {
            core("docProps/core.xml", &root, &mut p);
        } else {
            app("docProps/app.xml", &root, &mut p);
        }
        p
    }

    const CORE: &str = r#"xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:dcterms="http://purl.org/dc/terms/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance""#;

    #[test]
    fn the_core_properties_word_and_excel_refuse() {
        let ok = format!(
            r#"<cp:coreProperties {CORE}><dc:title>T</dc:title><dcterms:created xsi:type="dcterms:W3CDTF">2025-06-27T10:00:00Z</dcterms:created><dcterms:modified xsi:type="dcterms:W3CDTF">2025-06-27</dcterms:modified></cp:coreProperties>"#
        );
        assert!(
            problems_for("core", &ok).is_empty(),
            "{:?}",
            problems_for("core", &ok)
        );
        for bad in [
            format!(
                r#"<cp:coreProperties {CORE}><dcterms:created>2025-06-27T10:00:00Z</dcterms:created></cp:coreProperties>"#
            ),
            format!(
                r#"<cp:coreProperties {CORE}><dcterms:created xsi:type="dcterms:W3CDTF">June 27</dcterms:created></cp:coreProperties>"#
            ),
            format!(r#"<cp:coreProperties {CORE}><cp:author>me</cp:author></cp:coreProperties>"#),
            r#"<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/core-properties"/>"#
                .to_string(),
        ] {
            assert_eq!(problems_for("core", &bad).len(), 1, "{bad}");
        }
    }

    #[test]
    fn the_extended_properties_word_and_excel_refuse() {
        let ns =
            r#"xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties""#;
        let ok = format!(
            r#"<Properties {ns}><Application>Kitty</Application><Pages>3</Pages><ScaleCrop>false</ScaleCrop></Properties>"#
        );
        assert!(problems_for("app", &ok).is_empty());
        for bad in [
            r#"<Properties xmlns="http://schemas.openxmlformats.org/extended-properties"><Application>X</Application></Properties>"#.to_string(),
            format!(r#"<Properties {ns}><Pages>three</Pages></Properties>"#),
            format!(r#"<Properties {ns}><ScaleCrop>no</ScaleCrop></Properties>"#),
            format!(r#"<Properties {ns}><Author>X</Author></Properties>"#),
        ] {
            assert_eq!(problems_for("app", &bad).len(), 1, "{bad}");
        }
    }

    #[test]
    fn w3c_dates() {
        for ok in [
            "2025",
            "2025-06",
            "2025-06-27",
            "2025-06-27T10:00Z",
            "2025-06-27T10:00:00.5+02:00",
        ] {
            assert!(is_w3cdtf(ok), "{ok}");
        }
        for bad in [
            "June 27",
            "2025-6-27",
            "2025-06-27T10:00:00",
            "2025-06T10:00Z",
        ] {
            assert!(!is_w3cdtf(bad), "{bad}");
        }
    }
}
