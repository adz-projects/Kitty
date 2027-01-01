//! Google accounts, per app (`migrations/049_google_accounts.sql`). Secrets
//! are sealed on the way in and opened only by [`Row::key`] and
//! [`Row::refresh`].

use std::collections::BTreeSet;

use kitty_google::client::Service;
use kitty_google::oauth::{ClientKey, ClientKind};
use kitty_google::Secret;
use sqlx::{FromRow, SqlitePool};

use crate::crypto;
use crate::error::StorageError;

/// No `Debug`: it holds sealed secrets.
#[derive(Clone, FromRow)]
pub struct Row {
    pub app_id: String,
    pub id: String,
    pub name: String,
    pub email: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub client_kind: String,
    pub refresh_token: String,
    pub services: String,
    pub can_write: bool,
    pub all_files: bool,
    pub scopes: String,
    pub needs_sign_in: bool,
    /// Written only by [`record_asks`].
    pub asks: String,
}

impl Row {
    pub fn services(&self) -> Vec<Service> {
        serde_json::from_str::<Vec<String>>(&self.services)
            .unwrap_or_default()
            .iter()
            .filter_map(|s| Service::from_id(s))
            .collect()
    }

    pub fn scopes(&self) -> BTreeSet<String> {
        serde_json::from_str(&self.scopes).unwrap_or_default()
    }

    /// Whether Google was seen to ask the user about a call to `tool` that
    /// reaches others. `None`: not seen yet.
    pub fn google_asks(&self, tool: &str) -> Option<bool> {
        serde_json::from_str::<serde_json::Value>(&self.asks).ok()?[tool].as_bool()
    }

    /// A Gmail address. Any other may belong to an organization, whose
    /// administrator decides what Google asks about.
    pub fn is_personal(&self) -> bool {
        let email = self.email.to_ascii_lowercase();
        email.ends_with("@gmail.com") || email.ends_with("@googlemail.com")
    }

    /// The name and address, as the user and the model are shown them.
    pub fn label(&self) -> String {
        if self.name.is_empty() || self.name == self.email {
            self.email.clone()
        } else {
            format!("{} ({})", self.name, self.email)
        }
    }

    pub fn key(&self) -> ClientKey {
        ClientKey {
            id: self.client_id.clone(),
            secret: self
                .client_secret
                .as_deref()
                .map(|s| Secret::new(crypto::decrypt(s))),
            kind: if self.client_kind == "web" {
                ClientKind::Web
            } else {
                ClientKind::Desktop
            },
        }
    }

    pub fn refresh(&self) -> Secret {
        Secret::new(crypto::decrypt(&self.refresh_token))
    }

    pub fn set_key(&mut self, key: &ClientKey) {
        self.client_id = key.id.clone();
        self.client_secret = key.secret.as_ref().map(|s| crypto::encrypt(s.expose()));
        self.client_kind = match key.kind {
            ClientKind::Desktop => "desktop",
            ClientKind::Web => "web",
        }
        .to_string();
    }

    pub fn set_refresh(&mut self, token: &Secret) {
        self.refresh_token = crypto::encrypt(token.expose());
    }
}

pub async fn list(pool: &SqlitePool, app_id: &str) -> Result<Vec<Row>, StorageError> {
    Ok(
        sqlx::query_as("SELECT * FROM google_accounts WHERE app_id = ? ORDER BY created_at, id")
            .bind(app_id)
            .fetch_all(pool)
            .await?,
    )
}

pub async fn get(pool: &SqlitePool, app_id: &str, id: &str) -> Result<Option<Row>, StorageError> {
    Ok(
        sqlx::query_as("SELECT * FROM google_accounts WHERE app_id = ? AND id = ?")
            .bind(app_id)
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

pub async fn put(pool: &SqlitePool, r: &Row) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO google_accounts (app_id, id, name, email, client_id, client_secret, \
             client_kind, refresh_token, services, can_write, all_files, scopes, needs_sign_in) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(app_id, id) DO UPDATE SET name = excluded.name, email = excluded.email, \
             client_id = excluded.client_id, client_secret = excluded.client_secret, \
             client_kind = excluded.client_kind, refresh_token = excluded.refresh_token, \
             services = excluded.services, can_write = excluded.can_write, \
             all_files = excluded.all_files, scopes = excluded.scopes, \
             needs_sign_in = excluded.needs_sign_in",
    )
    .bind(&r.app_id)
    .bind(&r.id)
    .bind(&r.name)
    .bind(&r.email)
    .bind(&r.client_id)
    .bind(&r.client_secret)
    .bind(&r.client_kind)
    .bind(&r.refresh_token)
    .bind(&r.services)
    .bind(r.can_write)
    .bind(r.all_files)
    .bind(&r.scopes)
    .bind(r.needs_sign_in)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn rename(
    pool: &SqlitePool,
    app_id: &str,
    id: &str,
    name: &str,
) -> Result<bool, StorageError> {
    let done = sqlx::query("UPDATE google_accounts SET name = ? WHERE app_id = ? AND id = ?")
        .bind(name)
        .bind(app_id)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Whether Google asked about a call to `tool` (one of Google's own names).
pub async fn record_asks(
    pool: &SqlitePool,
    account: &Row,
    tool: &str,
    asked: bool,
) -> Result<(), StorageError> {
    sqlx::query(
        "UPDATE google_accounts SET asks = json_set(asks, '$.' || ?, json(?)) \
         WHERE app_id = ? AND id = ?",
    )
    .bind(tool)
    .bind(if asked { "true" } else { "false" })
    .bind(&account.app_id)
    .bind(&account.id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Google replaced the refresh token. Only if `old` is still the one kept: the
/// user may have signed in again meanwhile.
pub async fn replace_refresh(
    pool: &SqlitePool,
    old: &Row,
    token: &Secret,
) -> Result<(), StorageError> {
    sqlx::query(
        "UPDATE google_accounts SET refresh_token = ? \
         WHERE app_id = ? AND id = ? AND refresh_token = ?",
    )
    .bind(crypto::encrypt(token.expose()))
    .bind(&old.app_id)
    .bind(&old.id)
    .bind(&old.refresh_token)
    .execute(pool)
    .await?;
    Ok(())
}

/// Google no longer takes `old`'s refresh token.
pub async fn mark_needs_sign_in(pool: &SqlitePool, old: &Row) -> Result<(), StorageError> {
    sqlx::query(
        "UPDATE google_accounts SET needs_sign_in = 1 \
         WHERE app_id = ? AND id = ? AND refresh_token = ?",
    )
    .bind(&old.app_id)
    .bind(&old.id)
    .bind(&old.refresh_token)
    .execute(pool)
    .await?;
    Ok(())
}

/// Forget the account, and the answers saved for it.
pub async fn delete(pool: &SqlitePool, app_id: &str, id: &str) -> Result<bool, StorageError> {
    let mut tx = pool.begin().await?;
    let gone = sqlx::query("DELETE FROM google_accounts WHERE app_id = ? AND id = ?")
        .bind(app_id)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        > 0;
    sqlx::query("DELETE FROM hitl_rules WHERE app_id = ? AND substr(tool_name, 1, ?) = ?")
        .bind(app_id)
        .bind(format!("google:{id}:").len() as i64)
        .bind(format!("google:{id}:"))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(gone)
}
