use anyhow::Result;
use kly_mcp::load_summary;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const UI_HTML: &str = include_str!("ui.html");

fn generate_csrf_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    format!("msh-{pid:x}-{nanos:x}")
}

pub async fn run_ui_server(port: u16, open_browser: bool) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let actual_port = listener.local_addr()?.port();
    let token = generate_csrf_token();
    let url = format!("http://127.0.0.1:{actual_port}");

    println!("kly UI running on {url} (Press Ctrl+C to stop)");
    if open_browser {
        let _ = std::process::Command::new("open").arg(&url).spawn();
    }

    let allowed_host_ip = format!("127.0.0.1:{actual_port}");
    let allowed_host_local = format!("localhost:{actual_port}");

    loop {
        let (mut sock, _) = listener.accept().await?;
        let token_clone = token.clone();
        let host_ip = allowed_host_ip.clone();
        let host_local = allowed_host_local.clone();

        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let Ok(n) = sock.read(&mut buf).await else {
                return;
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            let first_line = req.lines().next().unwrap_or("");
            let path = first_line.split_whitespace().nth(1).unwrap_or("/");

            let mut host_ok = false;
            let mut req_token = "";
            for line in req.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim();
                    if key == "host" && (val == host_ip || val == host_local) {
                        host_ok = true;
                    } else if key == "x-kly-token" {
                        req_token = val;
                    }
                }
            }

            if !host_ok {
                let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 12\r\n\r\nInvalid Host";
                let _ = sock.write_all(resp.as_bytes()).await;
                return;
            }

            if path == "/api/stats" {
                if req_token != token_clone {
                    let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 10\r\n\r\nCSRF Error";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                let body = serde_json::to_string(&load_summary()).unwrap_or_else(|_| "{}".into());
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            } else {
                let html = UI_HTML.replace("__KLY_CSRF_TOKEN__", &token_clone);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nContent-Length: {}\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
    }
}
