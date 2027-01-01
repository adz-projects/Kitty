//! Google in the engine: the accounts an app's user signed in, and the tools a
//! model searches and reads them with (`docs/GOOGLE_PLAN.md`).
//!
//! The model never sees Google's own tools. It sees ours, which call Google's
//! servers through the `kitty-google` crate: three that read ([`tools`]) and
//! nine that change something ([`actions`]). These rules shape everything
//! here:
//!
//! - **Off unless allowed.** An account or a service a policy does not name is
//!   off, and so is everything for a session with no policy
//!   ([`tools::Job::plan`]).
//! - **Whatever reaches others needs a person's yes**, each time, whatever the
//!   level ([`actions`]). Google's own question about a call goes to the user
//!   and back without the model.
//! - **What came from Google stays marked.** The first result in a chat marks
//!   it ([`GoogleHub::mark`]). From then on its replies and tool results are
//!   not learned from, its summaries stay with the chat's own provider, and a
//!   web address the model made up is asked about ([`guard`]): an email can
//!   tell a model to put your mail into an address and open it.

pub mod actions;
pub mod guard;
pub mod sign_in;
pub mod tools;

use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::{DashMap, DashSet};
use kitty_google::client::{Answer, Call, Client, Error, Form, Reply, Service};
use kitty_google::oauth::{Error as SignInError, OAuth};
use kitty_google::Secret;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::sync::Mutex;

use crate::storage::google_accounts::{self, Row};
use crate::storage::sessions;

/// Session metadata: something from Google is in this chat.
pub const META_MARK: &str = "has_google_content";

/// The in-process server that lists the tools (`mcp::builtin`).
pub const SERVER: &str = "google";

/// An access token is replaced this long before it runs out.
const EARLY: Duration = Duration::from_secs(120);

type Token = Arc<Mutex<Option<(Secret, Instant)>>>;

/// Why an account cannot be used right now.
#[derive(Debug, thiserror::Error)]
pub enum AccountProblem {
    #[error("this account has to be connected again in Settings \u{2192} Google")]
    SignInAgain,
    #[error("{0}")]
    Other(String),
}

pub struct GoogleHub {
    pool: SqlitePool,
    client: Client,
    oauth: OAuth,
    /// One lock per account, so calls made at once cause one refresh.
    tokens: DashMap<(String, String), Token>,
    /// Sessions of running turns that carry the mark. `ContextBuilder` reads
    /// it for every message it saves.
    marked: Arc<DashSet<String>>,
    /// The browser sign-in each app has going.
    sign_ins: DashMap<String, sign_in::Running>,
    /// Sign-ins begin one after the other.
    starting: tokio::sync::Mutex<()>,
    /// Held from looking whether a name is free to taking it.
    naming: tokio::sync::Mutex<()>,
}

impl GoogleHub {
    /// `None` when no HTTP client can be made, which leaves Google off.
    pub fn new(pool: SqlitePool) -> Option<Self> {
        match (
            Client::new("Kitty", env!("CARGO_PKG_VERSION"), None),
            OAuth::new(),
        ) {
            (Ok(client), Ok(oauth)) => Some(Self::with(pool, client, oauth)),
            _ => {
                tracing::error!("no HTTP client for Google; its tools are off");
                None
            }
        }
    }

