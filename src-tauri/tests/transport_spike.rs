use reqwest::Client;
use tokio_stream::StreamExt;

// M0.6 — Transport Stealth Spike
// Goal: prove we can hit /completion from pure Rust (no browser window).
// If this returns 403/Cloudflare challenge, switch to Hidden WebKitGTK transport.
//
// This file must never contain real credentials. To run it manually:
//
//   CLAUDE_POOL_ORG_ID=... \
//   CLAUDE_POOL_CONV_ID=... \
//   CLAUDE_POOL_COOKIE='sessionKeyV3=...; cf_clearance=...; __cf_bm=...' \
//   cargo test --test transport_spike -- --ignored --nocapture
//
// Optional: CLAUDE_POOL_DEVICE_ID, CLAUDE_POOL_MODEL, CLAUDE_POOL_CLIENT_BUILD,
// CLAUDE_POOL_CLIENT_SHA.

fn env_or(name: &str, fallback: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| fallback.to_string())
}

#[tokio::test]
#[ignore = "manual spike: set CLAUDE_POOL_ORG_ID/CONV_ID/COOKIE to run"]
async fn test_transport_stealth_spike() {
    let (Ok(org_id), Ok(conv_id), Ok(cookie)) = (
        std::env::var("CLAUDE_POOL_ORG_ID"),
        std::env::var("CLAUDE_POOL_CONV_ID"),
        std::env::var("CLAUDE_POOL_COOKIE"),
    ) else {
        eprintln!(
            "SKIP: set CLAUDE_POOL_ORG_ID, CLAUDE_POOL_CONV_ID and CLAUDE_POOL_COOKIE \
             (full cookie header for a live session)."
        );
        return;
    };
    let device_id = env_or("CLAUDE_POOL_DEVICE_ID", "test-device-id");
    let model = env_or("CLAUDE_POOL_MODEL", "claude-haiku-5-5");
    let build = env_or("CLAUDE_POOL_CLIENT_BUILD", "0");
    let sha = env_or("CLAUDE_POOL_CLIENT_SHA", "0");

    let client = Client::builder()
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36")
        .build()
        .unwrap();

    let url = format!(
        "https://claude.ai/api/organizations/{}/chat_conversations/{}/completion",
        org_id, conv_id
    );

    let payload = serde_json::json!({
        "prompt": "generate a 10 line poem about yourself",
        "timezone": "UTC",
        "locale": "en-US",
        "model": model,
        "effort": "low",
        "rendering_mode": "messages",
        "thinking_mode": "auto",
        "attachments": [],
        "files": [],
        "tools": [],
        "sync_sources": [],
        "turn_message_uuids": {
            "human_message_uuid": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "assistant_message_uuid": "aaaaaaaa-bbbb-cccc-dddd-ffffffffffff"
        },
        "create_conversation_params": {
            "name": "",
            "model": model,
            "include_conversation_preferences": true,
            "paprika_mode": "auto"
        }
    });

    let response = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .header("anthropic-client-platform", "web_claude_ai")
        .header("anthropic-client-build", build)
        .header("anthropic-client-sha", sha)
        .header("anthropic-device-id", device_id)
        .header("Cookie", cookie)
        .json(&payload)
        .send()
        .await
        .unwrap();

    println!("STATUS: {}", response.status());
    for (k, v) in response.headers() {
        println!("HEADER {}: {}", k, v.to_str().unwrap_or("?"));
    }

    if response.status().as_u16() == 403 {
        println!(
            "RESULT: 403 — likely Cloudflare challenge. Switch to Hidden WebKitGTK transport."
        );
        return;
    }

    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.unwrap();
        let text = String::from_utf8_lossy(&chunk);
        print!("{}", text);

        if text.contains("event: message_stop") {
            println!("\nRESULT: SSE stream received successfully.");
            break;
        }
    }
}
