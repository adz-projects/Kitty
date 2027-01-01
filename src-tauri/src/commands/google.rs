//! Settings → Google: the accounts the engine holds (`/api/google/...`), and
//! which providers may use them.
//!
//! The client file Google's setup page downloads is read here, never by the
//! webview, and its contents go to the engine once. Kitty keeps neither it
//! nor any token: signing in runs in the engine, which hands back only an
//! address to open in the user's browser.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use bigtiny2_protocol::access::{GOOGLE_ACCOUNT, GOOGLE_CAPABILITIES};
use bigtiny2_protocol::{AccessPolicy, Level};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use crate::bigtiny::client::{ensure_client, BigTinyClient};
use crate::config;
use crate::config::providers::access;
use crate::state::AppState;

/// Largest client file read. Google's is under 1 KB.
const MAX_CLIENT_FILE: u64 = 64 * 1024;

/// The file the user picked, until the account is connected and they have
/// said whether to delete it.
static CLIENT_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Google's page for the sign-in under way, to open it again.
static SIGN_IN_PAGE: Mutex<Option<String>> = Mutex::new(None);

/// Long enough for the calls that wait for Google; the sign-in is asked about
/// for 20 seconds at a time.
const ENGINE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// For those the engine answers by itself.
const LOCAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// What was picked, as a path that can be read. Android hands back an address
/// inside another app: its text goes through a private copy, which
/// [`Picked::text`] removes.
struct Picked {
    path: PathBuf,
    /// What the user knows it as.
    name: String,
    /// Made by Kitty, in a folder of its own.
    copied: bool,
}

impl Picked {
    #[cfg(not(target_os = "android"))]
    fn open(_: &AppHandle, picked: &std::path::Path) -> Result<Self, String> {
        Ok(Self {
            path: picked.to_path_buf(),
            name: picked
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            copied: false,
        })
    }

    #[cfg(target_os = "android")]
    fn open(app: &AppHandle, picked: &std::path::Path) -> Result<Self, String> {
        let dir = app
            .path()
            .app_cache_dir()
            .map_err(|e| e.to_string())?
            .join("google-client");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let copy = crate::android::attachments::copy_into(
            &picked.to_string_lossy(),
            &dir.to_string_lossy(),
            Some(MAX_CLIENT_FILE),
        )?;
        Ok(Self {
            path: copy.path.into(),
            name: copy.name,
            copied: true,
        })
    }

    fn text(self) -> Result<String, String> {
        let text = read_client_file(&self.path);
        if self.copied {
            if let Err(e) = std::fs::remove_file(&self.path) {
                tracing::warn!("could not remove the copy of a Google client file: {e}");
            }
        }
        text
    }
}

#[derive(Serialize)]
pub struct GoogleOverview {
    pub(crate) enabled: bool,
    /// As the engine describes them. Never with a secret.
    pub(crate) accounts: Value,
    /// Why there are none to show.
    pub(crate) error: Option<String>,
}

/// One engine call that may wait for Google, with the engine's own sentence
/// when it refuses.
async fn engine(
    client: &BigTinyClient,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, String> {
    engine_within(ENGINE_TIMEOUT, client, method, path, body).await
}

async fn engine_within(
    timeout: std::time::Duration,
    client: &BigTinyClient,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, String> {
    let mut request = client.request(method, path).timeout(timeout);
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("Could not reach Kitty's engine: {e}"))?;
    let status = response.status();
    let answer = response.json::<Value>().await.unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(answer);
    }
    Err(match answer["error"].as_str() {
        Some(why) => why.to_string(),
        // An engine from before this feature has no such address.
        None if status == reqwest::StatusCode::NOT_FOUND => {
            "Kitty's engine has to restart to finish an update before it can use Google.".into()
        }
        None => format!("Kitty's engine answered {status}."),
    })
}

/// The list under `key`, which the webview may then count on being one.
fn list(mut answer: Value, key: &str) -> Value {
    match answer[key].take() {
        list @ Value::Array(_) => list,
        _ => json!([]),
    }
}

fn enabled(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let cfg = state.config.lock().unwrap();
    cfg.google_enabled
}

/// Change the settings; when they cannot be saved, nothing has changed.
fn change(app: &AppHandle, what: impl FnOnce(&mut config::Config)) -> Result<(), String> {
    let state = app.state::<AppState>();
    let mut cfg = state.config.lock().unwrap();
    let mut next = cfg.clone();
    what(&mut next);
    config::save(&next).map_err(|e| e.to_string())?;
    *cfg = next;
    Ok(())
}

