//! A decoder for server-sent events.

/// Collects bytes and yields the data of complete events.
#[derive(Debug, Default)]
pub struct Decoder {
    buffer: Vec<u8>,
    data: Vec<String>,
    /// The last event id, which a client can use to continue a broken stream.
    pub last_id: Option<String>,
    /// How many milliseconds the server wants clients to wait before that.
    pub retry: Option<u64>,
}

impl Decoder {
    /// Adds bytes and returns the events that they complete.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        let mut start = 0;
        while let Some(len) = self.buffer[start..].iter().position(|byte| *byte == b'\n') {
            let line = &self.buffer[start..start + len];
            let line =
                String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line)).into_owned();
            start += len + 1;
            events.extend(self.line(&line));
        }
        self.buffer.drain(..start);
        events
    }

    /// The last event, if the stream ended without the blank line that should follow it.
    pub fn finish(mut self) -> Option<String> {
        let rest = String::from_utf8_lossy(&std::mem::take(&mut self.buffer)).into_owned();
        self.line(&rest).or_else(|| self.line(""))
    }

    fn line(&mut self, line: &str) -> Option<String> {
        if line.is_empty() {
            let data = std::mem::take(&mut self.data);
            return (!data.is_empty()).then(|| data.join("\n"));
        }
        if let Some(data) = line.strip_prefix("data:") {
            self.data.push(data.strip_prefix(' ').unwrap_or(data).to_owned());
        } else if let Some(id) = line.strip_prefix("id:") {
            self.last_id = Some(id.trim().to_owned());
        } else if let Some(retry) = line.strip_prefix("retry:") {
            self.retry = retry.trim().parse().ok().or(self.retry);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_events_across_chunks() {
        let text =
            "event: a\ndata: {\"x\":\"é\"}\n\n: comment\r\ndata: 1\r\ndata: 2\r\n\r\ndata:3\n\n";
        for size in [1, 2, 3, 7, 1000] {
            let mut decoder = Decoder::default();
            let mut events = Vec::new();
            for chunk in text.as_bytes().chunks(size) {
                events.extend(decoder.push(chunk));
            }
            assert_eq!(events, ["{\"x\":\"é\"}", "1\n2", "3"], "chunks of {size}");
            assert_eq!(decoder.finish(), None);
        }
    }

    #[test]
    fn remembers_where_to_continue() {
        let mut decoder = Decoder::default();
        assert_eq!(decoder.push(b"id: 7\nretry: 250\ndata:\n\n"), [""]);
        assert_eq!((decoder.last_id.as_deref(), decoder.retry), (Some("7"), Some(250)));
    }

    #[test]
    fn yields_an_event_that_the_stream_did_not_terminate() {
        let mut decoder = Decoder::default();
        assert!(decoder.push(b"data: last").is_empty());
        assert_eq!(decoder.finish().as_deref(), Some("last"));
    }
}
