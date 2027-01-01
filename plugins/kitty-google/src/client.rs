//! One call to one of Google's MCP servers.
//!
//! The servers speak MCP 2026-07-28, which has no sessions: every call is one
//! POST that carries its own token and says what this client can do. When
//! Google wants the user's approval it does not run the call; it answers with
//! a form ([`Reply::Asks`]). [`Client::answer`] then repeats the call with the
//! user's choice. Google ties a form to the exact arguments it was raised for,
//! so a [`Form`] keeps the call and nobody can change it in between.
//!
//! Google also offers "always allow" on most forms. It saves that for the whole
//! app, whichever model is asking, so [`Answer`] has no such choice.

use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::Secret;

const PROTOCOL: &str = "2026-07-28";
/// The largest reply taken in.
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const ALLOW_ONCE: &str = "ALLOW_ONCE";
const DENY_ONCE: &str = "DENY_ONCE";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Service {
    Gmail,
    Drive,
    Calendar,
    Tasks,
    Contacts,
}

impl Service {
    pub const ALL: [Service; 5] = [
        Service::Gmail,
        Service::Drive,
        Service::Calendar,
        Service::Tasks,
        Service::Contacts,
    ];

    pub fn endpoint(self) -> &'static str {
        match self {
            Service::Gmail => "https://gmailmcp.googleapis.com/mcp/v1",
            Service::Drive => "https://drivemcp.googleapis.com/mcp/v1",
            Service::Calendar => "https://calendarmcp.googleapis.com/mcp/v1",
            Service::Tasks => "https://tasksmcp.googleapis.com/mcp/v1",
            Service::Contacts => "https://people.googleapis.com/mcp/v1",
        }
    }

    /// What the user calls it.
    pub fn label(self) -> &'static str {
        match self {
            Service::Gmail => "Gmail",
            Service::Drive => "Google Drive",
            Service::Calendar => "Google Calendar",
            Service::Tasks => "Google Tasks",
            Service::Contacts => "Google Contacts",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub service: Service,
    pub tool: String,
    pub args: Value,
}

impl Call {
    pub fn new(service: Service, tool: &str, args: Value) -> Self {
        Self {
            service,
            tool: tool.to_string(),
            args,
        }
    }
}

/// What the user chose on a form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    AllowOnce,
    Deny,
}

/// Google's question about one call, which has not run.
#[derive(Debug, Clone)]
pub struct Form {
    call: Call,
    state: Value,
    /// The names Google gave the request and its one field.
    request: String,
    field: String,
    /// What would happen, in Google's words (Markdown).
    pub message: String,
    pub question: String,
    /// Google's labels for the two answers, in the user's language.
    pub allow_label: String,
    pub deny_label: String,
    /// Every choice Google offered, the "always" ones included.
    pub offered: Vec<String>,
}

impl Form {
    pub fn call(&self) -> &Call {
        &self.call
    }
}

/// Why a tool that ran, or was refused by Google, did not do its job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The user said no on the form.
    Denied,
    /// The account's administrator forbids it.
    BlockedByAdmin,
    Other,
}

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub text: String,
    pub structured: Option<Value>,
    pub failure: Option<Failure>,
    /// The size of the whole reply.
    pub bytes: usize,
}

impl ToolResult {
    /// The result as data: the structured one, else the text when it is JSON.
    pub fn data(&self) -> Value {
        self.structured.clone().unwrap_or_else(|| self.parsed())
    }

    /// [`ToolResult::data`] and the text, without a copy of either.
    pub fn into_data(mut self) -> (Value, String) {
        let data = self.structured.take().unwrap_or_else(|| self.parsed());
        (data, self.text)
    }