/// Whether Google is on, and with which accounts. The engine is asked only
/// while it is.
#[tauri::command]
pub async fn google_overview(app: AppHandle) -> Result<GoogleOverview, String> {
    if !enabled(&app) {
        return Ok(GoogleOverview {
            enabled: false,
            accounts: json!([]),
            error: None,
        });
    }
    let listed = match ensure_client(&app) {
        Ok(client) => {
            let path = "/api/google/accounts";
            engine_within(LOCAL_TIMEOUT, &client, Method::GET, path, None).await
        }
        Err(e) => Err(e),
    };
    Ok(match listed {
        Ok(v) => GoogleOverview {
            enabled: true,
            accounts: list(v, "accounts"),
            error: None,
        },
        Err(e) => GoogleOverview {
            enabled: true,
            accounts: json!([]),
            error: Some(e),
        },
    })
}

#[tauri::command]
pub async fn set_google_enabled(app: AppHandle, enabled: bool) -> Result<(), String> {
    change(&app, |cfg| cfg.google_enabled = enabled)?;
    super::mcp_servers::apply(&app, "google", "Google").await
}

fn read_client_file(path: &PathBuf) -> Result<String, String> {
    let size = std::fs::metadata(path)
        .map_err(|e| format!("The file could not be read: {e}"))?
        .len();
    if size > MAX_CLIENT_FILE {
        return Err("That is not the file Google's setup page downloads.".into());
    }
    std::fs::read_to_string(path).map_err(|e| format!("The file could not be read: {e}"))
}

/// Let the user pick the client file. Returns its name alone.
#[tauri::command]
pub async fn google_pick_client_file(app: AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;

    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut dialog = app.dialog().file();
    // Android greys out a download it does not know to be JSON.
    #[cfg(not(target_os = "android"))]
    {
        dialog = dialog.add_filter("JSON file", &["json"]);
    }
    if let Ok(downloads) = app.path().download_dir() {
        dialog = dialog.set_directory(downloads);
    }
    dialog.pick_file(move |picked| {
        let _ = tx.send(picked);
    });
    let Some(picked) = rx.await.map_err(|_| "No file was chosen.".to_string())? else {
        return Ok(None);
    };
    let path = PathBuf::from(picked.to_string());
    let (app2, picked) = (app.clone(), path.clone());
    let name = tokio::task::spawn_blocking(move || {
        let file = Picked::open(&app2, &picked)?;
        let name = file.name.clone();
        // Read here only to say at once when it cannot be the right one.
        file.text().map(|_| name)
    })
    .await
    .map_err(|e| e.to_string())??;
    *CLIENT_FILE.lock().unwrap() = Some(path);
    Ok(Some(name))
}

/// Delete the client file that was picked: the engine has what it needs.
#[tauri::command]
pub fn google_delete_client_file() -> Result<(), String> {
    let mut kept = CLIENT_FILE.lock().unwrap();
    if let Some(path) = kept.as_ref() {
        std::fs::remove_file(path).map_err(|e| format!("The file could not be deleted: {e}"))?;
    }
    *kept = None;
    Ok(())
}

#[derive(Deserialize)]
pub struct GoogleSignIn {
    /// An account already there, or `None` for a new one.
    account: Option<String>,
    name: String,
    services: Vec<String>,
    /// Ask Google for permission to change things, not only to read.
    can_write: bool,
    /// With that, also Drive files Kitty did not make.
    all_files: bool,
    /// Use the file picked last, rather than what the account has.
    use_client_file: bool,
}

