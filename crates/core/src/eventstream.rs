//! The AWS event-stream binary framing, decoded.
//!
//! Bedrock and Mantle answer `/invoke-with-response-stream` with this
//! framing, not with SSE: length-prefixed binary frames carrying the same
//! Anthropic event JSON the SSE stream carries, one per frame. The frames
//! arrive as
//!
//! ```text
//! total_length (4, BE) | headers_length (4, BE) | prelude_crc (4)
//! headers (TLV) | payload | message_crc (4)
//! ```
//!
//! and a header is `name_len (1) | name | value_type (1) | value`, where the
//! types that matter here are `7` (string, 2-byte big-endian length) and
//! `6` (byte array, same shape). `:message-type` is `event` for a normal
//! Anthropic event and `exception` for an error, whose payload is a JSON
//! object with `__type` and `Message`.
//!
//! The decoder is incremental: it keeps whatever bytes it was handed that do
//! not yet compose a full frame, so a frame split across TCP reads is
//! decoded once its tail arrives.

/// A decoded event-stream frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventFrame {
    /// The `:message-type` header: `event` or `exception`.
    pub message_type: String,
    /// The `:event-type` header, when the frame carries one.
    pub event_type: Option<String>,
    /// The frame payload, kept raw for the caller to parse.
    pub payload: Vec<u8>,
}

/// CRC32 (IEEE, reflected, polynomial `0xEDB88320`) — the checksum both the
/// prelude and the message tail carry.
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

/// An error while decoding the framing: corrupt bytes, not a provider
/// answer.
#[derive(Debug)]
pub struct FrameError(pub String);

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "event-stream framing error: {}", self.0)
    }
}

impl std::error::Error for FrameError {}

/// The incremental decoder.
#[derive(Debug, Default)]
pub struct AwsEventStreamDecoder {
    buffer: Vec<u8>,
}

impl AwsEventStreamDecoder {
    /// Feed bytes and drain every complete frame.
    ///
    /// Returns the frames in order, leaving incomplete trailing bytes in the
    /// buffer for the next call.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<EventFrame>, FrameError> {
        self.buffer.extend_from_slice(bytes);
        let mut frames = Vec::new();
        while let Some(total) = self.frame_total_length() {
            if self.buffer.len() < total {
                break;
            }
            let frame_bytes = self.buffer.drain(..total).collect::<Vec<u8>>();
            frames.push(Self::decode_frame(&frame_bytes)?);
        }
        Ok(frames)
    }

    /// The total length of the next frame, when the prelude has arrived.
    fn frame_total_length(&self) -> Option<usize> {
        if self.buffer.len() < 8 {
            return None;
        }
        let total = u32::from_be_bytes([
            self.buffer[0],
            self.buffer[1],
            self.buffer[2],
            self.buffer[3],
        ]);
        usize::try_from(total).ok()
    }

    /// Decode one complete frame's bytes into an [`EventFrame`].
    fn decode_frame(bytes: &[u8]) -> Result<EventFrame, FrameError> {
        if bytes.len() < 12 {
            return Err(FrameError(format!(
                "frame is {} bytes, prelude needs 12",
                bytes.len()
            )));
        }
        let total = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        let headers_len = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        if total != bytes.len() {
            return Err(FrameError(format!(
                "frame claims {total} bytes but carries {}",
                bytes.len()
            )));
        }
        let prelude_crc = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if crc32(&bytes[..8]) != prelude_crc {
            return Err(FrameError("prelude CRC mismatch".into()));
        }
        let headers_end = 12 + headers_len;
        if headers_end > total.saturating_sub(4) {
            return Err(FrameError(format!(
                "headers run past the frame: {headers_len}"
            )));
        }

        // Walk the TLV headers. Types other than the two string-shaped ones
        // this protocol uses are skipped by their encoded lengths.
        let mut pos = 12;
        let mut message_type = String::new();
        let mut event_type = None;
        while pos < headers_end {
            let name_len = usize::from(bytes[pos]);
            pos += 1;
            if pos + name_len > headers_end {
                return Err(FrameError("header name runs past the header block".into()));
            }
            let name = String::from_utf8_lossy(&bytes[pos..pos + name_len]).into_owned();
            pos += name_len;
            if pos >= headers_end {
                return Err(FrameError("header has no value type".into()));
            }
            let value_type = bytes[pos];
            pos += 1;
            // 0/1 are boolean (no value); 2,3 short; 4 int; 5 long; 6/7
            // length-prefixed; 8 timestamp; 9 uuid. Only the lengths matter
            // for skipping — the two string-shaped types carry the names we
            // read.
            let value_len = match value_type {
                0 | 1 => 0,
                2 => 1,
                3 => 2,
                4 | 8 => 4,
                5 | 9 => 8,
                6 | 7 => {
                    if pos + 2 > headers_end {
                        return Err(FrameError("header value length truncated".into()));
                    }
                    let len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
                    pos += 2;
                    if pos + len > headers_end {
                        return Err(FrameError("header value runs past the header block".into()));
                    }
                    let value = &bytes[pos..pos + len];
                    match (value_type, name.as_str()) {
                        (7, ":message-type") => {
                            message_type = String::from_utf8_lossy(value).into_owned();
                        }
                        (7, ":event-type") => {
                            event_type = Some(String::from_utf8_lossy(value).into_owned());
                        }
                        _ => {}
                    }
                    pos += len;
                    continue;
                }
                other => {
                    return Err(FrameError(format!("unknown header value type {other}")));
                }
            };
            pos += value_len;
        }

        let payload_end = total - 4;
        let payload = bytes[headers_end..payload_end].to_vec();
        let message_crc = u32::from_be_bytes([
            bytes[payload_end],
            bytes[payload_end + 1],
            bytes[payload_end + 2],
            bytes[payload_end + 3],
        ]);
        if crc32(&bytes[..payload_end]) != message_crc {
            return Err(FrameError("message CRC mismatch".into()));
        }

        Ok(EventFrame {
            message_type,
            event_type,
            payload,
        })
    }
}

