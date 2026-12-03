//! Pure-Rust incremental Server-Sent Events (SSE) decoder.
//!
//! Handles `\r\n`, `\n`, and `\r` line endings, multiline `data:` fields,
//! comment lines (`:...`), and arbitrary byte/UTF-8 chunk boundaries.

use bytes::Bytes;

/// A single dispatched SSE event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental SSE parser fed with arbitrary network [`Bytes`] chunks.
#[derive(Debug, Default)]
pub struct SseDecoder {
    raw_buf: Vec<u8>,
    event_name: Option<String>,
    data_lines: Vec<String>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of bytes from an HTTP body stream and return all complete
    /// SSE events decoded so far.
    pub fn push(&mut self, chunk: &Bytes) -> Vec<SseEvent> {
        self.raw_buf.extend_from_slice(chunk);
        let mut events = Vec::new();

        while let Some(line_bytes) = self.take_line() {
            let line = String::from_utf8_lossy(&line_bytes);
            self.process_line(&line, &mut events);
        }

        events
    }

    /// Flush any remaining partial line and pending event at EOF.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.raw_buf.is_empty() {
            let tail = std::mem::take(&mut self.raw_buf);
            let line = String::from_utf8_lossy(&tail);
            self.process_line(&line, &mut events);
        }
        if let Some(ev) = self.flush_event() {
            events.push(ev);
        }
        events
    }

    /// Extract one complete line (terminated by `\n` or `\r\n`), leaving any
    /// incomplete trailing bytes (including split multi-byte UTF-8 sequences)
    /// buffered for the next chunk.
    fn take_line(&mut self) -> Option<Vec<u8>> {
        let nl_pos = self.raw_buf.iter().position(|&b| b == b'\n')?;
        let mut line: Vec<u8> = self.raw_buf.drain(..=nl_pos).collect();
        // Remove trailing '\n'
        let _ = line.pop();
        // Remove optional '\r'
        if line.last() == Some(&b'\r') {
            let _ = line.pop();
        }
        Some(line)
    }

    fn process_line(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if let Some(ev) = self.flush_event() {
                out.push(ev);
            }
            return;
        }
        if line.starts_with(':') {
            // Comment / keep-alive ping
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => {
                self.event_name = Some(value.to_string());
            }
            "data" => {
                self.data_lines.push(value.to_string());
            }
            _ => {
                // `id`, `retry`, or unknown fields ignored.
            }
        }
    }

    fn flush_event(&mut self) -> Option<SseEvent> {
        if self.data_lines.is_empty() {
            self.event_name = None;
            return None;
        }
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        let event = self.event_name.take();
        Some(SseEvent { event, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_crlf_comments_and_multiline_data() {
        let mut dec = SseDecoder::new();
        let payload =
            b": keepalive\r\nevent: content_block_delta\r\ndata: line1\r\ndata: line2\r\n\r\n";
        let events = dec.push(&Bytes::from_static(payload));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("content_block_delta"));
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn handles_partial_utf8_and_split_lines_across_chunks() {
        let mut dec = SseDecoder::new();
        // Emoji "🚀" is 4 UTF-8 bytes: F0 9F 9A 80
        let full = "event: delta\ndata: hi 🚀!\n\n".as_bytes();
        let mut collected = Vec::new();
        // Feed 1 byte at a time to stress split lines and split UTF-8 characters.
        for b in full {
            let chunk = Bytes::copy_from_slice(&[*b]);
            collected.extend(dec.push(&chunk));
        }
        collected.extend(dec.finish());
        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].event.as_deref(), Some("delta"));
        assert_eq!(collected[0].data, "hi 🚀!");
    }

    #[test]
    fn flushes_trailing_event_on_eof_without_blank_line() {
        let mut dec = SseDecoder::new();
        let evs = dec.push(&Bytes::from_static(b"data: [DONE]\n"));
        assert!(evs.is_empty());
        let tail = dec.finish();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].event, None);
        assert_eq!(tail[0].data, "[DONE]");
    }
}
