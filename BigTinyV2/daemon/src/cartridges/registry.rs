//! Which cartridges an app can run (`docs/CARTRIDGES.md` §7).
//!
//! Built-ins are compiled into the engine from `BigTinyV2/cartridges/`, so an
//! engine always offers its own version of them and nothing is seeded. An
//! app's own cartridges are stored (`storage::cartridges`) and visible to it
//! alone; one with the same command name as a built-in replaces the built-in
//! for that app.

use once_cell::sync::Lazy;
use serde::Serialize;
use sqlx::SqlitePool;

use super::spec::{self, Cartridge, Source};
use crate::error::StorageError;
use crate::storage::cartridges as store;

/// The files of each built-in, embedded. `builtin_files_match_the_folder`
/// fails when a file is added to or removed from a cartridge folder without
/// changing this list.
macro_rules! builtin {
    ($id:literal: $($rel:literal),+ $(,)?) => {
        (
            $id,
            include_str!(concat!("../../../cartridges/", $id, "/cartridge.toml")),
            &[$(($rel, include_str!(concat!("../../../cartridges/", $id, "/", $rel)))),+],
        )
    };
}

type Embedded = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

const BUILTIN_SOURCES: &[Embedded] = &[
    builtin!("critique":
        "capability.md",
        "prompts/system_head.md",
        "prompts/oneshot.md",
        "variants/factcheck/capability.md",
        "variants/factcheck/prompts/system_head.md",
        "variants/factcheck/prompts/oneshot.md",
    ),
    builtin!("deepresearch":
        "capability.md",
        "prompts/system_head.md",
        "prompts/oneshot.md",
        "prompts/search.md",
        "prompts/write.md",
    ),
];

fn embedded_source(manifest: &str, files: &[(&str, &str)]) -> Source {
    Source {
        manifest: manifest.to_string(),
        files: files
            .iter()
            .map(|(rel, text)| (rel.to_string(), text.to_string()))
            .collect(),
    }
}

/// The built-ins that parse. One that does not is a defect in this build,
/// which the tests catch; it is logged and left out rather than taking the
/// engine down.
static BUILTINS: Lazy<Vec<Cartridge>> = Lazy::new(|| {
    BUILTIN_SOURCES
        .iter()
        .filter_map(|(id, manifest, files)| {
            match spec::parse(&embedded_source(manifest, files), Some(id)) {
                Ok(c) => Some(c),
                Err(errs) => {
                    tracing::error!(cartridge = id, ?errs, "built-in cartridge is invalid");
                    None
                }
            }
        })
        .collect()
});

pub fn builtins() -> &'static [Cartridge] {
    &BUILTINS
}

/// A cartridge an app can run, and where it came from.
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    #[serde(flatten)]
    pub cartridge: Cartridge,
    pub builtin: bool,
    /// For a built-in: whether the app's own cartridge with the same command
    /// replaces it.
    pub shadowed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("invalid cartridge")]
    Invalid(Vec<String>),
    #[error("command /{command} is already cartridge {id:?}")]
    CommandTaken { command: String, id: String },
    #[error(transparent)]
    Storage(#[from] StorageError),
}

fn parse_stored(row: &store::CartridgeRow) -> Option<Cartridge> {
    let source: Source = match serde_json::from_str(&row.source) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(cartridge = %row.id, error = %e, "stored cartridge is unreadable");
            return None;
        }
    };
    match spec::parse(&source, None) {
        Ok(c) => Some(c),
        Err(errs) => {
            // Valid when stored; the format has since tightened.
            tracing::warn!(cartridge = %row.id, ?errs, "stored cartridge no longer validates");
            None
        }
    }
}

/// Every cartridge `app_id` can see: its own, then the built-ins, each
/// built-in marked when one of the app's own takes its command.
pub async fn list_for_app(pool: &SqlitePool, app_id: &str) -> Result<Vec<Entry>, StorageError> {
    let own: Vec<Cartridge> = store::list_for_app(pool, app_id)
        .await?
        .iter()
        .filter_map(parse_stored)
        .collect();
    let mut out: Vec<Entry> = builtins()
        .iter()
        .map(|b| Entry {
            shadowed: own.iter().any(|c| c.command.name == b.command.name),
            cartridge: b.clone(),
            builtin: true,
        })
        .collect();
    out.splice(
        0..0,
        own.into_iter().map(|cartridge| Entry {
            cartridge,
            builtin: false,
            shadowed: false,
        }),
    );
    Ok(out)
}

