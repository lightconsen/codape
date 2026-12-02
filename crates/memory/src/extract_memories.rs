//! Long-term memory extraction agent — AI-powered memory extraction.

use crate::ai_workflow::MemoryWorkflowError;
use crate::long_term::LongTermStore;
use codape_core::api_client::ApiClient;
use codape_core::prompts;

/// Extract long-term memories from conversation and persist them.
///
/// # Arguments
/// * `api_client` — The API client for AI calls.
/// * `store` — The long-term memory store to write into.
/// * `conversation` — Conversation text to analyze.
///
/// # Returns
/// The topics that were written.
/// How many entries one extraction may write.
/// How many entries one extraction may write.
const MAX_EXTRACTION_ENTRIES: usize = 20;

/// Extract long-term memories from conversation and persist them.
///
/// The write side is bounded like the memory tools: at most
/// [`MAX_EXTRACTION_ENTRIES`] entries per call, each entry's content
/// truncated to [`crate::tools::MAX_CONTENT_CHARS`].
///
/// # Arguments
/// * `api_client` — The API client for AI calls.
/// * `store` — The long-term memory store to write into.
/// * `conversation` — Conversation text to analyze.
///
/// # Returns
/// The topics that were written.
pub async fn extract_long_term_memories_ai(
    api_client: &dyn ApiClient,
    store: &LongTermStore,
    conversation: &str,
) -> Result<Vec<String>, MemoryWorkflowError> {
    let entries = prompts::extract_memories(api_client, conversation, "").await?;

    // Bounded like the tool-facing path: the model's output is the input
    // here, and an unbounded array of unbounded entries wrote everything it
    // produced straight into persistent memory. Same cap the memory tools'
    // read side applies, plus the entry-count ceiling above.
    let max_content_chars = crate::tools::MAX_CONTENT_CHARS;

    let mut written = Vec::new();
    for (topic, content) in entries.into_iter().take(MAX_EXTRACTION_ENTRIES) {
        let safe_topic = topic.trim();
        if safe_topic.is_empty() {
            continue;
        }
        let bounded =
            codape_core::text_utils::truncate_on_char_boundary(&content, max_content_chars);
        store.write(safe_topic, bounded)?;
        written.push(safe_topic.to_string());
    }

    Ok(written)
}

/// Extract a single focused memory and persist it.
///
/// # Arguments
/// * `api_client` — The API client for AI calls.
/// * `store` — The long-term memory store to write into.
/// * `conversation` — Conversation text to analyze.
/// * `topic` — The specific topic to extract.
///
/// # Returns
/// Whether a memory was found and written.
pub async fn extract_single_memory_ai(
    api_client: &dyn ApiClient,
    store: &LongTermStore,
    conversation: &str,
    topic: &str,
) -> Result<bool, MemoryWorkflowError> {
    let Some(content) = prompts::extract_single_memory(api_client, conversation, topic).await?
    else {
        return Ok(false);
    };

    let bounded = codape_core::text_utils::truncate_on_char_boundary(
        &content,
        crate::tools::MAX_CONTENT_CHARS,
    );
    store.write(topic, bounded)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_workflow::tests::MockApi;

    #[tokio::test]
    async fn extract_long_term_memories_ai_persists() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LongTermStore::new(tmp.path().to_path_buf());
        let api = MockApi::new(r#"[{"file": "test_topic", "content": "test memory content"}]"#);

        let result = extract_long_term_memories_ai(&api, &store, "conversation text").await;
        assert!(result.is_ok());
        let written = result.unwrap();
        assert!(!written.is_empty());

        let entry = store.read("test_topic").unwrap();
        assert!(entry.is_some());
    }

    /// The extraction output is bounded like the tool-facing path: no more
    /// than 20 entries per extraction, and each entry's content truncated.
    #[tokio::test]
    async fn an_overlarge_extraction_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LongTermStore::new(tmp.path().to_path_buf());
        // 25 entries, each far over the cap.
        let entries: Vec<String> = (0..25)
            .map(|i| {
                format!(
                    r#"{{"file": "topic_{i}", "content": "{}"}}"#,
                    "x".repeat(crate::tools::MAX_CONTENT_CHARS + 1)
                )
            })
            .collect();
        let api = MockApi::new(&format!("[{}]", entries.join(",")));

        let written = extract_long_term_memories_ai(&api, &store, "conversation")
            .await
            .unwrap();
        assert_eq!(written.len(), 20, "the entry cap holds");

        for topic in written.iter().take(3) {
            let entry = store.read(topic).unwrap().expect("written");
            assert!(
                entry.content.chars().count() <= crate::tools::MAX_CONTENT_CHARS,
                "the content cap holds"
            );
        }
    }
}
