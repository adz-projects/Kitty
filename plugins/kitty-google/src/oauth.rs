//! Signing a Google account in, and keeping its access current.
//!
//! The user makes the client themselves on Google's page and gives Kitty the
//! file it downloads ([`ClientKey::from_file_text`]). Signing in happens in
//! their own browser and comes back to a listener on this computer
//! ([`SignIn`]). It leaves a refresh token, which the caller keeps sealed, and
//! which buys an access token for about an hour at a time ([`OAuth::refresh`]).
//!
//! Google cannot add a permission to a sign-in later for an installed app: a
//! change means signing in again for the whole list.

use std::collections::BTreeSet;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::Secret;

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long one browser connection may take to say what it wants.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Every cookie another program on this computer set for `localhost` comes
/// along, so it can be long.
const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// Where Google sends the browser back to for a "Web application" client. Such
/// a client accepts only addresses registered with it, port included.
pub const WEB_REDIRECT: &str = "http://localhost:47813/google";
const WEB_PORT: u16 = 47813;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientKind {
    /// Any port on this computer will do.
    Desktop,
    /// Only [`WEB_REDIRECT`].
    Web,
}

/// The user's own OAuth client.
#[derive(Debug, Clone)]
pub struct ClientKey {
    pub id: String,
    pub secret: Option<Secret>,
    pub kind: ClientKind,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("this is not the client file Google's setup page downloads")]
    NotAClientFile,
    #[error(
        "this client does not return to {WEB_REDIRECT}; add that address to it on Google's page"
    )]
    MissingRedirect,
    #[error("could not wait for the browser on this computer: {0}")]
    Listener(String),
    #[error("nobody finished signing in")]
    TimedOut,
    #[error("the sign-in was cancelled or refused ({0})")]
    Refused(String),
    /// The refresh token no longer works: the user has to sign in again.
    #[error("this account has to be signed in again")]
    SignInAgain,
    #[error("Google refused: {0}")]
    Google(String),
    #[error("Google could not be reached: {0}")]
    Unreachable(String),
}

impl ClientKey {
    /// Read the `client_secret_....json` Google's setup page downloads.
    pub fn from_file_text(text: &str) -> Result<Self, Error> {
        let v: Value = serde_json::from_str(text).map_err(|_| Error::NotAClientFile)?;
        let (body, kind) = if v["installed"].is_object() {
            (&v["installed"], ClientKind::Desktop)
        } else if v["web"].is_object() {
            (&v["web"], ClientKind::Web)
        } else {
            return Err(Error::NotAClientFile);
        };
        let id = body["client_id"].as_str().ok_or(Error::NotAClientFile)?;
        if id
            .strip_suffix(".apps.googleusercontent.com")
            .is_none_or(str::is_empty)
        {
            return Err(Error::NotAClientFile);
        }
        if kind == ClientKind::Web
            && !body["redirect_uris"]
                .as_array()
                .is_some_and(|l| l.iter().any(|u| u == WEB_REDIRECT))
        {
            return Err(Error::MissingRedirect);
        }
        Ok(Self {
            id: id.to_string(),
            secret: given(&body["client_secret"]),
            kind,
        })
    }
}

/// A secret that is there: an empty one is none.
fn given(v: &Value) -> Option<Secret> {
    v.as_str().filter(|s| !s.is_empty()).map(Secret::new)
}

/// What a finished sign-in, or a refresh, brings.
#[derive(Debug, Clone)]
pub struct Tokens {
    pub access: Secret,
    pub expires_in: Duration,
    /// Always there after a sign-in ([`SignIn::finish`] insists on it); on a
    /// refresh only when Google replaces the old one.
    pub refresh: Option<Secret>,
    /// The permissions given. The user can untick any of them.
    pub granted: BTreeSet<String>,
    /// The account's address, after a sign-in that asked for it.
    pub email: Option<String>,
}

pub struct OAuth {
    http: reqwest::Client,
    token_url: String,
    revoke_url: String,
}

