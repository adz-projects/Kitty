//! `doc_open`, `doc_find` and `doc_read` as a chat uses them. The library's
//! own rules (memory bound, one chat's ids unknown to another) are tested in
//! kitty-docindex.

use std::path::PathBuf;
use std::sync::Arc;

use kitty_tools::config::{scope, InProcessConfig};
use kitty_tools::tools::docs;

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("kt-docs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The long form: the roots are canonicalized, the paths compared to
        // them are not (a short 8.3 name in %TEMP%).
        Self(dir)
    }
    fn config(&self, chat: &str) -> Arc<InProcessConfig> {
        std::fs::create_dir_all(self.downloads(chat)).unwrap();
        Arc::new(InProcessConfig {
            chat: Some(chat.into()),
            plugin_home: Some(self.0.clone()),
            docindex_enabled: true,
            ..Default::default()
        })
    }
    fn downloads(&self, chat: &str) -> PathBuf {
        self.0
            .join(".cache/kitty-chats")
            .join(chat)
            .join("downloads")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const PAGE: &str = "Opening words.\n\n## Causes\n\nThe moon pulls the sea.\n\n## Range\n\n### Fundy\n\nFundy reaches 16.3 metres.\n\n### Baltic\n\nThe Baltic has almost none.\n";

/// `Document d1a2b3 · …` → `d1a2b3`.
fn id_of(card: &str) -> String {
    card.split_whitespace().nth(1).unwrap().to_string()
}

fn error_code(reply: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(reply).expect("a failure is JSON");
    assert_eq!(v["status"], "error");
    v["error_code"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_saved_page_is_opened_searched_and_read() {
    let home = Home::new("page");
    let file = home.downloads("c1").join("page-1a2b-tides.md");
    let config = home.config("c1");
    std::fs::write(&file, PAGE).unwrap();
    std::fs::write(
        home.downloads("c1").parent().unwrap().join("download-sources.jsonl"),
        "{\"file\":\"page-1a2b-tides.md\",\"url\":\"https://example.org/tides\",\"title\":\"All about tides\"}\n",
    )
    .unwrap();
    scope(config, async {
        let card = docs::open(&file.to_string_lossy(), None);
        assert!(card.contains("All about tides"), "{card}");
        assert!(card.contains("https://example.org/tides"), "{card}");
        assert!(!card.contains("doc_write"), "{card}");
        let id = id_of(&card);
        let hit = docs::find(&id, Some("Fundy metres"), None, None);
        assert!(hit.contains("16.3"), "{hit}");
        let numbers = docs::find(&id, None, Some("numbers"), None);
        assert!(numbers.contains("16.3"), "{numbers}");
        let first = docs::read(&id, "s1", None, None);
        assert!(first.contains("Opening words"), "{first}");
        let next = docs::read(&id, "next", None, None);
        assert!(next.contains("The moon"), "{next}");
        assert_eq!(
            error_code(&docs::read(&id, "s42", None, None)),
            "DOCUMENT_TARGET_NOT_FOUND"
        );
        // By its file name too, once opened.
        assert!(docs::read("page-1a2b-tides.md", "p1", None, None).contains("Opening"));
    })
    .await;
}

#[tokio::test]
async fn an_id_belongs_to_its_chat_and_a_path_is_checked_every_time() {
    let home = Home::new("scope");
    let outside = Home::new("outside");
    let (one, two) = (home.config("c1"), home.config("c2"));
    let file = home.downloads("c1").join("index.md");
    std::fs::write(&file, PAGE).unwrap();
    let secret = outside.0.join("secret.md");
    std::fs::write(&secret, "# Secret\n\nNot for you.\n").unwrap();
    let id = scope(one.clone(), async {
        id_of(&docs::open(&file.to_string_lossy(), None))
    })
    .await;
    scope(two, async {
        assert_eq!(
            error_code(&docs::read(&id, "s1", None, None)),
            "DOCUMENT_ID_NOT_FOUND"
        );
        assert_eq!(
            error_code(&docs::find("index.md", None, None, None)),
            "DOCUMENT_ID_NOT_FOUND"
        );
    })
    .await;
    // A line written into the log by hand opens nothing outside the folders.
    let log = home
        .downloads("c1")
        .parent()
        .unwrap()
        .join("docindex.jsonl");
    let mut text = std::fs::read_to_string(&log).unwrap();
    text.push_str(&format!(
        "{}\n",
        serde_json::json!({"id": "dbad000", "path": secret})
    ));
    std::fs::write(&log, text).unwrap();
    scope(one, async {
        assert_eq!(
            error_code(&docs::read("dbad000", "s1", None, None)),
            "PATH_OUTSIDE_HOME"
        );
        assert_eq!(
            error_code(&docs::open(&secret.to_string_lossy(), None)),
            "PATH_OUTSIDE_HOME"
        );
    })
    .await;
}

#[tokio::test]
async fn a_changed_file_says_so_and_a_cleared_one_names_its_address() {
    let home = Home::new("changed");
    let config = home.config("c1");
    let file = home.downloads("c1").join("page-9.md");
    std::fs::write(&file, PAGE).unwrap();
    std::fs::write(
        home.downloads("c1")
            .parent()
            .unwrap()
            .join("download-sources.jsonl"),
        "{\"file\":\"page-9.md\",\"url\":\"https://example.org/nine\"}\n",
    )
    .unwrap();
    scope(config, async {
        let id = id_of(&docs::open(&file.to_string_lossy(), None));
        docs::read(&id, "s1", None, None);
        std::fs::write(&file, format!("{PAGE}\n## New\n\nA later addition.\n")).unwrap();
        let after = docs::find(&id, Some("later addition"), None, None);
        assert!(after.starts_with("The file has changed since"), "{after}");
        assert!(after.contains("later"), "{after}");
        std::fs::remove_file(&file).unwrap();
        let gone = docs::read(&id, "s1", None, None);
        assert_eq!(error_code(&gone), "DOCUMENT_NOT_FOUND");
        assert!(gone.contains("https://example.org/nine"), "{gone}");
    })
    .await;
}

#[tokio::test]
async fn word_and_unsupported_files() {
    let home = Home::new("kinds");
    let config = home.config("c1");
    let docx = home.0.join("report.docx");
    kitty_tools::docx::write::write_document(
        &docx,
        Some("# Report\n\n## Findings\n\nThe wall held.\n\n## Costs\n\nIt cost 4 million euros.\n"),
        kitty_tools::docx::write::WriteMode::Create,
        None,
        "en-US",
    )
    .unwrap();
    let csv = home.0.join("data.csv");
    std::fs::write(&csv, "a,b\n1,2\n").unwrap();
    scope(config, async {
        let card = docs::open(&docx.to_string_lossy(), None);
        assert!(
            card.contains("Findings") && card.contains("Costs"),
            "{card}"
        );
        let read = docs::read(&docx.to_string_lossy(), "s2", None, None);
        assert!(read.contains("4 million"), "{read}");
        let reply = docs::open(&csv.to_string_lossy(), None);
        assert_eq!(error_code(&reply), "DOCUMENT_UNREADABLE");
        assert!(reply.contains("lean_file_read"));
    })
    .await;
}
