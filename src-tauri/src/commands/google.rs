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

use bigtiny2_protocol::access::{GOOGLE, GOOGLE_ACCOUNT};
use bigtiny2_protocol::{AccessPolicy, Level};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::bigtiny::client::{ensure_client, BigTinyClient};
use crate::config;
use crate::config::providers::access;
use crate::state::AppState;

/// Largest client file read. Google's is under 1 KB.
const MAX_CLIENT_FILE: u64 = 64 * 1024;

/// The file the user picked, until the account is connected and they have
/// said whether to delete it.
static CLIENT_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// What was picked, as a path that can be read. Android hands back an address
/// inside another app: its text goes through a private copy, which
/// [`Picked::text`] removes.
struct Picked {
    path: PathBuf,
    /// Made by Kitty, in a folder of its own.
    copied: bool,
}

impl Picked {
    #[cfg(not(target_os = "android"))]
    fn open(_: &AppHandle, picked: &std::path::Path) -> Result<Self, String> {
        Ok(Self {
            path: picked.to_path_buf(),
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
        )?;
        Ok(Self {
            path: copy.path.into(),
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
    error: Option<String>,
}

/// One engine call, with the engine's own sentence when it refuses.
async fn engine(
    client: &BigTinyClient,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, String> {
    let mut request = client.request_long(method, path);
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

#[tauri::command]
pub async fn google_overview(app: AppHandle) -> Result<GoogleOverview, String> {
    let enabled = app
        .state::<AppState>()
        .config
        .lock()
        .unwrap()
        .google_enabled;
    let listed = match ensure_client(&app) {
        Ok(client) => engine(&client, Method::GET, "/api/google/accounts", None).await,
        Err(e) => Err(e),
    };
    Ok(match listed {
        Ok(v) => GoogleOverview {
            enabled,
            accounts: v["accounts"].clone(),
            error: None,
        },
        Err(e) => GoogleOverview {
            enabled,
            accounts: json!([]),
            error: Some(e),
        },
    })
}

#[tauri::command]
pub async fn set_google_enabled(app: AppHandle, enabled: bool) -> Result<(), String> {
    {
        let state = app.state::<AppState>();
        let mut cfg = state.config.lock().unwrap();
        cfg.google_enabled = enabled;
        config::save(&cfg).map_err(|e| e.to_string())?;
    }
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
    let mut dialog = app.dialog().file().add_filter("JSON file", &["json"]);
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
    // On Android it is an address, with nothing in it the user would know.
    let name = if cfg!(target_os = "android") {
        "The file you chose".to_string()
    } else {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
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

#[derive(Serialize)]
pub struct GoogleConnected {
    account: String,
    /// The services that do not answer yet: `{service, message}`.
    problems: Value,
}

/// Sign an account in, or in again: opens Google's page in the user's own
/// browser and waits until they are done there.
#[tauri::command]
pub async fn google_sign_in(
    app: AppHandle,
    request: GoogleSignIn,
) -> Result<GoogleConnected, String> {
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
    let _awake = Awake::hold(&app);
    super::file::open_url(app.clone(), url.to_string())?;
    let path = format!("/api/google/sign-in/{id}?wait_secs=20");
    let account = loop {
        let state = engine(&client, Method::GET, &path, None).await?;
        match state["state"].as_str() {
            Some("waiting") => {}
            Some("connected") => break state["account"].as_str().unwrap_or_default().to_string(),
            _ => {
                return Err(state["message"]
                    .as_str()
                    .unwrap_or("The sign-in did not finish.")
                    .to_string())
            }
        }
    };
    let problems = google_check_account(app, account.clone())
        .await
        .unwrap_or_else(|_| json!([]));
    Ok(GoogleConnected { account, problems })
}

/// Keeps Kitty running behind the browser, for as long as it lives.
#[cfg(target_os = "android")]
struct Awake;

#[cfg(target_os = "android")]
impl Awake {
    const KEY: &'static str = "google-sign-in";

    fn hold(app: &AppHandle) -> Self {
        crate::android::turn_service::hold(
            app,
            Self::KEY,
            crate::working::Stop::GoogleSignIn,
            Some("Connecting Google"),
        );
        Self
    }
}

#[cfg(target_os = "android")]
impl Drop for Awake {
    fn drop(&mut self) {
        crate::android::turn_service::release(Self::KEY);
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
    Ok(engine(&client, Method::POST, &path, None).await?["problems"].clone())
}

/// Disconnect: take Kitty's access back at Google and forget the account.
/// `false` when Google did not confirm it.
#[tauri::command]
pub async fn google_remove_account(app: AppHandle, id: String) -> Result<bool, String> {
    let client = ensure_client(&app)?;
    let path = format!("/api/google/accounts/{id}");
    let gone = engine(&client, Method::DELETE, &path, None).await?;
    {
        let state = app.state::<AppState>();
        let mut cfg = state.config.lock().unwrap();
        access::forget_google_account(&mut cfg, &id);
        config::save(&cfg).map_err(|e| e.to_string())?;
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
    {
        let state = app.state::<AppState>();
        let mut cfg = state.config.lock().unwrap();
        access::set_google_account(&mut cfg, &id, &levels);
        config::save(&cfg).map_err(|e| e.to_string())?;
    }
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

/// The Google accounts a chat could use. None while Google is off.
#[tauri::command]
pub async fn google_chat_accounts(
    app: AppHandle,
    session_id: String,
) -> Result<Vec<ChatAccount>, String> {
    use crate::bigtiny::sessions;
    let all = google_overview(app.clone()).await?;
    if !all.enabled {
        return Ok(Vec::new());
    }
    let meta = sessions::metadata(&ensure_client(&app)?, &session_id).await;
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
        .await
        .map(|_| ())
}

/// Whether `to` may read less of Google than `from`: what a chat on `from`
/// holds may then not go along.
fn reads_less(from: Option<&AccessPolicy>, to: Option<&AccessPolicy>) -> bool {
    let (Some(from), Some(to)) = (from, to) else {
        return true;
    };
    from.levels.keys().any(|id| {
        id.starts_with(GOOGLE) && from.google(id) != Level::Off && to.google(id) == Level::Off
    })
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
    let meta = sessions::metadata(&client, &session_id).await;
    if meta["has_google_content"] != true {
        return Ok(false);
    }
    let from = sessions::card_policy(&app, meta["provider"].as_str());
    let to = sessions::card_policy(&app, Some(&provider_id));
    Ok(reads_less(from.as_ref(), to.as_ref()))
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
        let no_account = policy(&[("google_gmail_read", Level::On)]);
        assert!(!reads_less(Some(&both), Some(&asks)));
        assert!(!reads_less(Some(&asks), Some(&both)));
        assert!(reads_less(Some(&both), Some(&no_account)));
        assert!(reads_less(None, Some(&both)), "where it was is not known");
    }
}
