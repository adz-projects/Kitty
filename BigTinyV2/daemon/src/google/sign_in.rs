//! Connecting an account: the browser sign-in, run by the engine so that the
//! client secret and the tokens never pass back out of it.
//!
//! The client opens the address [`start`] returns in the user's browser and
//! waits with [`GoogleHub::sign_in_outcome`]. Google answers on a loopback
//! address of this computer (`kitty_google::oauth`). An app has one sign-in
//! at a time: a new one replaces one left unfinished.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kitty_google::client::Service;
use kitty_google::oauth::{ClientKey, SignIn, Tokens};
use kitty_google::scopes::{self, Access};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::GoogleHub;
use crate::storage::google_accounts::{self, Row};

/// How long the user has to finish in the browser.
const WAIT: Duration = Duration::from_secs(5 * 60);

/// What the client asks to connect. Everything about an account is set here,
/// since changing its services or access needs Google's agreement again.
#[derive(Deserialize)]
pub struct Request {
    /// The account to sign in again. Left out for a new one.
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub name: String,
    /// The text of the client file Google's setup page downloads. Left out,
    /// the account's own, or `client_of`'s.
    #[serde(default)]
    pub client_file: Option<String>,
    /// Another account of this app to share the client with.
    #[serde(default)]
    pub client_of: Option<String>,
    pub services: Vec<String>,
    #[serde(default)]
    pub can_write: bool,
    #[serde(default)]
    pub all_files: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Outcome {
    Waiting,
    Connected { account: String },
    Failed { message: String },
}

pub(super) struct Running {
    id: String,
    outcome: watch::Receiver<Outcome>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Frees the loopback port too.
        self.task.abort();
    }
}

pub struct Started {
    pub id: String,
    /// To open in the user's own browser.
    pub url: String,
}