/// Sign an account in, or in again: opens Google's page in the user's own
/// browser and waits until they are done there. Returns the account's id.
#[tauri::command]
pub async fn google_sign_in(app: AppHandle, request: GoogleSignIn) -> Result<String, String> {
    let client = ensure_client(&app)?;
    let client_file = if request.use_client_file {
        let path = CLIENT_FILE
            .lock()
            .unwrap()
            .clone()
            .ok_or("Choose the file you downloaded from Google first.")?;
        Some(
            {
                let app = app.clone();
                tokio::task::spawn_blocking(move || Picked::open(&app, &path)?.text()).await
            }
            .map_err(|e| e.to_string())??,
        )
    } else {
        None
    };
    let started = engine(
        &client,
        Method::POST,
        "/api/google/sign-in",
        Some(&json!({
            "account": request.account.unwrap_or_default(),
            "name": request.name,
            "services": request.services,
            "can_write": request.can_write,
            "all_files": request.all_files,
            "client_file": client_file,
        })),
    )
    .await?;
    let (Some(id), Some(url)) = (started["id"].as_str(), started["url"].as_str()) else {
        return Err("Kitty's engine sent an unreadable answer.".into());
    };
    // Google's answer comes to an address of this process, which Android may
    // freeze while the browser is in front.
    #[cfg(target_os = "android")]
    let _awake = Awake::hold(&app, id);
    *SIGN_IN_PAGE.lock().unwrap() = Some(url.to_string());
    let done = match super::file::open_url(app.clone(), url.to_string()) {
        Ok(()) => wait_for_sign_in(&client, id).await,
        Err(e) => {
            tracing::warn!("the browser did not open for a Google sign-in: {e}");
            Err("Your browser did not open.".to_string())
        }
    };
    // A second sign-in may have taken this one's place.
    let ours = {
        let mut page = SIGN_IN_PAGE.lock().unwrap();
        let ours = page.as_deref() == Some(url);
        if ours {
            *page = None;
        }
        ours
    };
    // Nobody hears of it any more, so it must not go on: a no-op when it was
    // the sign-in that ended.
    if done.is_err() && ours {
        let _ = engine(&client, Method::DELETE, "/api/google/sign-in", None).await;
    }
    done
}

/// Wait for the browser, and return the connected account.
async fn wait_for_sign_in(client: &BigTinyClient, id: &str) -> Result<String, String> {
    let path = format!("/api/google/sign-in/{id}?wait_secs=20");
    loop {
        let state = engine(client, Method::GET, &path, None).await?;
        match state["state"].as_str() {
            Some("waiting") => {}
            Some("connected") => {
                return Ok(state["account"].as_str().unwrap_or_default().to_string())
            }
            _ => {
                return Err(state["message"]
                    .as_str()
                    .unwrap_or("The sign-in did not finish.")
                    .to_string())
            }
        }
    }
}

/// Open Google's page again, for a user who closed it.
#[tauri::command]
pub fn google_reopen_sign_in(app: AppHandle) -> Result<(), String> {
    let page = SIGN_IN_PAGE.lock().unwrap().clone();
    super::file::open_url(app, page.ok_or("That sign-in is over.")?)
}

/// Keeps Kitty running behind the browser, for as long as it lives.
#[cfg(target_os = "android")]
struct Awake(String);

#[cfg(target_os = "android")]
impl Awake {
    /// Under the sign-in's own id: one that took another's place must not be
    /// let go of when that one ends.
    fn hold(app: &AppHandle, id: &str) -> Self {
        let key = format!("google-sign-in:{id}");
        crate::android::turn_service::hold(
            app,
            &key,
            crate::working::Stop::GoogleSignIn,
            Some("Connecting Google"),
        );
        Self(key)
    }
}

#[cfg(target_os = "android")]
impl Drop for Awake {
    fn drop(&mut self) {
        crate::android::turn_service::release(&self.0);
    }
}

/// Stop waiting for the browser.
#[tauri::command]
pub async fn google_cancel_sign_in(app: AppHandle) -> Result<(), String> {
    let client = ensure_client(&app)?;
    engine(&client, Method::DELETE, "/api/google/sign-in", None)
        .await
        .map(|_| ())
}

/// Ask each of an account's services for a little: `[{service, message}]` for
/// those that do not answer.
#[tauri::command]
pub async fn google_check_account(app: AppHandle, id: String) -> Result<Value, String> {
    let client = ensure_client(&app)?;
    let path = format!("/api/google/accounts/{id}/check");
    let answer = engine(&client, Method::POST, &path, None).await?;
    Ok(list(answer, "problems"))
}

/// Call an account something else.
#[tauri::command]
pub async fn google_rename_account(app: AppHandle, id: String, name: String) -> Result<(), String> {
    let client = ensure_client(&app)?;
    let (path, body) = (
        format!("/api/google/accounts/{id}"),
        json!({ "name": name }),
    );
    engine_within(LOCAL_TIMEOUT, &client, Method::PUT, &path, Some(&body)).await?;
    // Chats and the provider form show the name too.
    let _ = app.emit("config://changed", ());
    Ok(())
}

