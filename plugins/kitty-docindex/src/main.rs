//! `kitty-docindex` with no arguments serves MCP over stdio. With arguments it
//! is a CLI for checking the build without a model:
//!
//! ```text
//! kitty-docindex inspect <file>                 the card, the full map and build statistics
//! kitty-docindex find <file> <query> [kind]     what doc_find says
//! kitty-docindex read <file> <target> [tokens]  what doc_read says
//! kitty-docindex passages <file>                every passage with its id and place
//! kitty-docindex dump <file> <out.json>         sections, passages and indexes as JSON
//! ```

use std::path::PathBuf;
use std::time::Instant;

use kitty_docindex::document::{self, Document};
use kitty_docindex::render;
use kitty_docindex::server::DocIndexServer;
use rmcp::ServiceExt;

fn build(path: &str) -> anyhow::Result<(Document, f64)> {
    let t = Instant::now();
    let doc = document::build(&PathBuf::from(path)).map_err(anyhow::Error::msg)?;
    Ok((doc, t.elapsed().as_secs_f64()))
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).cloned().unwrap_or_default();
    match args.first().map(String::as_str) {
        None => serve(),
        Some("inspect") => {
            let (doc, secs) = build(&arg(1))?;
            println!("{}", render::open(&doc, None, usize::MAX));
            let i = &doc.index;
            let generated = doc.sections.iter().filter(|s| s.generated).count();
            println!(
                "\n--- built in {secs:.2}s: {} passages, {} sections ({generated} generated), \
                 glossary {}, numbers {}, dates {}, names {}, tables {}, figures {}, footnotes {}, references {}, xrefs {} ({} resolved)",
                doc.passages.len(),
                doc.sections.len(),
                i.glossary.len(),
                i.numbers.len(),
                i.dates.len(),
                i.names.len(),
                i.tables.len(),
                i.figures.len(),
                i.footnotes.len(),
                i.references.len(),
                i.xrefs.len(),
                i.xrefs.iter().filter(|x| x.target.is_some()).count(),
            );
            Ok(())
        }
        Some("find") => {
            let (doc, _) = build(&arg(1))?;
            let kind = args.get(3).map(String::as_str);
            let q = arg(2);
            let q = if q.is_empty() || q == "-" {
                None
            } else {
                Some(q.as_str())
            };
            println!("{}", render::find(&doc, q, kind, 15));
            Ok(())
        }
        Some("read") => {
            let (doc, _) = build(&arg(1))?;
            let tokens = args
                .get(3)
                .and_then(|t| t.parse().ok())
                .unwrap_or(render::READ_DEFAULT);
            let mut cursor = None;
            println!("{}", render::read(&doc, &arg(2), 1, tokens, &mut cursor));
            Ok(())
        }
        Some("passages") => {
            let (doc, _) = build(&arg(1))?;
            for (i, p) in doc.passages.iter().enumerate() {
                println!(
                    "===== p{} · {} · {} · {} tok\n{}\n",
                    i + 1,
                    doc.passage_ref(i),
                    doc.place(i),
                    p.tokens,
                    p.md
                );
            }
            Ok(())
        }
        Some("dump") => {
            let (doc, _) = build(&arg(1))?;
            std::fs::write(arg(2), serde_json::to_string_pretty(&dump(&doc))?)?;
            Ok(())
        }
        Some(other) => anyhow::bail!("unknown command {other}; see the source header"),
    }
}

fn dump(doc: &Document) -> serde_json::Value {
    use serde_json::json;
    let entries = |es: &[kitty_docindex::index::Entry]| -> Vec<serde_json::Value> {
        es.iter()
            .map(|e| {
                json!({"key": e.key, "detail": e.detail,
                       "passages": e.passages.iter().map(|p| p + 1).collect::<Vec<_>>(),
                       "target": e.target.map(|t| t + 1)})
            })
            .collect()
    };
    let i = &doc.index;
    json!({
        "id": doc.id, "title": doc.title, "format": doc.format, "tokens": doc.tokens,
        "sections": doc.sections.iter().map(|s| json!({
            "id": s.id, "title": s.title, "generated": s.generated, "depth": s.depth,
            "passages": [s.passages.start + 1, s.passages.end], "tokens": s.tokens,
            "terms": s.terms, "central": s.central,
        })).collect::<Vec<_>>(),
        "passages": doc.passages.iter().enumerate().map(|(n, p)| json!({
            "id": format!("p{}", n + 1), "section": doc.sections[p.section].id,
            "pages": p.pages, "labels": p.labels, "tokens": p.tokens, "md": p.md,
        })).collect::<Vec<_>>(),
        "glossary": entries(&i.glossary), "numbers": entries(&i.numbers),
        "dates": entries(&i.dates), "names": entries(&i.names), "tables": entries(&i.tables),
        "figures": entries(&i.figures), "footnotes": entries(&i.footnotes),
        "references": entries(&i.references), "xrefs": entries(&i.xrefs),
    })
}

#[tokio::main]
async fn serve() -> anyhow::Result<()> {
    let server = DocIndexServer::new()
        .serve(rmcp::transport::stdio())
        .await?;
    server.waiting().await?;
    Ok(())
}
