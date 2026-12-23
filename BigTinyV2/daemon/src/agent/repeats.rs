//! What a turn's tool results have already shown the model.
//!
//! A long research turn searches a library with overlapping questions, and the
//! same items come back each time: in one measured turn 60% of the search text
//! was already in the conversation, and nothing told the model that sixteen of
//! its searches had found nothing new. So the engine keeps count:
//!
//! - an item a list result already gave this turn comes back as its id, its
//!   title and whatever differs, marked [`SHOWN_ABOVE`], while the earlier
//!   copy is still in the conversation ([`Repeats::condense`]);
//! - a search all of whose items were already returned says so;
//! - every [`TALLY_EVERY`] calls one line of facts follows a result
//!   ([`Repeats::tally`]).
//!
//! Nothing is refused, capped or paused: a search that finds new items gets no
//! note, and a result that is not a list of items passes through unchanged.
//! Not used in a cartridge run, whose stages were tuned without it.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};

/// The mark on an item the conversation already holds.
pub const SHOWN_ABOVE: &str = "shown_above";

/// Calls between two lines of facts.
pub const TALLY_EVERY: u32 = 40;

/// Searches the tally's count of new items covers.
const RECENT_SEARCHES: usize = 10;

/// A result is rewritten only if that saves at least this many bytes: short
/// lists are easier to read whole.
const MIN_SAVING: usize = 400;

/// Fields that name an item, best first: a web search numbers its results
/// from 1 each time, so its `id` says less than its `url`.
const ID_FIELDS: [&str; 9] = [
    "url", "link", "uri", "key", "uuid", "uid", "item_id", "id", "doi",
];
const TITLE_FIELDS: [&str; 3] = ["title", "name", "subject"];

/// How deep the lists are looked for: `[..]`, `{items: [..]}`,
/// `{data: {results: [..]}}`.
const MAX_DEPTH: usize = 2;

type ItemKey = (String, String);

#[derive(Debug, Clone)]
struct Seen {
    /// The item as the model knows it, over all the copies it was sent.
    item: Map<String, Value>,
    /// The results that hold those copies, by digest.
    shown_in: Vec<u64>,
}

/// One result, ready to show.
#[derive(Debug, Default)]
pub struct Condensed {
    /// The shorter text, when there is one.
    pub text: Option<String>,
    /// Items in the result, and how many this turn had not returned before.
    pub items: usize,
    pub new_items: usize,
    /// Every item, to be recorded once the result is in the conversation.
    entries: Vec<(ItemKey, Map<String, Value>, Vec<u64>)>,
}

impl Condensed {
    /// "All 10 items were already returned this turn.", for a search.
    pub fn note(&self, tool: &str) -> Option<String> {
        (is_search(tool) && self.items > 0 && self.new_items == 0).then(|| match self.items {
            1 => "\n\n[note] The one item here was already returned this turn.".to_string(),
            n => format!("\n\n[note] All {n} items were already returned this turn."),
        })
    }
}

/// See the module doc. One per turn.
#[derive(Debug, Default)]
pub struct Repeats {
    seen: HashMap<ItemKey, Seen>,
    calls: BTreeMap<String, u32>,
    total: u32,
    /// New items each recent search brought.
    recent: VecDeque<usize>,
    searches: u32,
}

/// Whether a tool searches, whichever server it is from.
pub fn is_search(tool: &str) -> bool {
    let t = tool.to_ascii_lowercase();
    ["search", "find", "query", "lookup"]
        .iter()
        .any(|w| t.contains(w))
}