    fn parsed(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
}

#[derive(Debug, Clone)]
pub enum Reply {
    Done(ToolResult),
    /// Not run: Google wants the user's approval.
    Asks(Box<Form>),
    /// Not run: Google asked for something other than a yes or no.
    AsksSomethingElse,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Google did not accept this account's sign-in")]
    Unauthorized,
    #[error("Google refused: {0}")]
    Forbidden(String),
    /// Nothing was asked of Google: there was no token to ask with.
    #[error("{0}")]
    NotSent(String),
    #[error("Google is limiting requests")]
    Busy { retry_after: Option<Duration> },
    #[error("Google could not be reached: {0}")]
    Unreachable(String),
    #[error("Google answered {status}: {message}")]
    Http { status: u16, message: String },
    #[error("Google answered with an error ({code}): {message}")]
    Rpc { code: i64, message: String },
    #[error("Google's reply did not arrive: {0}")]
    NoReply(String),
    #[error("Google's reply could not be read: {0}")]
    Unreadable(&'static str),
}

impl Error {
    /// Whether the call may have been carried out all the same. Such a call
    /// must not simply be made again: it could send a second email.
    pub fn may_have_run(&self) -> bool {
        match self {
            Error::NoReply(_) | Error::Unreadable(_) => true,
            Error::Http { status, .. } => *status >= 500,
            _ => false,
        }
    }
}

pub struct Client {
    http: reqwest::Client,
    /// Shown by Google in its questions: "Allow Kitty to use ...?"
    name: String,
    version: String,
    /// The language for those questions (an `Accept-Language` value).
    language: Option<String>,
    pub(crate) endpoint: Option<String>,
}

impl Client {
    pub fn new(name: &str, version: &str, language: Option<&str>) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            // The token goes to the address above and nowhere it points to.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::Unreachable(e.to_string()))?;
        Ok(Self {
            http,
            name: name.to_string(),
            version: version.to_string(),
            language: language.map(str::to_string),
            endpoint: None,
        })
    }

    /// Send every call to `url` instead of to Google: for tests.
    #[doc(hidden)]
    pub fn at(mut self, url: &str) -> Self {
        self.endpoint = Some(url.to_string());
        self
    }

    pub async fn call(
        &self,
        token: &Secret,
        call: &Call,
        timeout: Duration,
    ) -> Result<Reply, Error> {
        self.send(token, call, None, timeout).await
    }

    /// Make the call of `form` again with the user's answer. One form takes one
    /// answer. Google may come back with another form, which is a new question.
    pub async fn answer(
        &self,
        token: &Secret,
        form: Form,
        answer: Answer,
        timeout: Duration,
    ) -> Result<Reply, Error> {
        let mut reply = self
            .send(token, &form.call, Some((&form, answer)), timeout)
            .await?;
        // Google's guide promises a reason code with a refused call, but its
        // servers send only a sentence. What the user said is known here.
        if let (Answer::Deny, Reply::Done(r)) = (answer, &mut reply) {
            if r.failure == Some(Failure::Other) {
                r.failure = Some(Failure::Denied);
            }
        }
        Ok(reply)
    }

    fn body(&self, call: &Call, answer: Option<(&Form, Answer)>) -> Value {
        let mut params = json!({
            "name": call.tool,
            "arguments": call.args,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": PROTOCOL,
                "io.modelcontextprotocol/clientInfo": {
                    "name": self.name,
                    "version": self.version,
                },
                "io.modelcontextprotocol/clientCapabilities": {
                    "elicitation": {"form": {}},
                },
            },
        });
        if let Some((form, answer)) = answer {
            let choice = match answer {
                Answer::AllowOnce => ALLOW_ONCE,
                Answer::Deny => DENY_ONCE,
            };
            params["requestState"] = form.state.clone();
            params["inputResponses"] = json!({
                &form.request: {
                    "action": "accept",
                    "content": { &form.field: choice },
                },
            });
        }
        json!({
            "jsonrpc": "2.0",
            // The answer is a request of its own, with an id of its own.
            "id": if answer.is_some() { 2 } else { 1 },
            "method": "tools/call",
            "params": params,
        })
    }

    fn url(&self, call: &Call) -> String {
        if let Some(e) = &self.endpoint {
            return e.clone();
        }
        call.service.endpoint().to_string()
    }

    async fn send(
        &self,
        token: &Secret,
        call: &Call,
        answer: Option<(&Form, Answer)>,
        timeout: Duration,
    ) -> Result<Reply, Error> {
        let mut request = self
            .http
            .post(self.url(call))
            .timeout(timeout)
            .bearer_auth(token.expose())
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROTOCOL)
            // Required by the protocol, though Google's own guide leaves them
            // out: without the first it answers "Header mismatch".
            .header("Mcp-Method", "tools/call")
            .header("Mcp-Name", &call.tool)
            .json(&self.body(call, answer));
        if let Some(language) = &self.language {
            request = request.header("Accept-Language", language);
        }
        let mut response = request.send().await.map_err(|e| {
            if e.is_connect() || e.is_builder() {
                Error::Unreachable(e.without_url().to_string())
            } else {
                Error::NoReply(e.without_url().to_string())
            }
        })?;

        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let stream = header("content-type")
            .is_some_and(|t| t.to_ascii_lowercase().starts_with("text/event-stream"));
        let retry_after = header("retry-after")
            .and_then(|s| s.parse().ok())
            .map(Duration::from_secs);

