pub struct RedactedLogRing {
    max_bytes: usize,
    buffer: Vec<String>,
    current_bytes: usize,
}

impl RedactedLogRing {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            buffer: Vec::new(),
            current_bytes: 0,
        }
    }

    pub fn push_line(&mut self, line: &str) {
        let redacted = redact_secrets(line);
        let line_len = redacted.len() + 1;

        while self.current_bytes + line_len > self.max_bytes && !self.buffer.is_empty() {
            let removed = self.buffer.remove(0);
            self.current_bytes = self.current_bytes.saturating_sub(removed.len() + 1);
        }

        self.current_bytes += line_len;
        self.buffer.push(redacted);
    }

    pub fn excerpt(&self) -> String {
        self.buffer.join("\n")
    }
}

/// Redact sensitive tokens and credentials from build logs.
pub fn redact_secrets(input: &str) -> String {
    // Redact common bearer tokens, keys, passwords, and authorization headers
    let mut output = input.to_string();

    let patterns = [
        ("(?i)(password|passwd|pwd|secret|token|apikey|api_key|auth)\\s*[:=]\\s*[^\\s&;]+", "$1=[REDACTED]"),
        ("(?i)bearer\\s+[a-zA-Z0-9_\\-\\.]+", "Bearer [REDACTED]"),
        ("(?i)https?://[^:]+:[^@]+@", "http://[REDACTED]@[REDACTED]"),
    ];

    for (pattern, replacement) in patterns {
        if let Ok(re) = regex::Regex::new(pattern) {
            output = re.replace_all(&output, replacement).to_string();
        }
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_respects_byte_limit() {
        let mut ring = RedactedLogRing::new(50);
        ring.push_line("line 1: hello");
        ring.push_line("line 2: world");
        ring.push_line("line 3: testing bounded ring log buffer behavior");
        let exc = ring.excerpt();
        assert!(exc.len() <= 60);
    }
}