/// Begin. `Err` is for the user.
pub async fn start(
    hub: &Arc<GoogleHub>,
    app_id: &str,
    mut req: Request,
) -> Result<Started, String> {
    let new = req.account.is_empty();
    if new {
        // Short: a model copies it with every item it opens.
        req.account = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
    }
    let services: Vec<Service> = req
        .services
        .iter()
        .map(|s| Service::from_id(s).ok_or_else(|| format!("there is no Google service {s:?}")))
        .collect::<Result<_, _>>()?;
    if services.is_empty() {
        return Err("Choose at least one Google service.".into());
    }
    let stored = |id: String| async move {
        google_accounts::get(&hub.pool, app_id, &id)
            .await
            .map_err(not_read)
    };
    let name = req.name.trim().to_string();
    if !name.is_empty() {
        name_is_free(hub, app_id, &req.account, &name).await?;
    }
    let existing = stored(req.account.clone()).await?;
    if !new && existing.is_none() {
        return Err("That account is not connected any more.".into());
    }
    let key = match (&req.client_file, &req.client_of) {
        (Some(text), _) => ClientKey::from_file_text(text).map_err(|e| e.to_string())?,
        (None, Some(other)) => stored(other.clone())
            .await?
            .ok_or("the account to share a client with is gone")?
            .key(),
        (None, None) => existing
            .as_ref()
            .ok_or("Choose the client file you downloaded from Google.")?
            .key(),
    };
    let access = Access {
        write: req.can_write,
        all_files: req.can_write && req.all_files,
    };
    let wanted = scopes::wanted(&services, access);
    let wanted: Vec<&str> = wanted.iter().map(String::as_str).collect();

    // The port a web client needs must be free of an earlier attempt first.
    if let Some((_, mut old)) = hub.sign_ins.remove(app_id) {
        old.task.abort();
        let _ = (&mut old.task).await;
    }
    let sign_in = SignIn::start(&key, &wanted, existing.as_ref().map(|r| r.email.as_str()))
        .await
        .map_err(|e| e.to_string())?;
    let url = sign_in.url.clone();
    let id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = watch::channel(Outcome::Waiting);
    let task = {
        let (hub, app_id) = (hub.clone(), app_id.to_string());
        tokio::spawn(async move {
            let outcome = match sign_in.finish(hub.oauth(), WAIT).await {
                Ok(tokens) => hub
                    .keep(&app_id, &req, new, &services, access, &key, tokens)
                    .await
                    .map(|()| Outcome::Connected {
                        account: req.account.clone(),
                    }),
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(outcome.unwrap_or_else(|message| Outcome::Failed { message }));
        })
    };
    hub.sign_ins.insert(
        app_id.to_string(),
        Running {
            id: id.clone(),
            outcome: rx,
            task,
        },
    );
    Ok(Started { id, url })
}

fn not_read(e: crate::error::StorageError) -> String {
    tracing::error!("could not read or keep a Google account: {e}");
    "Kitty could not read or save its Google accounts.".to_string()
}

/// A model tells accounts apart by name, so no two have the same.
pub async fn name_is_free(
    hub: &GoogleHub,
    app_id: &str,
    account: &str,
    name: &str,
) -> Result<(), String> {
    let same = |a: &str| a.to_lowercase() == name.trim().to_lowercase();
    let taken = google_accounts::list(&hub.pool, app_id)
        .await
        .map_err(not_read)?
        .iter()
        .any(|r| r.id != account && (same(&r.name) || same(&r.email)));
    if taken {
        return Err(format!("Another account is already called {name}."));
    }
    Ok(())
}

impl GoogleHub {
    /// How sign-in `id` stands, waiting up to `wait` for it to end. `None`
    /// for one that was cancelled or replaced.
    pub async fn sign_in_outcome(&self, app_id: &str, id: &str, wait: Duration) -> Option<Outcome> {
        let mut rx = self
            .sign_ins
            .get(app_id)
            .filter(|r| r.id == id)
            .map(|r| r.outcome.clone())?;
        let ended = tokio::time::timeout(wait, rx.wait_for(|o| *o != Outcome::Waiting)).await;
        match ended {
            Err(_) => Some(Outcome::Waiting),
            Ok(Ok(o)) => Some(o.clone()),
            // Dropped without an answer: cancelled while this waited.
            Ok(Err(_)) => None,
        }
    }

    pub fn cancel_sign_in(&self, app_id: &str) {
        self.sign_ins.remove(app_id);
    }

    /// Store a finished sign-in.
    #[allow(clippy::too_many_arguments)]
    async fn keep(
        &self,
        app_id: &str,
        req: &Request,
        new: bool,
        services: &[Service],
        access: Access,
        key: &ClientKey,
        tokens: Tokens,
    ) -> Result<(), String> {
        let email = tokens
            .email
            .clone()
            .ok_or("Google did not say which account this is. Try again.")?;
        // Under the account's lock: it must not be removed meanwhile, and a
        // refresh of the old sign-in must not write over this one.
        let slot = self.slot(app_id, &req.account);
        let mut kept = slot.lock().await;
        let accounts = google_accounts::list(&self.pool, app_id)
            .await
            .map_err(not_read)?;
        let same = |a: &str| a.eq_ignore_ascii_case(&email);
        let existing = accounts.iter().find(|r| r.id == req.account);
        if !new && existing.is_none() {
            return Err("That account was disconnected meanwhile. Nothing was changed.".into());
        }
        if let Some(r) = existing.filter(|r| !same(&r.email)) {
            return Err(format!(
                "You signed in as {email}, but this account is {}. Nothing was changed.",
                r.email
            ));
        }
        if accounts
            .iter()
            .any(|r| r.id != req.account && same(&r.email))
        {
            return Err(format!("{email} is already connected."));
        }
        let refresh = tokens.refresh.as_ref().ok_or(
            "Google gave no lasting sign-in. Remove Kitty's access at \
             myaccount.google.com/connections, then connect again.",
        )?;
        let list = |l: Vec<&str>| serde_json::to_string(&l).unwrap_or_default();
        let mut row = Row {
            app_id: app_id.to_string(),
            id: req.account.clone(),
            name: match (req.name.trim(), existing) {
                ("", Some(r)) => r.name.clone(),
                ("", None) => email.clone(),
                (name, _) => name.chars().take(60).collect(),
            },
            email,
            client_id: String::new(),
            client_secret: None,
            client_kind: String::new(),
            refresh_token: String::new(),
            services: list(services.iter().map(|s| s.id()).collect()),
            can_write: access.write,
            all_files: access.all_files,
            scopes: list(tokens.granted.iter().map(String::as_str).collect()),
            needs_sign_in: false,
        };
        row.set_key(key);
        row.set_refresh(refresh);
        google_accounts::put(&self.pool, &row)
            .await
            .map_err(not_read)?;
        let until = Instant::now() + tokens.expires_in.saturating_sub(super::EARLY);
        *kept = Some((tokens.access, until));
        Ok(())
    }
}