        // A refusal is one whether or not its explanation arrives whole.
        let refused = !(200..300).contains(&status);
        let mut bytes = Vec::new();
        loop {
            match response.chunk().await {
                Ok(None) => break,
                Ok(Some(chunk)) if bytes.len() + chunk.len() <= MAX_REPLY_BYTES => {
                    bytes.extend_from_slice(&chunk)
                }
                Ok(Some(_)) | Err(_) if refused => break,
                Ok(Some(_)) => return Err(Error::Unreadable("it is too large")),
                Err(e) => return Err(Error::NoReply(e.without_url().to_string())),
            }
        }
        let size = bytes.len();
        let text = String::from_utf8_lossy(&bytes);
        let message = if stream {
            last_event(&text)
        } else {
            serde_json::from_str(&text).ok()
        };

        match status {
            200..=299 => {}
            401 => return Err(Error::Unauthorized),
            403 => {
                // A refusal Google gives a reason for is a tool's answer.
                if let Some(Ok(Reply::Done(r))) =
                    message.as_ref().map(|m| read_reply(call, m, size))
                {
                    if matches!(r.failure, Some(Failure::Denied | Failure::BlockedByAdmin)) {
                        return Ok(Reply::Done(r));
                    }
                }
                return Err(Error::Forbidden(error_text(message.as_ref())));
            }
            429 => return Err(Error::Busy { retry_after }),
            _ => {
                return Err(Error::Http {
                    status,
                    message: error_text(message.as_ref()),
                })
            }
        }
        let message = message.ok_or(Error::Unreadable("it is not JSON"))?;
        read_reply(call, &message, size)
    }
}

/// The last JSON-RPC answer in an event stream. An event's `data:` lines are
/// one text.
fn last_event(text: &str) -> Option<Value> {
    let text = text.replace("\r\n", "\n");
    text.split("\n\n")
        .filter_map(|event| {
            let data: Vec<&str> = event
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(|l| l.strip_prefix(' ').unwrap_or(l))
                .collect();
            serde_json::from_str::<Value>(&data.join("\n")).ok()
        })
        .filter(|v| !v["result"].is_null() || !v["error"].is_null())
        .last()
}

/// Google's explanation. With a 401 or 403 it is often a failed tool's result
/// rather than an error.
fn error_text(message: Option<&Value>) -> String {
    message
        .and_then(|m| {
            [
                &m["error"]["message"],
                &m["result"]["content"][0]["text"],
                // Google's sign-in service words it like this.
                &m["error_description"],
            ]
            .into_iter()
            .filter_map(Value::as_str)
            .find(|s| !s.trim().is_empty())
        })
        .unwrap_or("no reason given")
        .to_string()
}

fn read_reply(call: &Call, message: &Value, bytes: usize) -> Result<Reply, Error> {
    if let Some(e) = message.get("error").filter(|e| !e.is_null()) {
        return Err(Error::Rpc {
            code: e["code"].as_i64().unwrap_or(0),
            message: error_text(Some(message)),
        });
    }
    let result = message
        .get("result")
        .and_then(Value::as_object)
        .ok_or(Error::Unreadable("it has no result"))?;
    if result.get("resultType").and_then(Value::as_str) == Some("input_required") {
        return Ok(match read_form(call, result) {
            Some(form) => Reply::Asks(Box::new(form)),
            None => Reply::AsksSomethingElse,
        });
    }
    let failure = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        .then(|| read_failure(result));
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Reply::Done(ToolResult {
        text,
        structured: result.get("structuredContent").cloned(),
        failure,
        bytes,
    }))
}

