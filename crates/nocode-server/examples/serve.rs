//! 开发用：起一个带 Web UI 的本地服务器（生产走桌面壳；桌面调试模式用 NOCODE_DEBUG_PORT）。
//!
//! ```text
//! NOCODE_DATA_DIR=/tmp/nocode-dev cargo run -p nocode-server --example serve
//! ```

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let cwd_text = cwd.to_string_lossy().to_string();
    // 有 NOCODE_SERVER_TOKEN 时开启鉴权（打印带 token 的 URL）
    let token = std::env::var("NOCODE_SERVER_TOKEN")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let port: u16 = std::env::var("NOCODE_DEBUG_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let running = nocode_server::start_simple(
        nocode_core::runtime::AgentOptions {
            cwd: Some(cwd_text.clone()),
            auto_approve: false,
            workspaces: Vec::new(),
            provider: None,
            model: None,
        },
        port,
        vec![cwd_text],
    )
    .await?;
    let query = token.map(|token| format!("?token={token}")).unwrap_or_default();
    println!("NoCode dev server: http://{}{query}", running.addr);
    tokio::signal::ctrl_c().await?;
    running.shutdown();
    Ok(())
}