/// The cartridge `/command` runs for `app_id`: the app's own, else the
/// built-in.
pub async fn for_command(
    pool: &SqlitePool,
    app_id: &str,
    command: &str,
) -> Result<Option<Cartridge>, StorageError> {
    if let Some(row) = store::get_by_command(pool, app_id, command).await? {
        if let Some(c) = parse_stored(&row) {
            return Ok(Some(c));
        }
    }
    Ok(builtins()
        .iter()
        .find(|b| b.command.name == command)
        .cloned())
}

/// Validate and store one of the app's own cartridges, replacing an earlier
/// registration of the same id.
pub async fn register(
    pool: &SqlitePool,
    app_id: &str,
    source: &Source,
) -> Result<Cartridge, RegistryError> {
    let cartridge = spec::parse(source, None).map_err(RegistryError::Invalid)?;
    if let Some(other) = store::get_by_command(pool, app_id, &cartridge.command.name).await? {
        if other.id != cartridge.id {
            return Err(RegistryError::CommandTaken {
                command: cartridge.command.name.clone(),
                id: other.id,
            });
        }
    }
    let json = serde_json::to_string(source)
        .map_err(|e| StorageError::Generic(format!("serialize cartridge: {e}")))?;
    store::put(
        pool,
        app_id,
        &cartridge.id,
        &cartridge.version,
        &cartridge.command.name,
        &json,
    )
    .await?;
    Ok(cartridge)
}