/// Build one event-stream frame from its parts — the test encoder, kept next
/// to the decoder so the two halves of the format live in one file.
#[cfg(test)]
pub(crate) fn encode_frame(
    message_type: &str,
    event_type: Option<&str>,
    payload: &[u8],
) -> Vec<u8> {
    let mut headers = Vec::new();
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

    let headers_len = headers.len();
    let total = 12 + headers_len + payload.len() + 4;
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&(total as u32).to_be_bytes());
    frame.extend_from_slice(&(headers_len as u32).to_be_bytes());
    let prelude_crc = crc32(&frame);
    frame.extend_from_slice(&prelude_crc.to_be_bytes());
    frame.extend_from_slice(&headers);
    frame.extend_from_slice(payload);
    let message_crc = crc32(&frame);
    frame.extend_from_slice(&message_crc.to_be_bytes());
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_payload(frame: &EventFrame, key: &str) -> serde_json::Value {
        serde_json::from_slice::<serde_json::Value>(&frame.payload).unwrap()[key].clone()
    }

    #[test]
    fn one_complete_frame_decodes() {
        let payload =
            br#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"hi"}}"#;
        let frame = encode_frame("event", Some("chunk"), payload);
        let mut decoder = AwsEventStreamDecoder::default();
        let frames = decoder.feed(&frame).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].message_type, "event");
        assert_eq!(frames[0].event_type.as_deref(), Some("chunk"));
        assert_eq!(frame_payload(&frames[0], "type"), "content_block_delta");
    }

    #[test]
    fn a_frame_split_across_feeds_decodes_once_whole() {
        let payload = br#"{"type":"message_stop"}"#;
        let frame = encode_frame("event", Some("chunk"), payload);
        let (head, tail) = frame.split_at(7);
        let mut decoder = AwsEventStreamDecoder::default();
        assert!(decoder.feed(head).unwrap().is_empty());
        let frames = decoder.feed(tail).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].message_type, "event");
        assert_eq!(frame_payload(&frames[0], "type"), "message_stop");
    }

    #[test]
    fn two_frames_feed_two_events() {
        let frames_bytes = [
            encode_frame("event", Some("chunk"), br#"{"type":"message_start"}"#),
            encode_frame("event", Some("chunk"), br#"{"type":"message_stop"}"#),
        ]
        .concat();
        let mut decoder = AwsEventStreamDecoder::default();
        let frames = decoder.feed(&frames_bytes).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frame_payload(&frames[0], "type"), "message_start");
        assert_eq!(frame_payload(&frames[1], "type"), "message_stop");
    }

    #[test]
    fn a_flipped_byte_is_refused() {
        let mut frame = encode_frame("event", Some("chunk"), br#"{"type":"message_stop"}"#);
        let last = frame.len() - 1;
        frame[last] ^= 0xFF; // corrupt the message CRC
        let mut decoder = AwsEventStreamDecoder::default();
        assert!(decoder.feed(&frame).is_err());
    }

    #[test]
    fn an_exception_frame_carries_its_type() {
        let frame = encode_frame("exception", None, br#"{"__type":"ThrottlingException"}"#);
        let mut decoder = AwsEventStreamDecoder::default();
        let frames = decoder.feed(&frame).unwrap();
        assert_eq!(frames[0].message_type, "exception");
        assert!(frames[0].event_type.is_none());
    }
}
