//! A one-answer-per-connection HTTP server for the tests.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
pub enum Canned {
    Reply {
        status: u16,
        kind: String,
        body: String,
    },
    /// An answer that breaks off before its end.
    Cut(u16),
    /// Take the request and never answer.
    Hang,
}

impl Canned {
    pub fn json(status: u16, body: Value) -> Self {
        Self::text(status, "application/json", &body.to_string())
    }

    pub fn text(status: u16, kind: &str, body: &str) -> Self {
        Self::Reply {
            status,
            kind: kind.to_string(),
            body: body.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Request {
    head: String,
    pub body: String,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|l| {
            let (n, v) = l.split_once(':')?;
            n.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

pub struct FakeServer {
    port: u16,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl FakeServer {
    /// Answers one request with each of `replies`, in order.
    pub async fn start(replies: Vec<Canned>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            let mut open = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let request = loop {
                    let mut part = [0u8; 4096];
                    let n = stream.read(&mut part).await.unwrap();
                    raw.extend_from_slice(&part[..n]);
                    let text = String::from_utf8_lossy(&raw).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let request = Request {
                            head: head.to_string(),
                            body: body.to_string(),
                        };
                        let length = request
                            .header("content-length")
                            .and_then(|l| l.parse::<usize>().ok())
                            .unwrap_or(0);
                        if body.len() >= length {
                            break request;
                        }
                    }
                    assert!(n > 0, "the request was cut off");
                };
                seen.lock().unwrap().push(request);
                match reply {
                    Canned::Reply { status, kind, body } => {
                        let text = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nLocation: /elsewhere\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        stream.write_all(text.as_bytes()).await.unwrap();
                        stream.shutdown().await.ok();
                    }
                    Canned::Cut(status) => {
                        let text = format!("HTTP/1.1 {status} X\r\nContent-Length: 99\r\n\r\n{{");
                        stream.write_all(text.as_bytes()).await.unwrap();
                        stream.shutdown().await.ok();
                    }
                    Canned::Hang => open.push(stream),
                }
            }
            std::future::pending::<()>().await;
        });
        Self { port, requests }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}