fn digest(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// What the conversation holds now: a digest of every tool result in it. A
/// result that was trimmed or dropped is no longer among them.
pub fn visible(messages: &[Value]) -> HashSet<u64> {
    messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
        .filter_map(|m| m.get("content").and_then(Value::as_str))
        .map(digest)
        .collect()
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn identity(item: &Map<String, Value>) -> Option<(&'static str, String)> {
    ID_FIELDS
        .iter()
        .find_map(|f| Some((*f, scalar(item.get(*f)?)?)))
}

fn title(item: &Map<String, Value>) -> Option<(&'static str, &Value)> {
    TITLE_FIELDS.iter().find_map(|f| Some((*f, item.get(*f)?)))
}

/// `new` with everything `old` already says left out, or `None` when the two
/// are not the same item, or `old` says something `new` no longer does.
fn difference(
    old: &Map<String, Value>,
    new: &Map<String, Value>,
    id_field: &str,
) -> Option<Map<String, Value>> {
    if title(old).map(|t| t.1) != title(new).map(|t| t.1) {
        return None;
    }
    if old.keys().any(|k| !new.contains_key(k)) {
        return None;
    }
    let title_field = title(new).map(|t| t.0);
    let mut out = Map::new();
    for (k, v) in new {
        if k == id_field || Some(k.as_str()) == title_field || old.get(k) != Some(v) {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert(SHOWN_ABOVE.into(), json!(true));
    Some(out)
}

impl Repeats {
    /// Prepare `result` for the conversation, which holds `visible`
    /// ([`visible`]). Changes nothing: [`Repeats::shown`] records it.
    pub fn condense(&self, tool: &str, result: &str, visible: &HashSet<u64>) -> Condensed {
        let trimmed = result.trim_start();
        if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
            return Condensed::default();
        }
        let Ok(mut value) = serde_json::from_str::<Value>(result) else {
            return Condensed::default();
        };
        let mut out = Condensed::default();
        self.walk(tool, &mut value, visible, 0, &mut out);
        if out.items == 0 {
            return Condensed::default();
        }
        let text = value.to_string();
        if text.len() + MIN_SAVING <= result.len() && out.entries.iter().any(|e| !e.2.is_empty()) {
            out.text = Some(text);
        } else {
            // Sent whole, so every copy of its items is in this result.
            for e in &mut out.entries {
                e.2.clear();
            }
        }
        out
    }

    fn walk(
        &self,
        tool: &str,
        value: &mut Value,
        visible: &HashSet<u64>,
        depth: usize,
        out: &mut Condensed,
    ) {
        match value {
            Value::Array(list) => {
                for item in list.iter_mut() {
                    let Value::Object(map) = item else { continue };
                    let Some((field, id)) = identity(map) else {
                        continue;
                    };
                    let key = (tool.to_string(), id);
                    out.items += 1;
                    let seen = self.seen.get(&key);
                    if seen.is_none() && !out.entries.iter().any(|e| e.0 == key) {
                        out.new_items += 1;
                    }
                    let full = map.clone();
                    let mut refers_to = Vec::new();
                    if let Some(s) = seen.filter(|s| s.shown_in.iter().all(|d| visible.contains(d)))
                    {
                        if let Some(short) = difference(&s.item, map, field) {
                            *map = short;
                            refers_to = s.shown_in.clone();
                        }
                    }
                    out.entries.push((key, full, refers_to));
                }
            }
            Value::Object(map) if depth < MAX_DEPTH => {
                for (_, v) in map.iter_mut() {
                    self.walk(tool, v, visible, depth + 1, out);
                }
            }
            _ => {}
        }
    }

    /// Record a result as it went into the conversation. `intact` is false
    /// when it was cut there: what it held can then not be referred to.
    pub fn shown(&mut self, content: &str, condensed: Condensed, intact: bool) {
        let here = digest(content);
        for (key, item, mut shown_in) in condensed.entries {
            shown_in.retain(|d| *d != here);
            // A digest that is in no conversation: never referred to.
            shown_in.push(if intact { here } else { 0 });
            self.seen.insert(key, Seen { item, shown_in });
        }
    }

    /// Count one call and, for a search with a list of items, what it added.
    pub fn count(&mut self, tool: &str, condensed: &Condensed) {
        self.total += 1;
        *self.calls.entry(tool.to_string()).or_default() += 1;
        if is_search(tool) {
            self.searches += 1;
            if condensed.items > 0 {
                self.recent.push_back(condensed.new_items);
                if self.recent.len() > RECENT_SEARCHES {
                    self.recent.pop_front();
                }
            }
        }
    }

    /// Calls counted so far.
    pub fn total(&self) -> u32 {
        self.total
    }

    /// Searches so far, and what the last ten brought when there were ten.
    pub fn searches_line(&self) -> Option<String> {
        if self.searches == 0 {
            return None;
        }
        let recent = (self.recent.len() == RECENT_SEARCHES).then(|| {
            format!(
                "; the last {RECENT_SEARCHES} brought {} new items",
                self.recent.iter().sum::<usize>()
            )
        });
        Some(format!(
            "Searches this turn: {}{}.",
            self.searches,
            recent.unwrap_or_default()
        ))
    }

    /// One line of facts when the step that began at `before` calls passed a
    /// multiple of [`TALLY_EVERY`].
    pub fn tally(&self, before: u32) -> Option<String> {
        if before / TALLY_EVERY == self.total / TALLY_EVERY {
            return None;
        }
        let mut by_count: Vec<(&String, &u32)> = self.calls.iter().collect();
        by_count.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let named: Vec<String> = by_count
            .iter()
            .take(4)
            .map(|(name, n)| format!("{name} {n}"))
            .collect();
        let rest: u32 = by_count.iter().skip(4).map(|(_, n)| **n).sum();
        let rest = if rest > 0 {
            format!(", others {rest}")
        } else {
            String::new()
        };
        let searches = self
            .searches_line()
            .map(|s| format!(" {s}"))
            .unwrap_or_default();
        Some(format!(
            "\n\n[note] {} tool calls this turn: {}{rest}.{searches}",
            self.total,
            named.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(key: &str, score: u32) -> Value {
        json!({"key": key, "title": format!("Title of {key}"),
               "excerpt": "long text ".repeat(60), "score": score})
    }

    fn list(items: Vec<Value>) -> String {
        json!({"total": 99, "items": items}).to_string()
    }

    fn message(content: &str) -> Value {
        json!({"role": "tool", "content": content, "tool_call_id": "c"})
    }

    /// Send `result` as the loop does; returns what the model sees.
    fn send(r: &mut Repeats, messages: &mut Vec<Value>, tool: &str, result: &str) -> String {
        let c = r.condense(tool, result, &visible(messages));
        r.count(tool, &c);
        let mut text = c.text.clone().unwrap_or_else(|| result.to_string());
        if let Some(n) = c.note(tool) {
            text.push_str(&n);
        }
        r.shown(&text, c, true);
        messages.push(message(&text));
        text
    }

    #[test]
    fn an_item_already_shown_comes_back_as_what_changed() {
        let (mut r, mut m) = (Repeats::default(), Vec::new());
        let first = list(vec![item("A", 1), item("B", 2)]);
        assert_eq!(send(&mut r, &mut m, "search_items", &first), first);
        let second = send(
            &mut r,
            &mut m,
            "search_items",
            &list(vec![item("B", 7), item("C", 1)]),
        );
        let v: Value = serde_json::from_str(&second).unwrap();
        assert_eq!(v["total"], 99);
        assert_eq!(
            v["items"][0],
            json!({"key": "B", "title": "Title of B", "score": 7, "shown_above": true})
        );
        assert_eq!(v["items"][1], item("C", 1), "a new item is whole");
        let third = send(
            &mut r,
            &mut m,
            "search_items",
            &list(vec![item("A", 1), item("B", 7)]),
        );
        assert!(
            third.ends_with("[note] All 2 items were already returned this turn."),
            "{third}"
        );
        assert!(!third.contains("long text"));
    }

    #[test]
    fn an_item_whose_earlier_copy_was_trimmed_is_sent_whole() {
        let (mut r, mut m) = (Repeats::default(), Vec::new());
        send(
            &mut r,
            &mut m,
            "search_items",
            &list(vec![item("A", 1), item("B", 1)]),
        );
        // B's newest copy refers to the first result, so it goes with it.
        send(&mut r, &mut m, "search_items", &list(vec![item("B", 2)]));
        m[0]["content"] = json!("[search_items: trimmed]");
        let again = send(
            &mut r,
            &mut m,
            "search_items",
            &list(vec![item("A", 1), item("B", 2)]),
        );
        assert_eq!(again.matches("long text").count(), 120, "{again}");
        assert!(
            again.contains("already returned this turn"),
            "still nothing new"
        );
        // And that whole copy can be referred to from then on.
        let after = send(
            &mut r,
            &mut m,
            "search_items",
            &list(vec![item("A", 1), item("B", 2)]),
        );
        assert!(!after.contains("long text"));
    }

    #[test]
    fn a_result_cut_to_fit_is_not_referred_to() {
        let mut r = Repeats::default();
        let first = list(vec![item("A", 1)]);
        let c = r.condense("search_items", &first, &HashSet::new());
        let cut = &first[..80];
        r.shown(cut, c, false);
        let m = vec![message(cut)];
        assert!(r
            .condense("search_items", &first, &visible(&m))
            .text
            .is_none());
    }

    #[test]
    fn what_is_not_a_list_of_items_is_left_alone() {
        let (mut r, mut m) = (Repeats::default(), Vec::new());
        for text in [
            "plain text",
            "[Tool 'x' error: no]",
            "{\"data\": \"one long string\"}",
            "{ \"data\" : [ {\"page\": 1, \"text\": \"no id here\"} ] }",
            "[1, 2, 3]",
            "{broken",
        ] {
            for _ in 0..2 {
                assert_eq!(send(&mut r, &mut m, "any_search", text), text);
            }
        }
    }

    #[test]
    fn ids_that_only_number_the_results_do_not_confuse_two_items() {
        let (mut r, mut m) = (Repeats::default(), Vec::new());
        let web = |url: &str, title: &str| {
            json!({"data": [{"id": 1, "url": url, "title": title, "snippet": "text ".repeat(120)}]})
                .to_string()
        };
        send(
            &mut r,
            &mut m,
            "lean_web_search",
            &web("https://a.example", "A"),
        );
        let other = web("https://b.example", "B");
        assert_eq!(send(&mut r, &mut m, "lean_web_search", &other), other);
        // The same number and no url: told apart by the title.
        let row = |t: &str| json!([{"id": 1, "title": t, "text": "text ".repeat(120)}]).to_string();
        send(&mut r, &mut m, "list_rows", &row("one"));
        assert_eq!(send(&mut r, &mut m, "list_rows", &row("two")), row("two"));
        // Another tool's item 1 is another item.
        assert_eq!(send(&mut r, &mut m, "other_rows", &row("one")), row("one"));
    }

    #[test]
    fn a_line_of_facts_every_forty_calls() {
        let mut r = Repeats::default();
        let mut m = Vec::new();
        for n in 0..12 {
            // Two of every search's three items are always the same.
            let items = vec![item("A", 1), item("B", 1), item(&format!("N{}", n / 4), 1)];
            send(&mut r, &mut m, "search_items", &list(items));
        }
        for _ in 0..27 {
            r.count("lean_file_read", &Condensed::default());
        }
        assert!(r.tally(38).is_none());
        let before = r.total();
        r.count("plan", &Condensed::default());
        r.count("plan", &Condensed::default());
        assert_eq!(
            r.tally(before).unwrap(),
            "\n\n[note] 41 tool calls this turn: lean_file_read 27, search_items 12, plan 2. \
             Searches this turn: 12; the last 10 brought 2 new items."
        );
        assert!(r.tally(r.total()).is_none());
    }
}
