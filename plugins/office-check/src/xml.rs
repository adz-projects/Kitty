//! A small element tree over quick-xml: enough to walk an Office part and
//! check what Word and Excel check, without a schema.

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

#[derive(Debug, Default, Clone)]
pub struct Node {
    /// The qualified name, e.g. `w:pPr`.
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Child>,
}

#[derive(Debug, Clone)]
pub enum Child {
    Elem(Node),
    Text(String),
}

impl Node {
    /// The name without its namespace prefix.
    pub fn local(&self) -> &str {
        local(&self.name)
    }

    /// An attribute by local name (`w:val` and `val` both match `val`).
    pub fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| local(k) == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn elems(&self) -> impl Iterator<Item = &Node> {
        self.children.iter().filter_map(|c| match c {
            Child::Elem(n) => Some(n),
            Child::Text(_) => None,
        })
    }

    /// The first child element with this local name.
    pub fn child(&self, name: &str) -> Option<&Node> {
        self.elems().find(|n| n.local() == name)
    }

    /// Every descendant element (depth first, self excluded).
    pub fn descendants(&self) -> Vec<&Node> {
        let mut out = Vec::new();
        let mut stack: Vec<&Node> = self.elems().collect();
        stack.reverse();
        while let Some(n) = stack.pop() {
            out.push(n);
            let mut kids: Vec<&Node> = n.elems().collect();
            kids.reverse();
            stack.extend(kids);
        }
        out
    }

    /// All text below this element, concatenated.
    pub fn text(&self) -> String {
        let mut s = String::new();
        collect_text(self, &mut s);
        s
    }
}

fn collect_text(n: &Node, out: &mut String) {
    for c in &n.children {
        match c {
            Child::Text(t) => out.push_str(t),
            Child::Elem(e) => collect_text(e, out),
        }
    }
}

pub fn local(qualified: &str) -> &str {
    qualified.rsplit(':').next().unwrap_or(qualified)
}

fn start(e: &BytesStart) -> Node {
    let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
    let attrs = e
        .attributes()
        .flatten()
        .map(|a| {
            let key = String::from_utf8_lossy(a.key.as_ref()).into_owned();
            let value = a
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map(|v| v.into_owned())
                .unwrap_or_else(|_| String::from_utf8_lossy(&a.value).into_owned());
            (key, value)
        })
        .collect();
    Node {
        name,
        attrs,
        children: Vec::new(),
    }
}

/// Why an element's attributes are not well-formed, if they are not:
/// a quote inside a value (`formatCode=""$"0"`), no space between two
/// attributes (`r="1"spans="1:9"`), a value without quotes, a name given
/// twice. Excel refuses all of these; quick-xml's lenient iterator would
/// skip the bad attribute and read on.
pub fn bad_attributes(e: &BytesStart) -> Option<String> {
    let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
    for a in e.attributes() {
        if let Err(err) = a {
            return Some(format!("<{name}> has a malformed attribute ({err})"));
        }
    }
    // After a closing quote comes a space, or the end of the tag.
    let raw = e.attributes_raw();
    let mut quote: Option<u8> = None;
    let mut just_closed = false;
    for &b in raw {
        if just_closed {
            just_closed = false;
            if !b.is_ascii_whitespace() && b != b'/' {
                return Some(format!(
                    "<{name}> has two attributes with no space between them"
                ));
            }
        }
        match quote {
            Some(q) if b == q => {
                quote = None;
                just_closed = true;
            }
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None => {}
        }
    }
    None
}

/// Parses a whole part. An error means the part is not well-formed XML,
/// which Word and Excel both refuse.
pub fn parse(xml: &[u8]) -> Result<Node, String> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().check_end_names = true;
    let mut buf = Vec::new();
    let mut stack: Vec<Node> = vec![Node::default()];
    loop {
        let pos = reader.buffer_position();
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if let Some(why) = bad_attributes(&e) {
                    return Err(format!("{why} (near byte {pos})"));
                }
                stack.push(start(&e))
            }
            Ok(Event::Empty(e)) => {
                if let Some(why) = bad_attributes(&e) {
                    return Err(format!("{why} (near byte {pos})"));
                }
                let n = start(&e);
                if let Some(top) = stack.last_mut() {
                    top.children.push(Child::Elem(n));
                }
            }
            Ok(Event::End(_)) => {
                let n = stack.pop().ok_or("unbalanced end tag")?;
                match stack.last_mut() {
                    Some(top) => top.children.push(Child::Elem(n)),
                    None => return Err("unbalanced end tag".into()),
                }
            }
            Ok(Event::Text(t)) => {
                let s = t
                    .decode()
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| String::from_utf8_lossy(&t).into_owned());
                if let Some(top) = stack.last_mut() {
                    top.children.push(Child::Text(s));
                }
            }
            Ok(Event::CData(t)) => {
                if let Some(top) = stack.last_mut() {
                    top.children
                        .push(Child::Text(String::from_utf8_lossy(&t).into_owned()));
                }
            }
            // Decode entity and numeric character references (`&lt;`, `&#60;`, etc.).
            Ok(Event::GeneralRef(r)) => {
                if let Some(top) = stack.last_mut() {
                    let s = r
                        .resolve_char_ref()
                        .ok()
                        .flatten()
                        .map(String::from)
                        .unwrap_or_else(|| match r.decode().as_deref() {
                            Ok("amp") => "&".into(),
                            Ok("lt") => "<".into(),
                            Ok("gt") => ">".into(),
                            Ok("quot") => "\"".into(),
                            Ok("apos") => "'".into(),
                            _ => "&".into(),
                        });
                    top.children.push(Child::Text(s));
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => return Err(format!("{e} (near byte {pos})")),
        }
        buf.clear();
    }
    if stack.len() != 1 {
        return Err("the part ends before its elements are closed".into());
    }
    let root = stack.pop().unwrap_or_default();
    root.children
        .into_iter()
        .find_map(|c| match c {
            Child::Elem(n) => Some(n),
            Child::Text(_) => None,
        })
        .ok_or_else(|| "the part has no root element".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_elements_and_text() {
        let n = parse(br#"<a:x xmlns:a="u"><a:y v="1">hi &amp; bye</a:y><z/></a:x>"#).unwrap();
        assert_eq!(n.local(), "x");
        let y = n.child("y").unwrap();
        assert_eq!(y.attr("v"), Some("1"));
        assert_eq!(y.text(), "hi & bye");
        assert!(n.child("z").is_some());
    }

    #[test]
    fn malformed_attributes_are_an_error() {
        assert!(parse(br#"<a><n f=""$"0"/></a>"#).is_err());
        assert!(parse(br#"<a><row r="1"spans="1:9"/></a>"#).is_err());
        assert!(parse(br#"<a><n f=1/></a>"#).is_err());
        assert!(parse(br#"<a x="1" y='2'><b z="3"/></a>"#).is_ok());
    }

    #[test]
    fn mismatched_tags_are_an_error() {
        assert!(parse(b"<a><b></a></b>").is_err());
        assert!(parse(b"<a><b></b>").is_err());
    }
}