/// Disconnect: take Kitty's access back at Google and forget the account.
/// `false` when Google did not confirm it.
#[tauri::command]
pub async fn google_remove_account(app: AppHandle, id: String) -> Result<bool, String> {
    let client = ensure_client(&app)?;
    let path = format!("/api/google/accounts/{id}");
    let gone = engine(&client, Method::DELETE, &path, None).await?;
    // The account is gone whatever happens here; a switch left behind names
    // nothing.
    if let Err(e) = change(&app, |cfg| access::forget_google_account(cfg, &id)) {
        tracing::warn!("could not forget a Google account's switches: {e}");
    }
    if let Err(e) = crate::bigtiny::providers::sync_all_providers(&app).await {
        tracing::warn!("could not sync providers after disconnecting a Google account: {e}");
    }
    Ok(gone["revoked"] == true)
}

/// Set which providers' models may use an account, by provider id.
#[tauri::command]
pub async fn set_google_account_access(
    app: AppHandle,
    id: String,
    levels: BTreeMap<String, Level>,
) -> Result<(), String> {
    change(&app, |cfg| access::set_google_account(cfg, &id, &levels))?;
    crate::bigtiny::providers::sync_all_providers(&app).await
}

/// One account a chat may use, and whether the chat is kept from it.
#[derive(Debug, PartialEq, Serialize)]
pub struct ChatAccount {
    id: String,
    name: String,
    email: String,
    on: bool,
}

/// Pure: the accounts a chat's provider may use, and which of them the chat
/// does. `only` is its `google_only`.
fn chat_accounts(accounts: &Value, policy: &AccessPolicy, only: &Value) -> Vec<ChatAccount> {
    let text = |a: &Value, key: &str| a[key].as_str().unwrap_or_default().to_string();
    accounts
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| policy.google(&format!("{GOOGLE_ACCOUNT}{}", text(a, "id"))) != Level::Off)
        .map(|a| ChatAccount {
            id: text(a, "id"),
            name: text(a, "name"),
            email: text(a, "email"),
            on: match only {
                Value::Null => true,
                Value::Array(ids) => ids.contains(&a["id"]),
                _ => false,
            },
        })
        .collect()
}

/// What the engine keeps on a chat. Not being able to read it is an error: it
/// decides what may leave the chat.
async fn chat_meta(client: &BigTinyClient, session_id: &str) -> Result<Value, String> {
    use crate::bigtiny::sessions;
    sessions::session_row(client, session_id)
        .await
        .map(|row| sessions::metadata_of(&row))
        .ok_or_else(|| "Kitty could not read this chat from its engine.".to_string())
}

/// The Google accounts a chat could use. None while Google is off.
#[tauri::command]
pub async fn google_chat_accounts(
    app: AppHandle,
    session_id: String,
) -> Result<Vec<ChatAccount>, String> {
    use crate::bigtiny::sessions;
    if !enabled(&app) {
        return Ok(Vec::new());
    }
    let client = ensure_client(&app)?;
    let (all, meta) = tokio::join!(
        google_overview(app.clone()),
        chat_meta(&client, &session_id)
    );
    let (all, meta) = (all?, meta?);
    if let Some(why) = all.error {
        return Err(why);
    }
    let policy = sessions::card_policy(&app, meta["provider"].as_str()).unwrap_or_default();
    Ok(chat_accounts(&all.accounts, &policy, &meta["google_only"]))
}

/// Keep a chat to these accounts, or (`None`) to whatever its provider may
/// use. From its next turn on.
#[tauri::command]
pub async fn set_google_chat_accounts(
    app: AppHandle,
    session_id: String,
    only: Option<Vec<String>>,
) -> Result<(), String> {
    ensure_client(&app)?
        .patch_json(
            &format!("/api/chat/{session_id}/config"),
            &json!({ "google_only": only }),
        )
        .await?;
    // The same chat may be open in another window.
    let _ = app.emit("session://access", json!({ "sessionId": session_id }));
    Ok(())
}

/// Whether `to` may read less of Google than a chat on `from` could: what the
/// chat holds may then not go along. With `full` access the chat could read
/// every service of its accounts.
fn reads_less(from: Option<AccessPolicy>, full: bool, to: Option<&AccessPolicy>) -> bool {
    let (Some(mut from), Some(to)) = (from, to) else {
        return true;
    };
    if full {
        for id in GOOGLE_CAPABILITIES {
            from.levels.insert(id.to_string(), Level::On);
        }
    }
    !to.reads_as_much_google_as(&from)
}