impl OAuth {
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            http: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(unreachable)?,
            token_url: TOKEN_URL.to_string(),
            revoke_url: REVOKE_URL.to_string(),
        })
    }

    /// Use `url` for tokens and for revoking: for tests.
    #[doc(hidden)]
    pub fn at(mut self, url: &str) -> Self {
        self.token_url = url.to_string();
        self.revoke_url = url.to_string();
        self
    }

    async fn post(&self, url: &str, form: &[(&str, &str)]) -> Result<(u16, Value), Error> {
        let response = self
            .http
            .post(url)
            .form(form)
            .send()
            .await
            .map_err(unreachable)?;
        let status = response.status().as_u16();
        let body = response.bytes().await.map_err(unreachable)?;
        Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
    }

    async fn tokens(&self, key: &ClientKey, form: &[(&str, &str)]) -> Result<Tokens, Error> {
        let mut form = form.to_vec();
        form.push(("client_id", &key.id));
        if let Some(secret) = &key.secret {
            form.push(("client_secret", secret.expose()));
        }
        let (status, v) = self.post(&self.token_url, &form).await?;
        if !(200..300).contains(&status) {
            let code = v["error"].as_str().unwrap_or("no reason given");
            if code == "invalid_grant" {
                return Err(Error::SignInAgain);
            }
            return Err(Error::Google(match v["error_description"].as_str() {
                Some(why) => format!("{code}: {why}"),
                None => format!("{code} ({status})"),
            }));
        }
        Ok(Tokens {
            access: given(&v["access_token"])
                .ok_or_else(|| Error::Google("it sent no access token".into()))?,
            expires_in: Duration::from_secs(v["expires_in"].as_u64().unwrap_or(0)),
            refresh: given(&v["refresh_token"]),
            granted: v["scope"]
                .as_str()
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_string)
                .collect(),
            email: v["id_token"].as_str().and_then(email_in),
        })
    }

    /// A new access token. [`Error::SignInAgain`] when Google no longer takes
    /// the refresh token.
    pub async fn refresh(&self, key: &ClientKey, refresh: &Secret) -> Result<Tokens, Error> {
        self.tokens(
            key,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh.expose()),
            ],
        )
        .await
    }

    /// Take Kitty's access to the account away, at Google. One that is already
    /// gone counts as done.
    pub async fn revoke(&self, refresh: &Secret) -> Result<(), Error> {
        let (status, v) = self
            .post(&self.revoke_url, &[("token", refresh.expose())])
            .await?;
        match (status, v["error"].as_str()) {
            (200..=299, _) | (_, Some("invalid_token")) => Ok(()),
            (_, code) => Err(Error::Google(
                code.unwrap_or("it did not say why").to_string(),
            )),
        }
    }
}

fn unreachable(e: reqwest::Error) -> Error {
    Error::Unreachable(e.without_url().to_string())
}

/// The address in an ID token. It came straight from Google over TLS in answer
/// to our own request, so its signature is not checked again.
fn email_in(id_token: &str) -> Option<String> {
    let body = URL_SAFE_NO_PAD.decode(id_token.split('.').nth(1)?).ok()?;
    let claims: Value = serde_json::from_slice(&body).ok()?;
    claims["email"].as_str().map(str::to_string)
}

fn random_text() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// A sign-in under way: open [`SignIn::url`] in the user's browser, then
/// [`SignIn::finish`]. Dropping it cancels it.
pub struct SignIn {
    pub url: String,
    key: ClientKey,
    listener: TcpListener,
    /// The same port at `[::1]`, which is where some browsers look for the
    /// `localhost` of a web client first.
    listener6: Option<TcpListener>,
    redirect: String,
    path: String,
    state: String,
    verifier: String,
}

/// Not the address, the state or the verifier: whoever has those could finish
/// the sign-in.
impl std::fmt::Debug for SignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignIn")
            .field("redirect", &self.redirect)
            .finish_non_exhaustive()
    }
}

fn not_listening(e: std::io::Error, port: u16) -> Error {
    Error::Listener(match e.kind() {
        std::io::ErrorKind::AddrInUse => format!(
            "another program is using port {port}. Close it, or restart the computer, and try again"
        ),
        // On Windows: held by a program that shares it with nobody, or set
        // aside by the system.
        std::io::ErrorKind::PermissionDenied => format!(
            "port {port} is not free. Close programs that may use it, or restart the computer, \
             and try again"
        ),
        _ => e.to_string(),
    })
}