/// A form this client can show: one request, for one choice, that offers both
/// "once" and "no". Anything else is `None`.
fn read_form(call: &Call, result: &Map<String, Value>) -> Option<Form> {
    let requests = result.get("inputRequests")?.as_object()?;
    let (request, body) = requests.iter().next().filter(|_| requests.len() == 1)?;
    let params = &body["params"];
    if body["method"] != "elicitation/create" || params["mode"] != "form" {
        return None;
    }
    let fields = params["requestedSchema"]["properties"].as_object()?;
    let (field, schema) = fields.iter().next().filter(|_| fields.len() == 1)?;
    let choices = schema["enum"].as_array()?;
    let offered: Vec<String> = choices
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let label = |choice: &str| {
        let i = choices.iter().position(|o| o == choice)?;
        Some(
            schema["enumNames"][i]
                .as_str()
                .unwrap_or(choice)
                .to_string(),
        )
    };
    Some(Form {
        call: call.clone(),
        state: result.get("requestState").filter(|s| !s.is_null())?.clone(),
        request: request.clone(),
        field: field.clone(),
        message: params["message"].as_str()?.to_string(),
        question: schema["title"].as_str().unwrap_or_default().to_string(),
        allow_label: label(ALLOW_ONCE)?,
        deny_label: label(DENY_ONCE)?,
        offered,
    })
}

