//! 本地回调监听：只绑 127.0.0.1，每次授权一个新端口。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Url;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const LOCALHOST: &str = "127.0.0.1";
const SUCCESS_TEXT: &str =
    "Authorization successful! You may close this window and return to the CLI.";
const FAILURE_TEXT: &str = "Authorization failed. You may close this window and return to the CLI.";
const MAX_REQUEST_BYTES: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationCallback {
    pub code: String,
    /// RFC 9207 的 `iss` 参数。
    pub iss: Option<String>,
}

type Settled = Result<AuthorizationCallback, String>;

#[derive(Debug, PartialEq, Eq)]
struct Reply {
    status: u16,
    text: &'static str,
    settled: Option<Settled>,
}

fn reply(status: u16, text: &'static str, settled: Option<Settled>) -> Reply {
    Reply {
        status,
        text,
        settled,
    }
}

/// 判定一个到达的请求。陌生 state 只回 400、继续等：并发事务、残留的旧授权地址和浏览器
/// 预取都会打到这里，不能让它们毁掉随后到达的正确回调。
fn classify(target: &str, callback_path: &str, state: &str) -> Reply {
    let Some(url) = Url::parse(&format!("http://{LOCALHOST}"))
        .ok()
        .and_then(|base| base.join(target).ok())
    else {
        return reply(404, FAILURE_TEXT, None);
    };
    if url.path() != callback_path {
        return reply(404, FAILURE_TEXT, None);
    }
    let param = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    if param("state").as_deref() != Some(state) {
        return reply(400, FAILURE_TEXT, None);
    }
    // state 对上了才是本事务的响应：用户点拒绝时立即结束，不等到超时
    if let Some(error) = param("error") {
        let message =
            format!("OAuth authorization was rejected by the authorization server: {error}");
        return reply(400, FAILURE_TEXT, Some(Err(message)));
    }
    let code = param("code")
        .or_else(|| param("authCode"))
        .filter(|code| !code.is_empty());
    let Some(code) = code else {
        let message = "OAuth callback is missing an authorization code.".to_string();
        return reply(400, FAILURE_TEXT, Some(Err(message)));
    };
    let iss = param("iss");
    reply(
        200,
        SUCCESS_TEXT,
        Some(Ok(AuthorizationCallback { code, iss })),
    )
}

async fn read_request_target(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 || buffer.len() + read > MAX_REQUEST_BYTES {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let text = String::from_utf8_lossy(&buffer);
    text.lines()
        .next()?
        .split_whitespace()
        .nth(1)
        .map(str::to_string)
}

async fn serve(
    mut stream: TcpStream,
    callback_path: &str,
    state: &str,
    settle: &Mutex<Option<oneshot::Sender<Settled>>>,
) {
    let Some(target) = read_request_target(&mut stream).await else {
        return;
    };
    let Reply {
        status,
        text,
        settled,
    } = classify(&target, callback_path, state);
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Not Found",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
    if let Some(settled) = settled {
        let sender = settle.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(sender) = sender {
            let _ = sender.send(settled);
        }
    }
}

pub struct CallbackServer {
    url: String,
    result: Option<oneshot::Receiver<Settled>>,
    accept: JoinHandle<()>,
}

impl Drop for CallbackServer {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl CallbackServer {
    pub async fn bind(callback_path: String, state: String) -> std::io::Result<Self> {
        let listener = TcpListener::bind((LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let url = format!("http://{LOCALHOST}:{port}{callback_path}");
        let (sender, result) = oneshot::channel();
        let settle = Arc::new(Mutex::new(Some(sender)));
        let accept = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let callback_path = callback_path.clone();
                let state = state.clone();
                let settle = settle.clone();
                tokio::spawn(async move {
                    let served = serve(stream, &callback_path, &state, &settle);
                    let _ = tokio::time::timeout(READ_TIMEOUT, served).await;
                });
            }
        });
        Ok(Self {
            url,
            result: Some(result),
            accept,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub async fn wait(&mut self) -> Settled {
        let Some(result) = self.result.take() else {
            return Err("OAuth callback was already consumed.".to_string());
        };
        result
            .await
            .unwrap_or_else(|_| Err("OAuth callback listener closed.".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/oauth/callback/mcp/linear";

    #[test]
    fn wrong_paths_and_states_are_refused_without_settling() {
        assert_eq!(
            classify("/other?state=s&code=c", PATH, "s"),
            reply(404, FAILURE_TEXT, None)
        );
        let stray = format!("{PATH}?state=old&code=c");
        assert_eq!(classify(&stray, PATH, "s"), reply(400, FAILURE_TEXT, None));
        let stateless = format!("{PATH}?code=c");
        assert_eq!(
            classify(&stateless, PATH, "s"),
            reply(400, FAILURE_TEXT, None)
        );
    }

    #[test]
    fn a_denied_or_empty_response_for_our_state_settles_immediately() {
        let denied = format!("{PATH}?state=s&error=access_denied");
        assert_eq!(
            classify(&denied, PATH, "s").settled,
            Some(Err(
                "OAuth authorization was rejected by the authorization server: access_denied"
                    .to_string()
            ))
        );
        let empty = format!("{PATH}?state=s");
        assert_eq!(
            classify(&empty, PATH, "s").settled,
            Some(Err(
                "OAuth callback is missing an authorization code.".to_string()
            ))
        );
    }

    #[test]
    fn a_valid_response_yields_the_code_and_issuer() {
        let target = format!("{PATH}?state=s&code=abc%2F1&iss=https%3A%2F%2Fas");
        let result = classify(&target, PATH, "s");
        assert_eq!(result.status, 200);
        assert_eq!(result.text, SUCCESS_TEXT);
        assert_eq!(
            result.settled,
            Some(Ok(AuthorizationCallback {
                code: "abc/1".to_string(),
                iss: Some("https://as".to_string())
            }))
        );
        let legacy = format!("{PATH}?state=s&authCode=xyz");
        assert_eq!(
            classify(&legacy, PATH, "s").settled.unwrap().unwrap().code,
            "xyz"
        );
    }

    #[tokio::test]
    async fn a_stray_request_does_not_consume_the_transaction() {
        let mut server = CallbackServer::bind(PATH.to_string(), "s".to_string())
            .await
            .unwrap();
        assert!(server.url().starts_with("http://127.0.0.1:"));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let stray = client
            .get(format!("{}?state=old&code=x", server.url()))
            .send()
            .await
            .unwrap();
        assert_eq!(stray.status().as_u16(), 400);
        assert_eq!(stray.text().await.unwrap(), FAILURE_TEXT);

        let good = client
            .get(format!("{}?state=s&code=right", server.url()))
            .send()
            .await
            .unwrap();
        assert_eq!(good.status().as_u16(), 200);
        assert_eq!(server.wait().await.unwrap().code, "right");
    }

    #[tokio::test]
    async fn dropping_the_server_closes_the_port() {
        let server = CallbackServer::bind(PATH.to_string(), "s".to_string())
            .await
            .unwrap();
        let url = server.url().to_string();
        drop(server);
        tokio::task::yield_now().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for _ in 0..50 {
            if client.get(&url).send().await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the callback port stayed open");
    }
}