impl SignIn {
    /// `scopes` is the whole list wanted. `hint` is the address expected, which
    /// Google then offers first.
    pub async fn start(
        key: &ClientKey,
        scopes: &[&str],
        hint: Option<&str>,
    ) -> Result<Self, Error> {
        let port = match key.kind {
            ClientKind::Desktop => 0,
            ClientKind::Web => WEB_PORT,
        };
        // This computer only.
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|e| not_listening(e, port))?;
        let listener6 = match key.kind {
            ClientKind::Desktop => None,
            ClientKind::Web => match TcpListener::bind(("::1", port)).await {
                Ok(l) => Some(l),
                // Whoever has it would be sent Google's answer instead.
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                    ) =>
                {
                    return Err(not_listening(e, port))
                }
                // No IPv6 here.
                Err(_) => None,
            },
        };
        let port = listener
            .local_addr()
            .map_err(|e| Error::Listener(e.to_string()))?
            .port();
        let redirect = match key.kind {
            ClientKind::Desktop => format!("http://127.0.0.1:{port}/google"),
            ClientKind::Web => WEB_REDIRECT.to_string(),
        };
        let (state, verifier) = (random_text(), random_text());
        let mut url = url::Url::parse(AUTH_URL).expect("a fixed address");
        url.query_pairs_mut()
            .append_pair("client_id", &key.id)
            .append_pair("redirect_uri", &redirect)
            .append_pair("response_type", "code")
            .append_pair("scope", &scopes.join(" "))
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge(&verifier))
            .append_pair("code_challenge_method", "S256")
            // Without both of these a web client, or an account that has
            // signed in before, gets no refresh token.
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent");
        if let Some(hint) = hint {
            url.query_pairs_mut().append_pair("login_hint", hint);
        }
        Ok(Self {
            url: url.to_string(),
            key: key.clone(),
            listener,
            listener6,
            redirect,
            path: "/google".to_string(),
            state,
            verifier,
        })
    }

    /// Wait for the browser to come back, for at most `wait`.
    pub async fn finish(self, oauth: &OAuth, wait: Duration) -> Result<Tokens, Error> {
        let code = tokio::time::timeout(wait, self.code())
            .await
            .map_err(|_| Error::TimedOut)??;
        // The browser has come back; nothing else is to be answered.
        drop((self.listener, self.listener6));
        let tokens = oauth
            .tokens(
                &self.key,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", code.expose()),
                    ("code_verifier", &self.verifier),
                    ("redirect_uri", &self.redirect),
                ],
            )
            .await
            .map_err(|e| match e {
                // Here it is the browser's answer that was not taken.
                Error::SignInAgain => {
                    Error::Google("it no longer took this answer. Start again".into())
                }
                e => e,
            })?;
        if tokens.refresh.is_none() {
            return Err(Error::Google("it sent no lasting sign-in".into()));
        }
        Ok(tokens)
    }

    async fn code(&self) -> Result<Secret, Error> {
        let (tx, mut rx) = mpsc::channel(1);
        let second = || async {
            match &self.listener6 {
                Some(l) => l.accept().await,
                None => std::future::pending().await,
            }
        };
        loop {
            let accepted = async {
                tokio::select! {
                    a = self.listener.accept() => a,
                    a = second() => a,
                }
            };
            tokio::select! {
                // Browsers open connections they never use, so each is read
                // on its own.
                accepted = accepted => {
                    use std::io::ErrorKind::{ConnectionAborted, ConnectionReset, Interrupted};
                    let stream = match accepted {
                        Ok((stream, _)) => stream,
                        // A browser that hung up again at once.
                        Err(e)
                            if [ConnectionAborted, ConnectionReset, Interrupted]
                                .contains(&e.kind()) =>
                        {
                            continue
                        }
                        Err(e) => return Err(Error::Listener(e.to_string())),
                    };
                    let (tx, path, state) = (tx.clone(), self.path.clone(), self.state.clone());
                    tokio::spawn(async move {
                        let answer = read_return(stream, &path, &state);
                        if let Ok(Some(outcome)) =
                            tokio::time::timeout(CONNECTION_TIMEOUT, answer).await
                        {
                            tx.send(outcome).await.ok();
                        }
                    });
                }
                Some(outcome) = rx.recv() => return outcome,
            }
        }
    }
}

