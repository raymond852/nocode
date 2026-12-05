//! 真实连接层失败的分类：本地 TLS 服务给出不受信的证书，假代理拒绝 CONNECT。
//!
//! 分类靠在 reqwest 的错误链里认出 `rustls::Error` 和 hyper-util 的隧道错误。
//! 哪天 reqwest 带进另一份 rustls 或换了隧道实现，这里会先挂。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use nocode_providers::error::{FailureKind, FailureReason};
use nocode_providers::retry::{send_with_retry, RetryPolicy};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

/// localhost 的自签证书，有效期 100 年。重新生成：
///
/// ```text
/// openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 36500 \
///   -subj /CN=localhost -addext subjectAltName=DNS:localhost,IP:127.0.0.1 \
///   -keyout key.pem -out cert.pem
/// openssl x509 -in cert.pem -outform der -out self_signed_cert.der
/// openssl pkcs8 -topk8 -nocrypt -in key.pem -outform der -out self_signed_key.der
/// ```
const CERT: &[u8] = include_bytes!("fixtures/self_signed_cert.der");
const KEY: &[u8] = include_bytes!("fixtures/self_signed_key.der");

fn fast_policy() -> RetryPolicy {
    RetryPolicy {
        max_attempts: 3,
        base_delay_ms: 1,
        jitter: false,
        ..Default::default()
    }
}

/// 用自签证书握手的 TLS 服务，返回端口和收到的连接数。
async fn tls_server() -> (u16, Arc<AtomicUsize>) {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(CERT)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY)),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let _ = acceptor.accept(stream).await;
            });
        }
    });
    (port, accepted)
}

/// 对每个 CONNECT 都回 407 的 HTTP 代理，返回端口和收到的 CONNECT 请求数。
async fn refusing_proxy() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let connects = Arc::new(AtomicUsize::new(0));
    let counter = connects.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&chunk[..n]),
                    }
                }
                if request.starts_with(b"CONNECT model.invalid:443 ") {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 407 Proxy Authentication Required\r\ncontent-length: 0\r\n\r\n",
                    )
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (port, connects)
}

/// 原版不重试 TLS 校验失败：证书不受信，换个时间重发也一样。
#[tokio::test]
async fn untrusted_certificate_fails_once_as_tls_error() {
    let (port, accepted) = tls_server().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("https://127.0.0.1:{port}/v1/messages");
    let error = send_with_retry(&fast_policy(), None, || client.post(&url))
        .await
        .unwrap_err();
    let details = error.details();
    assert_eq!(
        (details.kind, details.code, details.reason),
        (FailureKind::Fatal, "tls_error", FailureReason::TlsError),
        "{error}"
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 1, "TLS 失败不该重试");
    // 握手失败的原因在 io::Error 的 payload 里，报错文本要带上它
    assert!(
        error.to_string().contains("invalid peer certificate"),
        "{error}"
    );
}

#[tokio::test]
async fn proxy_refusal_is_a_retryable_proxy_error() {
    let (port, connects) = refusing_proxy().await;
    let proxy = reqwest::Proxy::https(format!("http://127.0.0.1:{port}")).unwrap();
    let client = reqwest::Client::builder().proxy(proxy).build().unwrap();
    let error = send_with_retry(&fast_policy(), None, || {
        client.post("https://model.invalid/v1/messages")
    })
    .await
    .unwrap_err();
    let details = error.details();
    assert_eq!(
        (details.kind, details.code, details.reason),
        (
            FailureKind::Transient,
            "proxy_error",
            FailureReason::ProxyError
        ),
        "{error}"
    );
    assert_eq!(connects.load(Ordering::SeqCst), 3, "代理错误照常重试");
}