fn read_failure(result: &Map<String, Value>) -> Failure {
    let reason = result
        .get("_meta")
        .and_then(|m| m["google.com/error"]["details"].as_array())
        .into_iter()
        .flatten()
        .find_map(|d| d["reason"].as_str());
    match reason {
        Some("UserDeniedAction") => Failure::Denied,
        Some("AdminPolicyBlock") => Failure::BlockedByAdmin,
        _ => Failure::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Canned, FakeServer};

    const SECOND: Duration = Duration::from_secs(5);

    fn client(server: &FakeServer) -> Client {
        let mut c = Client::new("Kitty", "1.0", Some("de")).unwrap();
        c.endpoint = Some(server.url("/mcp/v1"));
        c
    }

    fn send() -> Call {
        Call::new(
            Service::Gmail,
            "send_message",
            json!({"to": ["a@example.com"], "subject": "Hi", "body": "x"}),
        )
    }

    fn form(choices: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "result": {
            "resultType": "input_required",
            "inputRequests": {"approval_choice": {
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "**Hi** to a@example.com",
                    "requestedSchema": {"type": "object", "properties": {"approval_choice": {
                        "type": "string",
                        "title": "Allow Kitty to use send_message?",
                        "enum": choices,
                        "enumNames": ["Einmal", "Immer", "Nein"],
                    }}},
                },
            }},
            "requestState": "{\"requestBinding\":\"b\"}",
        }})
    }

    fn done(text: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "result": {
            "resultType": "complete", "content": [{"type": "text", "text": text}],
        }})
    }

    fn all_choices() -> Value {
        json!(["ALLOW_ONCE", "ALLOW_TOOL_ALWAYS", "DENY_ONCE"])
    }

    #[tokio::test]
    async fn a_call_carries_what_the_protocol_requires() {
        let server = FakeServer::start(vec![Canned::json(200, done("ok"))]).await;
        let reply = client(&server)
            .call(&Secret::new("tok"), &send(), SECOND)
            .await
            .unwrap();
        assert!(matches!(reply, Reply::Done(r) if r.text == "ok" && r.failure.is_none()));

        let r = &server.requests()[0];
        assert_eq!(r.header("authorization"), Some("Bearer tok"));
        assert_eq!(r.header("mcp-protocol-version"), Some("2026-07-28"));
        assert_eq!(r.header("mcp-method"), Some("tools/call"));
        assert_eq!(r.header("mcp-name"), Some("send_message"));
        assert_eq!(r.header("accept-language"), Some("de"));
        let body = r.json();
        assert_eq!(body["method"], "tools/call");
        assert_eq!(body["params"]["arguments"], send().args);
        assert_eq!(
            body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"],
            json!({"elicitation": {"form": {}}})
        );
        assert!(body["params"].get("requestState").is_none());
    }

    #[tokio::test]
    async fn a_yes_repeats_the_same_call_once_and_never_says_always() {
        let server = FakeServer::start(vec![
            Canned::json(200, form(all_choices())),
            Canned::json(200, done("sent")),
        ])
        .await;
        let c = client(&server);
        let token = Secret::new("tok");
        let Reply::Asks(form) = c.call(&token, &send(), SECOND).await.unwrap() else {
            panic!("expected a form");
        };
        assert_eq!(form.message, "**Hi** to a@example.com");
        assert_eq!(form.question, "Allow Kitty to use send_message?");
        assert_eq!(
            (form.allow_label.as_str(), form.deny_label.as_str()),
            ("Einmal", "Nein")
        );
        let reply = c
            .answer(&token, *form, Answer::AllowOnce, SECOND)
            .await
            .unwrap();
        assert!(matches!(reply, Reply::Done(r) if r.text == "sent"));

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        let (first, second) = (requests[0].json(), requests[1].json());
        assert_eq!(first["params"]["arguments"], second["params"]["arguments"]);
        assert_eq!(first["params"]["name"], second["params"]["name"]);
        assert_ne!(first["id"], second["id"]);
        assert_eq!(
            second["params"]["requestState"],
            "{\"requestBinding\":\"b\"}"
        );
        assert_eq!(
            second["params"]["inputResponses"],
            json!({"approval_choice": {
                "action": "accept", "content": {"approval_choice": "ALLOW_ONCE"},
            }})
        );
    }

    #[tokio::test]
    async fn a_no_is_told_to_google_and_reads_as_denied() {
        // As Gmail really answers: no reason code.
        let denied = json!({"jsonrpc": "2.0", "id": 2, "result": {
            "resultType": "complete", "isError": true,
            "content": [{"type": "text", "text": "Action canceled."}],
        }});
        let server = FakeServer::start(vec![
            Canned::json(200, form(all_choices())),
            Canned::json(200, denied),
        ])
        .await;
        let c = client(&server);
        let token = Secret::new("tok");
        let Reply::Asks(form) = c.call(&token, &send(), SECOND).await.unwrap() else {
            panic!("expected a form");
        };
        let reply = c.answer(&token, *form, Answer::Deny, SECOND).await.unwrap();
        assert!(matches!(reply, Reply::Done(r) if r.failure == Some(Failure::Denied)));
        assert_eq!(
            server.requests()[1].json()["params"]["inputResponses"]["approval_choice"]["content"]
                ["approval_choice"],
            "DENY_ONCE"
        );
    }

    #[test]
    fn only_a_plain_yes_or_no_is_a_form() {
        let read = |v: Value| read_reply(&send(), &v, 0).unwrap();
        assert!(matches!(read(form(all_choices())), Reply::Asks(_)));

        // No way to say no, or yes only for good.
        for choices in [
            json!(["ALLOW_ONCE", "ALLOW_TOOL_ALWAYS"]),
            json!(["ALLOW_TOOL_ALWAYS", "DENY_ONCE"]),
        ] {
            assert!(matches!(read(form(choices)), Reply::AsksSomethingElse));
        }
        // The labels go by place, whatever else is in the list.
        let odd = read(form(json!(["ALLOW_ONCE", null, "DENY_ONCE"])));
        assert!(matches!(odd, Reply::Asks(f) if f.deny_label == "Nein"));
        let mut lost = form(all_choices());
        lost["result"]["requestState"] = Value::Null;
        assert!(matches!(read(lost), Reply::AsksSomethingElse));

        let mut more = form(all_choices());
        let fields = &mut more["result"]["inputRequests"]["approval_choice"]["params"]
            ["requestedSchema"]["properties"];
        fields["password"] = json!({"type": "string"});
        assert!(matches!(read(more), Reply::AsksSomethingElse));

        let mut link = form(all_choices());
        link["result"]["inputRequests"]["approval_choice"]["params"]["mode"] = json!("url");
        assert!(matches!(read(link), Reply::AsksSomethingElse));

        let mut two = form(all_choices());
        let one = two["result"]["inputRequests"]["approval_choice"].clone();
        two["result"]["inputRequests"]["second"] = one;
        assert!(matches!(read(two), Reply::AsksSomethingElse));
    }

    #[tokio::test]
    async fn an_event_stream_reads_like_json() {
        let text = format!(
            ": hello\r\n\r\nevent: message\r\ndata: {}\r\n\r\ndata: {}\r\n\r\ndata: {}\r\n\r\n",
            json!({"jsonrpc": "2.0", "method": "notifications/progress"}),
            done("streamed"),
            json!({"jsonrpc": "2.0", "result": null, "error": null}),
        );
        let server = FakeServer::start(vec![Canned::text(200, "text/event-stream", &text)]).await;
        let reply = client(&server)
            .call(&Secret::new("t"), &send(), SECOND)
            .await
            .unwrap();
        assert!(matches!(reply, Reply::Done(r) if r.text == "streamed"));
    }

    #[tokio::test]
    async fn errors_say_whether_the_call_may_have_run() {
        let rpc = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32020, "message": "no"}});
        let cases = [
            (Canned::json(401, json!({})), false),
            (Canned::json(403, rpc.clone()), false),
            (Canned::json(429, json!({})), false),
            (Canned::json(400, rpc.clone()), false),
            (Canned::json(200, rpc), false),
            (Canned::json(302, json!({})), false),
            (Canned::json(503, json!({})), true),
            (Canned::text(200, "text/html", "<html>"), true),
            (Canned::Hang, true),
        ];
        for (canned, ran) in cases {
            let what = format!("{canned:?}");
            let server = FakeServer::start(vec![canned]).await;
            let e = client(&server)
                .call(&Secret::new("tok"), &send(), Duration::from_millis(500))
                .await
                .unwrap_err();
            assert_eq!(e.may_have_run(), ran, "{what}: {e:?}");
            assert_eq!(server.requests().len(), 1, "never tried again: {what}");
        }
        let mut gone = Client::new("Kitty", "1", None).unwrap();
        gone.endpoint = Some("http://127.0.0.1:9/".into());
        let e = gone
            .call(&Secret::new("tok"), &send(), SECOND)
            .await
            .unwrap_err();
        assert!(!e.may_have_run(), "{e:?}");
    }

    #[tokio::test]
    async fn a_refusal_that_breaks_off_is_still_a_refusal() {
        for (status, may_have_run) in [
            (429, false),
            (400, false),
            (403, false),
            (500, true),
            (200, true),
        ] {
            let server = FakeServer::start(vec![Canned::Cut(status)]).await;
            let client = Client::new("Kitty", "0", None)
                .unwrap()
                .at(&server.url("/"));
            let e = client
                .call(&Secret::new("t"), &send(), Duration::from_secs(5))
                .await
                .unwrap_err();
            assert_eq!(e.may_have_run(), may_have_run, "{status}: {e}");
        }
    }

    #[tokio::test]
    async fn a_refusal_keeps_googles_reason() {
        let refused = |reason: &str| {
            Canned::json(
                403,
                json!({"jsonrpc": "2.0", "id": 1, "result": {
                    "isError": true, "content": [{"type": "text", "text": "No scope."}],
                    "_meta": {"google.com/error": {"details": [{"reason": reason}]}},
                }}),
            )
        };
        let server =
            FakeServer::start(vec![refused("AdminPolicyBlock"), refused("Something")]).await;
        let (c, token) = (client(&server), Secret::new("tok"));
        let first = c.call(&token, &send(), SECOND).await.unwrap();
        assert!(matches!(first, Reply::Done(r) if r.failure == Some(Failure::BlockedByAdmin)));
        let second = c.call(&token, &send(), SECOND).await.unwrap_err();
        assert!(matches!(second, Error::Forbidden(why) if why == "No scope."));
    }

    #[test]
    fn a_result_is_data_either_way() {
        let r = |v: Value| match read_reply(&send(), &v, 0).unwrap() {
            Reply::Done(r) => r.data(),
            other => panic!("{other:?}"),
        };
        assert_eq!(r(done(r#"{"id": "1"}"#))["id"], "1");
        assert_eq!(r(done("words")), Value::Null);
        let mut both = done("words");
        both["result"]["structuredContent"] = json!({"id": "2"});
        assert_eq!(r(both)["id"], "2");
    }

    /// Against the real servers: they take this protocol's headers, and want a
    /// sign-in. `cargo test -- --ignored`
    #[tokio::test]
    #[ignore = "calls Google"]
    async fn googles_servers_refuse_a_call_without_a_sign_in() {
        let c = Client::new("Kitty", "0", None).unwrap();
        for (service, tool) in [
            (Service::Gmail, "search_threads"),
            (Service::Drive, "list_recent_files"),
            (Service::Calendar, "list_events"),
            (Service::Tasks, "list_tasks"),
            (Service::Contacts, "search_contacts"),
        ] {
            let e = c
                .call(
                    &Secret::new("not-a-token"),
                    &Call::new(service, tool, json!({})),
                    Duration::from_secs(20),
                )
                .await
                .unwrap_err();
            assert!(matches!(e, Error::Unauthorized), "{service:?}: {e:?}");
        }
    }
}