/// One browser request: the outcome of the sign-in, or `None` for anything
/// else that reaches the port.
async fn read_return(
    mut stream: TcpStream,
    path: &str,
    state: &str,
) -> Option<Result<Secret, Error>> {
    let mut raw = Vec::new();
    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
        let mut part = [0u8; 2048];
        let n = stream.read(&mut part).await.ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&part[..n]);
        // Cookies of everything on `localhost` can come along. What counts is
        // in the first line.
        if raw.len() > MAX_REQUEST_BYTES {
            break;
        }
    }
    let head = String::from_utf8_lossy(&raw);
    let outcome = parse_return(head.lines().next()?, path, state);
    let (status, text) = match &outcome {
        // Whether Google takes the answer is not known yet: Kitty says so.
        Some(Ok(_)) => (
            "200 OK",
            page(
                "Go back to Kitty",
                "Kitty is finishing the connection to your Google account. You can close this tab.",
            ),
        ),
        Some(Err(_)) => (
            "200 OK",
            page(
                "Not connected",
                "Nothing was connected. You can close this tab and go back to Kitty.",
            ),
        ),
        None => ("404 Not Found", page("Nothing here", "")),
    };
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\n\
         Connection: close\r\n\r\n{text}",
        text.len()
    );
    stream.write_all(reply.as_bytes()).await.ok();
    stream.shutdown().await.ok();
    outcome
}

fn page(title: &str, text: &str) -> String {
    let text = match text {
        "" => String::new(),
        t => format!("<p>{t}</p>"),
    };
    format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width\"><title>{title}</title>\
         <link rel=\"icon\" href=\"data:,\">\
         <style>:root{{color-scheme:light dark}}\
         body{{font:16px/1.5 system-ui,sans-serif;max-width:26rem;margin:20vh auto;padding:0 1rem}}\
         h1{{font-size:1.4rem}}</style><h1>{title}</h1>{text}"
    )
}