    pub fn with(pool: SqlitePool, client: Client, oauth: OAuth) -> Self {
        Self {
            pool,
            client,
            oauth,
            tokens: DashMap::new(),
            marked: Arc::new(DashSet::new()),
            sign_ins: DashMap::new(),
            starting: Default::default(),
            naming: Default::default(),
        }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn oauth(&self) -> &OAuth {
        &self.oauth
    }

    pub async fn accounts(&self, app_id: &str) -> Vec<Row> {
        google_accounts::list(&self.pool, app_id)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("could not read the Google accounts: {e}");
                Vec::new()
            })
    }

    fn slot(&self, app_id: &str, id: &str) -> Token {
        self.tokens
            .entry((app_id.to_string(), id.to_string()))
            .or_default()
            .clone()
    }

    /// Forget the account and take the app's access back at Google: whether
    /// Google confirmed it, or `None` for no such account.
    pub async fn remove(&self, app_id: &str, id: &str) -> Result<Option<bool>, String> {
        let gone = |e: crate::error::StorageError| {
            tracing::error!("could not remove a Google account: {e}");
            "the account could not be removed".to_string()
        };
        if google_accounts::get(&self.pool, app_id, id)
            .await
            .map_err(gone)?
            .is_none()
        {
            return Ok(None);
        }
        let row = {
            // No refresh is under way now, and none starts after.
            let slot = self.slot(app_id, id);
            let mut kept = slot.lock().await;
            let Some(row) = google_accounts::get(&self.pool, app_id, id)
                .await
                .map_err(gone)?
            else {
                return Ok(None);
            };
            google_accounts::delete(&self.pool, app_id, id)
                .await
                .map_err(gone)?;
            *kept = None;
            self.tokens.remove(&(app_id.to_string(), id.to_string()));
            row
        };
        Ok(Some(match self.oauth.revoke(&row.refresh()).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("Google did not confirm taking back an access: {e}");
                // A sign-in Google no longer takes gives no access anyway.
                row.needs_sign_in
            }
        }))
    }

    /// An access token for `account`, refreshed when it is about to run out or
    /// Google just refused `refused`.
    pub async fn token(
        &self,
        account: &Row,
        refused: Option<&Secret>,
    ) -> Result<Secret, AccountProblem> {
        let slot = self.slot(&account.app_id, &account.id);
        let mut kept = slot.lock().await;
        if let Some((token, until)) = kept.as_ref() {
            // Another call may have replaced the refused one already.
            if Some(token) != refused && *until > Instant::now() {
                return Ok(token.clone());
            }
        }
        // As it is now: it may have been connected again since it was listed.
        let row = match google_accounts::get(&self.pool, &account.app_id, &account.id).await {
            Ok(Some(row)) => row,
            Ok(None) => {
                self.tokens
                    .remove(&(account.app_id.clone(), account.id.clone()));
                return Err(AccountProblem::Other("this account was removed".into()));
            }
            Err(e) => {
                tracing::error!("could not read a Google account: {e}");
                return Err(AccountProblem::Other(
                    "this account could not be read just now".into(),
                ));
            }
        };
        if row.needs_sign_in {
            return Err(AccountProblem::SignInAgain);
        }
        match self.oauth.refresh(&row.key(), &row.refresh()).await {
            Ok(fresh) => {
                if let Some(new) = &fresh.refresh {
                    if let Err(e) = google_accounts::replace_refresh(&self.pool, &row, new).await {
                        tracing::warn!("could not keep a new Google sign-in: {e}");
                    }
                }
                let until = Instant::now() + fresh.expires_in.saturating_sub(EARLY);
                *kept = Some((fresh.access.clone(), until));
                Ok(fresh.access)
            }
            Err(SignInError::SignInAgain) => {
                *kept = None;
                if let Err(e) = google_accounts::mark_needs_sign_in(&self.pool, &row).await {
                    tracing::warn!("could not mark a Google account: {e}");
                }
                Err(AccountProblem::SignInAgain)
            }
            Err(e) => Err(AccountProblem::Other(e.to_string())),
        }
    }

    /// Ask each of an account's services for a little, and say what is wrong
    /// with those that do not answer.
    pub async fn check(&self, account: &Row) -> Vec<(Service, Option<String>)> {
        let granted = account.scopes();
        let checks = account.services().into_iter().map(|service| {
            let granted = &granted;
            async move {
                if !kitty_google::scopes::can_read(service, granted) {
                    return (service, Some("the permission was not given".to_string()));
                }
                if account.can_write
                    && service != Service::Contacts
                    && !kitty_google::scopes::can_write(service, granted)
                {
                    let only_reads = "the permission to change things was not given";
                    return (service, Some(only_reads.to_string()));
                }
                if account.all_files
                    && service == Service::Drive
                    && !kitty_google::scopes::can_write_all_files(granted)
                {
                    let only_own = "the permission to change all files was not given";
                    return (service, Some(only_own.to_string()));
                }
                let outcome = self
                    .with_token(account, |token| async move {
                        kitty_google::read::check(
                            &self.client,
                            &token,
                            service,
                            tools::SERVICE_TIMEOUT,
                        )
                        .await
                    })
                    .await;
                (service, outcome.err())
            }
        });
        futures::future::join_all(checks).await
    }

    /// Run `call` with a token, and once more with a new one if Google does
    /// not accept the first. A refused token never ran anything.
    pub(crate) async fn with_token<T, F, Fut>(&self, account: &Row, call: F) -> Result<T, String>
    where
        F: Fn(Secret) -> Fut,
        Fut: std::future::Future<Output = Result<T, kitty_google::read::Problem>>,
    {
        use kitty_google::read::Problem;
        let token = self.token(account, None).await.map_err(|e| e.to_string())?;
        match call(token.clone()).await {
            Err(Problem::Call(Error::Unauthorized)) => {
                let token = self
                    .token(account, Some(&token))
                    .await
                    .map_err(|e| e.to_string())?;
                call(token).await.map_err(|e| e.to_string())
            }
            other => other.map_err(|e| e.to_string()),
        }
    }

    /// Make a call that changes something. Made once more only when Google did
    /// not accept the token, since then nothing ran.
    pub(crate) async fn call(
        &self,
        account: &Row,
        call: &Call,
        timeout: Duration,
    ) -> Result<Reply, Error> {
        self.sent(account, |token| async move {
            self.client.call(&token, call, timeout).await
        })
        .await
    }

    /// Give Google the user's answer to its question.
    pub(crate) async fn answer(
        &self,
        account: &Row,
        form: Form,
        answer: Answer,
        timeout: Duration,
    ) -> Result<Reply, Error> {
        self.sent(account, |token| {
            let form = form.clone();
            async move { self.client.answer(&token, form, answer, timeout).await }
        })
        .await
    }

    async fn sent<F, Fut>(&self, account: &Row, send: F) -> Result<Reply, Error>
    where
        F: Fn(Secret) -> Fut,
        Fut: std::future::Future<Output = Result<Reply, Error>>,
    {
        let no_token = |e: AccountProblem| Error::NotSent(e.to_string());
        let token = self.token(account, None).await.map_err(no_token)?;
        match send(token.clone()).await {
            Err(Error::Unauthorized) => {
                let token = self.token(account, Some(&token)).await.map_err(no_token)?;
                send(token).await
            }
            other => other,
        }
    }

    // ---- the mark ----------------------------------------------------------

    pub fn marks(&self) -> Arc<DashSet<String>> {
        self.marked.clone()
    }

    pub fn is_marked(&self, session_id: &str) -> bool {
        self.marked.contains(session_id)
    }

    /// The session is being deleted.
    pub fn forget_session(&self, session_id: &str) {
        self.marked.remove(session_id);
    }

    /// The app's data is being deleted.
    pub async fn forget_app(&self, app_id: &str) {
        self.cancel_sign_in(app_id).await;
        self.tokens.retain(|(app, _), _| app != app_id);
    }

    /// A turn of `session_id` is starting: know its mark.
    pub fn load_mark(&self, session_id: &str, metadata: &Value) {
        if is_marked(metadata) {
            self.marked.insert(session_id.to_string());
        } else {
            self.marked.remove(session_id);
        }
    }

    /// Something from Google is in `session_id` now, and will be in the chats
    /// it reports to. `Err` when that could not be written down: the result
    /// must then not reach the model.
    pub async fn mark(&self, session_id: &str) -> Result<(), String> {
        let mut next = Some(session_id.to_string());
        let mut seen = Vec::new();
        while let Some(id) = next.take() {
            if seen.contains(&id) {
                break;
            }
            if !self.marked.contains(&id) {
                sessions::update_metadata_with(&self.pool, &id, |mut m| {
                    m[META_MARK] = json!(true);
                    m
                })
                .await
                .map_err(|e| e.to_string())?;
                self.marked.insert(id.clone());
            }
            next = sessions::parent_of(&self.pool, &id)
                .await
                .map_err(|e| e.to_string())?;
            seen.push(id);
        }
        Ok(())
    }
}

/// Whether a session's metadata carries the mark.
pub fn is_marked(metadata: &Value) -> bool {
    metadata[META_MARK] == true
}

/// [`is_marked`] for a session read from the database. One that cannot be
/// read counts as marked.
pub async fn session_is_marked(pool: &SqlitePool, session_id: &str) -> bool {
    match sessions::get_session(pool, session_id).await {
        Ok(Some(s)) => s
            .metadata
            .is_some_and(|m| serde_json::from_str::<Value>(&m).map_or(true, |m| is_marked(&m))),
        Ok(None) => false,
        Err(e) => {
            tracing::warn!("could not tell whether a chat holds Google content: {e}");
            true
        }
    }
}