/// Whether a chat holds something from Google that the models of `provider_id`
/// (a setup) may not read, so moving the chat there is a question.
#[tauri::command]
pub async fn google_stays_behind(
    app: AppHandle,
    session_id: String,
    provider_id: String,
) -> Result<bool, String> {
    use crate::bigtiny::sessions;
    let client = ensure_client(&app)?;
    let meta = chat_meta(&client, &session_id).await?;
    // Its own provider has it all already.
    if meta["has_google_content"] != true || meta["provider"] == provider_id.as_str() {
        return Ok(false);
    }
    // A chat that does not say which provider it is on may have been on any.
    let from = meta["provider"]
        .as_str()
        .filter(|id| !id.is_empty())
        .and_then(|id| sessions::card_policy(&app, Some(id)));
    let to = sessions::card_policy(&app, Some(&provider_id));
    Ok(reads_less(from, meta["access_full"] == true, to.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_engines_reason_is_what_the_user_reads() {
        let mut server = mockito::Server::new_async().await;
        for (path, status, body) in [
            (
                "/refused",
                400,
                r#"{"error":"Choose at least one Google service."}"#,
            ),
            ("/old", 404, ""),
        ] {
            server
                .mock("GET", path)
                .with_status(status)
                .with_body(body)
                .create_async()
                .await;
        }
        let client = BigTinyClient::new(server.url(), None);
        let said = engine(&client, Method::GET, "/refused", None).await;
        assert_eq!(said.unwrap_err(), "Choose at least one Google service.");
        let said = engine(&client, Method::GET, "/old", None).await;
        assert!(said.unwrap_err().contains("restart"));
    }

    #[test]
    fn a_list_is_always_a_list() {
        assert_eq!(list(json!({"problems": [1]}), "problems"), json!([1]));
        assert_eq!(list(json!({}), "problems"), json!([]));
        assert_eq!(list(Value::Null, "problems"), json!([]));
    }

    #[test]
    fn a_file_too_large_to_be_googles_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.json");
        std::fs::write(&path, vec![b' '; MAX_CLIENT_FILE as usize + 1]).unwrap();
        assert!(read_client_file(&path).is_err());
    }

    #[test]
    fn a_chat_is_shown_only_the_accounts_its_provider_may_use() {
        let accounts = json!([
            {"id": "a", "name": "Home", "email": "a@example.com"},
            {"id": "b", "name": "Work", "email": "b@example.com"},
            {"id": "c", "name": "Club", "email": "c@example.com"},
        ]);
        let policy = AccessPolicy {
            levels: [
                ("google_account:a", Level::On),
                ("google_account:b", Level::On),
            ]
            .map(|(k, v)| (k.to_string(), v))
            .into(),
            ..Default::default()
        };
        let on = |only: Value| -> Vec<(String, bool)> {
            chat_accounts(&accounts, &policy, &only)
                .into_iter()
                .map(|a| (a.name, a.on))
                .collect()
        };
        let named = |home, work| vec![("Home".to_string(), home), ("Work".to_string(), work)];
        assert_eq!(on(Value::Null), named(true, true));
        assert_eq!(on(json!(["b", "c"])), named(false, true));
        assert_eq!(on(json!([])), named(false, false));
    }

    #[test]
    fn a_chat_with_google_in_it_goes_only_where_as_much_may_be_read() {
        let policy = |levels: &[(&str, Level)]| AccessPolicy {
            levels: levels.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            ..Default::default()
        };
        let both = policy(&[
            ("google_account:a1", Level::On),
            ("google_gmail_read", Level::On),
        ]);
        let asks = policy(&[
            ("google_account:a1", Level::On),
            ("google_gmail_read", Level::Ask),
        ]);
        let writes = policy(&[
            ("google_account:a1", Level::On),
            ("google_gmail_read", Level::On),
            ("google_gmail_write", Level::On),
        ]);
        let no_account = policy(&[("google_gmail_read", Level::On)]);
        let less = |from: &AccessPolicy, full, to| reads_less(Some(from.clone()), full, Some(to));
        assert!(!less(&both, false, &asks));
        assert!(!less(&asks, false, &both));
        assert!(!less(&writes, false, &both), "writing shows nothing more");
        assert!(less(&both, false, &no_account));
        assert!(less(&both, true, &both), "it could read all of Google");
        assert!(
            less(&no_account, false, &both),
            "what it read before is not known"
        );
        assert!(
            reads_less(None, false, Some(&both)),
            "where it was is not known"
        );
    }
}
