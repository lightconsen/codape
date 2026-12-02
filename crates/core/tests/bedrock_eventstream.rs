//! Bedrock's streaming endpoint, decoded end to end over a real socket.
//!
//! The server answers `/invoke-with-response-stream` with the AWS
//! event-stream binary framing; the client must turn the frames into the
//! same `StreamEvent`s an SSE stream produces. One frame is deliberately
//! split across two TCP writes, so a decoder that only reads whole chunks
//! would lose it.

/// The client type, aliased to keep the import list readable.
type AnthropicClient = codape_core::api_client::AnthropicApiClient;

use codape_core::api_client::{ApiClient, ApiConfig, StreamEvent};
use codape_core::providers::cloud::{CloudEndpoint, ProviderKind};
use codape_core::types::ModelId;
use futures::StreamExt as _;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::time::Duration;

fn frame(message_type: &str, event_type: Option<&str>, payload: &[u8]) -> Vec<u8> {
    crate_eventstream_encode(message_type, event_type, payload)
}

/// The fuzz-adjacent test encoder lives in the eventstream module behind
/// `#[cfg(test)]`; this integration test re-encodes the frames itself,
/// following the same format.
fn crate_eventstream_encode(
    message_type: &str,
    event_type: Option<&str>,
    payload: &[u8],
) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut table = [0_u32; 256];
        for (i, entry) in table.iter_mut().enumerate() {
            let mut crc = i as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    0xEDB8_8320 ^ (crc >> 1)
                } else {
                    crc >> 1
                };
            }
            *entry = crc;
        }
        let mut crc = 0xFFFF_FFFF_u32;
        for &byte in bytes {
            crc = table[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
        }
        crc ^ 0xFFFF_FFFF
    }

    let mut headers = Vec::new();
    {
        let mut push_header = |name: &str, value: &[u8]| {
            headers.push(name.len() as u8);
            headers.extend_from_slice(name.as_bytes());
            headers.push(7);
            headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
            headers.extend_from_slice(value);
        };
        push_header(":message-type", message_type.as_bytes());
        if let Some(event) = event_type {
            push_header(":event-type", event.as_bytes());
        }
    }

    let headers_len = headers.len();
    let total = 12 + headers_len + payload.len() + 4;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(&(headers_len as u32).to_be_bytes());
    let prelude_crc = crc32(&out);
    out.extend_from_slice(&prelude_crc.to_be_bytes());
    out.extend_from_slice(&headers);
    out.extend_from_slice(payload);
    let message_crc = crc32(&out);
    out.extend_from_slice(&message_crc.to_be_bytes());
    out
}

#[tokio::test]
async fn a_bedrock_event_stream_decodes_like_sse() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        if let Ok((mut socket, _)) = listener.accept() {
            let mut discard = [0_u8; 8192];
            let _ = socket.read(&mut discard);
            let _ = socket.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/vnd.amazon.eventstream\r\nconnection: close\r\n\r\n",
            );
            let _ = socket.flush();

            let delta = |text: &str| {
                format!(
                    "{{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{text}\"}}}}"
                )
            };
            let frames = [
                frame("event", Some("chunk"), br#"{"type":"message_start"}"#),
                frame("event", Some("chunk"), delta("a").as_bytes()),
                frame("event", Some("chunk"), delta("b").as_bytes()),
                frame(
                    "event",
                    Some("chunk"),
                    br#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
                ),
                frame("event", Some("chunk"), br#"{"type":"message_stop"}"#),
            ];
            // Frame 1 is split across two writes: the decoder must hold the
            // head until the tail arrives.
            let (head, tail) = frames[1].split_at(frames[1].len() - 3);
            let _ = socket.write_all(&frames[0]);
            let _ = socket.write_all(head);
            let _ = socket.flush();
            std::thread::sleep(Duration::from_millis(100));
            let _ = socket.write_all(tail);
            for f in &frames[2..] {
                let _ = socket.write_all(f);
                let _ = socket.flush();
            }
        }
    });

    let mut config = ApiConfig::new("test_key".into()).with_timeout(10);
    config.base_url = format!("http://{address}");
    config.cloud = Some(CloudEndpoint::new(ProviderKind::Bedrock, "us-east-1"));
    let client = AnthropicClient::new(config);

    let mut stream = client
        .create_message_streaming(
            "system",
            &[serde_json::json!({"role": "user", "content": "hi"})],
            &ModelId::sonnet(),
            16,
            &[],
        )
        .await;

    let mut text = String::new();
    let mut stop = None;
    let mut saw_end = false;
    while let Some(event) = stream.next().await {
        match event {
            StreamEvent::TextDelta(delta) => text.push_str(&delta),
            StreamEvent::StopReason(reason) => stop = Some(reason),
            StreamEvent::StreamEnd => saw_end = true,
            StreamEvent::Error(error) => panic!("the bedrock stream failed: {error}"),
            _ => {}
        }
    }
    assert_eq!(text, "ab", "both deltas landed, including the split frame");
    assert_eq!(stop.as_deref(), Some("end_turn"));
    assert!(saw_end, "the stream closes cleanly");
}