/// `GET /google?state=...&code=... HTTP/1.1`. A request without our `state` did
/// not come from this sign-in, and is ignored rather than ending it.
fn parse_return(line: &str, path: &str, state: &str) -> Option<Result<Secret, Error>> {
    let mut words = line.split(' ');
    if words.next() != Some("GET") {
        return None;
    }
    let url = url::Url::parse("http://localhost")
        .ok()?
        .join(words.next()?)
        .ok()?;
    let value = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.to_string())
    };
    if url.path() != path || value("state").as_deref() != Some(state) {
        return None;
    }
    if let Some(why) = value("error") {
        return Some(Err(Error::Refused(why)));
    }
    value("code")
        .filter(|c| !c.is_empty())
        .map(|c| Ok(Secret::new(c)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Canned, FakeServer};
    use serde_json::json;

    fn file(kind: &str, extra: Value) -> String {
        let mut body = json!({
            "client_id": "1-x.apps.googleusercontent.com",
            "client_secret": "GOCSPX-hidden",
        });
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        json!({ kind: body }).to_string()
    }

    fn desktop() -> ClientKey {
        ClientKey::from_file_text(&file("installed", json!({}))).unwrap()
    }

    fn oauth(server: &FakeServer) -> OAuth {
        OAuth {
            token_url: server.url("/token"),
            revoke_url: server.url("/revoke"),
            ..OAuth::new().unwrap()
        }
    }

    fn form(body: &str) -> std::collections::HashMap<String, String> {
        url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect()
    }

    fn query(url: &str, name: &str) -> String {
        url::Url::parse(url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == name)
            .unwrap()
            .1
            .to_string()
    }

    /// What a browser does: one GET, and the page it gets back.
    async fn visit(url: String) -> String {
        reqwest::get(url).await.unwrap().text().await.unwrap()
    }

    #[test]
    fn a_client_file_is_read_and_its_secret_is_never_printed() {
        let key = desktop();
        assert_eq!(key.kind, ClientKind::Desktop);
        assert_eq!(key.secret.as_ref().unwrap().expose(), "GOCSPX-hidden");
        assert!(!format!("{key:?}").contains("hidden"));

        let web = file("web", json!({"redirect_uris": [WEB_REDIRECT]}));
        assert_eq!(
            ClientKey::from_file_text(&web).unwrap().kind,
            ClientKind::Web
        );
        let other = file("web", json!({"redirect_uris": ["https://example.com"]}));
        assert!(matches!(
            ClientKey::from_file_text(&other),
            Err(Error::MissingRedirect)
        ));
        for bad in ["", "{}", r#"{"type": "service_account"}"#] {
            assert!(matches!(
                ClientKey::from_file_text(bad),
                Err(Error::NotAClientFile)
            ));
        }
        for id in ["someone-else", ".apps.googleusercontent.com"] {
            let fake = file("installed", json!({ "client_id": id }));
            assert!(ClientKey::from_file_text(&fake).is_err());
        }
        let no_secret = file("installed", json!({"client_secret": ""}));
        assert!(ClientKey::from_file_text(&no_secret)
            .unwrap()
            .secret
            .is_none());
    }

    #[test]
    fn the_challenge_is_the_one_in_the_standard() {
        // RFC 7636, appendix B.
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_ne!(random_text(), random_text());
        assert!(random_text().len() >= 43);
    }

    #[tokio::test]
    async fn a_web_client_is_heard_wherever_localhost_leads() {
        let key = ClientKey {
            kind: ClientKind::Web,
            ..desktop()
        };
        let sign_in = SignIn::start(&key, &["openid"], None).await.unwrap();
        let again = SignIn::start(&key, &["openid"], None).await.unwrap_err();
        assert!(again.to_string().contains("47813"), "{again}");
        if sign_in.listener6.is_none() {
            return;
        }
        let state = sign_in.state.clone();
        let browser = visit(format!(
            "http://[::1]:{WEB_PORT}/google?state={state}&code=c"
        ));
        let (code, _) = tokio::join!(sign_in.code(), browser);
        assert_eq!(code.unwrap().expose(), "c");
    }

    #[tokio::test]
    async fn signing_in_end_to_end() {
        let claims = URL_SAFE_NO_PAD.encode(json!({"email": "a@example.com"}).to_string());
        let server = FakeServer::start(vec![Canned::json(
            200,
            json!({
                "access_token": "at", "refresh_token": "rt", "expires_in": 3599,
                "scope": "openid s1", "id_token": format!("h.{claims}.s"),
            }),
        )])
        .await;
        let sign_in = SignIn::start(&desktop(), &["openid", "s1", "s2"], Some("a@example.com"))
            .await
            .unwrap();
        let url = sign_in.url.clone();
        assert!(url.starts_with("https://accounts.google.com/"));
        assert!(!url.contains("hidden"));
        assert_eq!(query(&url, "scope"), "openid s1 s2");
        assert_eq!(query(&url, "access_type"), "offline");
        assert_eq!(query(&url, "prompt"), "consent");
        let (redirect, state) = (query(&url, "redirect_uri"), query(&url, "state"));
        assert!(redirect.starts_with("http://127.0.0.1:"));
        let shown = format!("{sign_in:?}");
        assert!(!shown.contains(&state) && !shown.contains(&sign_in.verifier));

        let oauth = oauth(&server);
        let browser = async {
            // A connection that is never used, a stray request and a forged
            // return must not get in the way.
            let port = url::Url::parse(&redirect).unwrap().port().unwrap();
            let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            visit(redirect.replace("/google", "/favicon.ico")).await;
            assert!(visit(format!("{redirect}?state=forged&code=evil"))
                .await
                .contains("Nothing here"));
            visit(format!("{redirect}?state={state}&code=4%2F0abc")).await
        };
        let (tokens, page) = tokio::join!(sign_in.finish(&oauth, REQUEST_TIMEOUT), browser);
        let tokens = tokens.unwrap();
        assert!(page.contains("Go back to Kitty"));
        assert_eq!(tokens.access.expose(), "at");
        assert_eq!(tokens.refresh.as_ref().unwrap().expose(), "rt");
        assert_eq!(tokens.email.as_deref(), Some("a@example.com"));
        // `s2` was unticked.
        assert!(tokens.granted.contains("s1") && !tokens.granted.contains("s2"));
        assert!(!format!("{tokens:?}").contains("rt\""));

        let sent = form(&server.requests()[0].body);
        assert_eq!(sent["code"], "4/0abc");
        assert_eq!(sent["redirect_uri"], redirect);
        assert_eq!(sent["client_secret"], "GOCSPX-hidden");
        assert_eq!(
            challenge(&sent["code_verifier"]),
            query(&url, "code_challenge")
        );
    }

    #[tokio::test]
    async fn other_programs_cookies_do_not_stop_it() {
        let sign_in = SignIn::start(&desktop(), &["s1"], None).await.unwrap();
        let back = format!(
            "{}?state={}&code=c",
            query(&sign_in.url, "redirect_uri"),
            query(&sign_in.url, "state")
        );
        let port = url::Url::parse(&back).unwrap().port().unwrap();
        let browser = async {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let path = back.split_once(&port.to_string()).unwrap().1;
            let cookies = "c=1; ".repeat(MAX_REQUEST_BYTES / 4);
            let request = format!("GET {path} HTTP/1.1\r\nCookie: {cookies}\r\n\r\n");
            stream.write_all(request.as_bytes()).await.ok();
        };
        let (code, ()) = tokio::join!(sign_in.code(), browser);
        assert_eq!(code.unwrap().expose(), "c");
    }

    #[tokio::test]
    async fn a_refused_or_abandoned_sign_in_ends() {
        let oauth = OAuth::new().unwrap();
        let sign_in = SignIn::start(&desktop(), &["s1"], None).await.unwrap();
        let back = format!(
            "{}?state={}&error=access_denied",
            query(&sign_in.url, "redirect_uri"),
            query(&sign_in.url, "state")
        );
        let (outcome, page) = tokio::join!(sign_in.finish(&oauth, REQUEST_TIMEOUT), visit(back));
        assert!(matches!(outcome, Err(Error::Refused(why)) if why == "access_denied"));
        assert!(page.contains("Not connected"));

        let sign_in = SignIn::start(&desktop(), &["s1"], None).await.unwrap();
        assert!(matches!(
            sign_in.finish(&oauth, Duration::from_millis(50)).await,
            Err(Error::TimedOut)
        ));
    }

    #[tokio::test]
    async fn a_refresh_says_when_the_sign_in_is_over() {
        let server = FakeServer::start(vec![
            Canned::json(200, json!({"access_token": "new", "expires_in": 3599})),
            Canned::json(400, json!({"error": "invalid_grant"})),
            Canned::json(503, json!({})),
        ])
        .await;
        let oauth = oauth(&server);
        let old = Secret::new("rt");
        let fresh = oauth.refresh(&desktop(), &old).await.unwrap();
        assert_eq!(fresh.access.expose(), "new");
        assert!(fresh.refresh.is_none(), "the old one stays in use");
        assert!(matches!(
            oauth.refresh(&desktop(), &old).await,
            Err(Error::SignInAgain)
        ));
        // Google being down is not the end of the sign-in.
        assert!(matches!(
            oauth.refresh(&desktop(), &old).await,
            Err(Error::Google(_))
        ));
        assert_eq!(
            form(&server.requests()[0].body)["grant_type"],
            "refresh_token"
        );
    }

    #[tokio::test]
    async fn revoking_twice_is_fine() {
        let server = FakeServer::start(vec![
            Canned::json(200, json!({})),
            Canned::json(400, json!({"error": "invalid_token"})),
            Canned::json(500, json!({})),
        ])
        .await;
        let oauth = oauth(&server);
        let token = Secret::new("rt");
        assert!(oauth.revoke(&token).await.is_ok());
        assert!(oauth.revoke(&token).await.is_ok());
        assert!(oauth.revoke(&token).await.is_err());
        assert_eq!(server.requests()[0].body, "token=rt");
    }
}
