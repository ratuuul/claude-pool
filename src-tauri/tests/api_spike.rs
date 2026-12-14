use reqwest::Client;
use tokio_stream::StreamExt;

// Manual API spike. No credentials belong in this file; provide them via env:
//
//   CLAUDE_POOL_ORG_ID=... \
//   CLAUDE_POOL_CONV_ID=... \
//   CLAUDE_POOL_COOKIE='sessionKeyV3=...' \
//   cargo test --test api_spike -- --ignored --nocapture

#[tokio::test]
#[ignore = "manual spike: set CLAUDE_POOL_ORG_ID/CONV_ID/COOKIE to run"]
async fn test_claude_completion_stream() {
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
    let client = Client::new();

    let url = format!(
        "https://claude.ai/api/organizations/{org_id}/chat_conversations/{conv_id}/completion"
    );

    let payload = serde_json::json!({
        "prompt": "Say hello in exactly 5 words.",
        "timezone": "UTC",
        "locale": "en-US",
        "model": "claude-sonnet-5-5",
        "effort": "medium",
        "rendering_mode": "messages",
        "thinking_mode": "auto",
        "attachments": [],
        "files": [],
        "tools": [],
        "sync_sources": [],
        "turn_message_uuids": {
            "human_message_uuid": "test-uuid-123"
        },
        "create_conversation_params": {
            "name": "",
            "model": "claude-sonnet-5-5",
            "include_conversation_preferences": true,
            "paprika_mode": "auto"
        }
    });

    let response = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .header("Cookie", cookie)
        .header("anthropic-client-platform", "web_claude_ai")
        .json(&payload)
        .send()
        .await
        .unwrap();

    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.unwrap();
        let text = String::from_utf8_lossy(&chunk);
        println!("{}", text);

        // Check for completion signal
        if text.contains("event: message_stop") {
            break;
        }
    }
}