/// Remove one of the app's own cartridges. A built-in it replaced is back.
pub async fn unregister(pool: &SqlitePool, app_id: &str, id: &str) -> Result<bool, StorageError> {
    store::delete_for_app(pool, app_id, id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::Path;

    #[test]
    fn every_builtin_is_valid() {
        for (id, manifest, files) in BUILTIN_SOURCES {
            if let Err(errs) = spec::parse(&embedded_source(manifest, files), Some(id)) {
                panic!("built-in {id} is invalid:\n{}", errs.join("\n"));
            }
        }
        assert_eq!(builtins().len(), BUILTIN_SOURCES.len());
    }

    #[test]
    fn builtin_files_match_the_folder() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cartridges");
        for (id, _, files) in BUILTIN_SOURCES {
            let dir = root.join(id);
            let mut on_disk = BTreeSet::new();
            let mut stack = vec![dir.clone()];
            while let Some(d) = stack.pop() {
                for e in std::fs::read_dir(&d).unwrap() {
                    let p = e.unwrap().path();
                    if p.is_dir() {
                        stack.push(p);
                    } else {
                        let rel = p
                            .strip_prefix(&dir)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/");
                        if rel != "cartridge.toml" {
                            on_disk.insert(rel);
                        }
                    }
                }
            }
            let embedded: BTreeSet<String> = files.iter().map(|(r, _)| r.to_string()).collect();
            assert_eq!(embedded, on_disk, "embedded files of {id}");
        }
    }

    /// The settings the Harness ran with (`docs/HARNESS_ADOPTION_PLAN.md` §1).
    #[test]
    fn the_builtins_keep_the_tested_conditions() {
        let find = |id: &str| builtins().iter().find(|c| c.id == id).unwrap();

        let critique = find("critique");
        assert_eq!(critique.command.name, "critique");
        assert_eq!(critique.default_variant, "default");
        assert_eq!(critique.session.thinking_effort, "high");
        assert!(critique.session.memory_off && critique.session.no_folder);
        let oneshot = &critique.default_variant().stages[0];
        assert!(oneshot.tools.is_empty());
        assert_eq!((oneshot.max_steps, oneshot.max_tool_calls), (4, None));
        let factcheck = &critique.variant("factcheck").unwrap().stages[0];
        assert_eq!(factcheck.tools, ["lean_web_search"]);
        assert_eq!(
            (factcheck.max_steps, factcheck.max_tool_calls),
            (8, Some(5))
        );
        assert_ne!(factcheck.persona, oneshot.persona, "the factcheck persona");
        let (v, _) = critique
            .triggered_variant("Please fact-check this")
            .unwrap();
        assert_eq!(v.id, "factcheck");

        let research = find("deepresearch");
        assert_eq!(research.default_variant, "oneshot");
        assert!(research.output_file);
        let one = &research.default_variant().stages[0];
        assert_eq!(one.tools.len(), 8);
        assert_eq!((one.max_steps, one.max_tool_calls), (12, Some(16)));
        let multi = research.variant("multishot").unwrap();
        let ids: Vec<&str> = multi.stages.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["wave1", "wave2", "write"]);
        for wave in &multi.stages[..2] {
            assert_eq!(wave.tools, one.tools);
            assert_eq!((wave.max_steps, wave.max_tool_calls), (12, Some(12)));
            assert_eq!(wave.collect.as_deref(), Some("evidence"));
            assert_eq!(wave.vars["max_waves"], "2");
        }
        assert_eq!(
            multi.stages[1].session,
            spec::StageSession::Continue("wave1".into())
        );
        let write = &multi.stages[2];
        assert!(write.tools.is_empty());
        assert_eq!(write.max_steps, 2);
        assert_eq!(write.session, spec::StageSession::New);
    }

    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        for app in ["a", "b"] {
            crate::storage::apps::register_app(&pool, app, app, "k")
                .await
                .unwrap();
        }
        pool
    }

    /// The critique built-in under another id, as an app would register it.
    fn app_critique(id: &str) -> Source {
        let (_, manifest, files) = BUILTIN_SOURCES[0];
        embedded_source(
            &manifest.replacen("id = \"critique\"", &format!("id = \"{id}\""), 1),
            files,
        )
    }

    #[tokio::test]
    async fn an_apps_own_cartridge_replaces_the_builtin_for_that_app_only() {
        let pool = pool().await;
        let mine = register(&pool, "a", &app_critique("house-critique"))
            .await
            .expect("registers");
        assert_eq!(mine.command.name, "critique");

        let for_a = for_command(&pool, "a", "critique").await.unwrap().unwrap();
        assert_eq!(for_a.id, "house-critique");
        let for_b = for_command(&pool, "b", "critique").await.unwrap().unwrap();
        assert_eq!(for_b.id, "critique", "another app still gets the built-in");

        let listed = list_for_app(&pool, "a").await.unwrap();
        assert!(!listed[0].builtin && listed[0].cartridge.id == "house-critique");
        let builtin = listed
            .iter()
            .find(|e| e.cartridge.id == "critique")
            .unwrap();
        assert!(builtin.shadowed);
        assert!(list_for_app(&pool, "b")
            .await
            .unwrap()
            .iter()
            .all(|e| e.builtin && !e.shadowed));

        assert!(unregister(&pool, "a", "house-critique").await.unwrap());
        let back = for_command(&pool, "a", "critique").await.unwrap().unwrap();
        assert_eq!(back.id, "critique");
    }

    #[tokio::test]
    async fn a_command_belongs_to_one_of_an_apps_cartridges() {
        let pool = pool().await;
        register(&pool, "a", &app_critique("one")).await.unwrap();
        // Same id again: a new version of it.
        register(&pool, "a", &app_critique("one")).await.unwrap();
        match register(&pool, "a", &app_critique("two")).await {
            Err(RegistryError::CommandTaken { command, id }) => {
                assert_eq!((command.as_str(), id.as_str()), ("critique", "one"));
            }
            other => panic!("expected CommandTaken, got {other:?}"),
        }
        // Another app is unaffected.
        register(&pool, "b", &app_critique("two")).await.unwrap();
    }

    #[tokio::test]
    async fn an_invalid_cartridge_is_not_stored() {
        let pool = pool().await;
        let mut bad = app_critique("bad");
        bad.files.remove("prompts/oneshot.md");
        match register(&pool, "a", &bad).await {
            Err(RegistryError::Invalid(errs)) => {
                assert!(
                    errs.iter().any(|e| e.contains("prompts/oneshot.md")),
                    "{errs:?}"
                )
            }
            other => panic!("expected Invalid, got {other:?}"),
        }
        assert!(store::list_for_app(&pool, "a").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn purging_an_app_removes_its_cartridges() {
        let pool = pool().await;
        register(&pool, "a", &app_critique("mine")).await.unwrap();
        crate::storage::apps::purge_app(&pool, "a").await.unwrap();
        assert!(store::list_for_app(&pool, "a").await.unwrap().is_empty());
    }
}
