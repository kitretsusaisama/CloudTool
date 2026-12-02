// Dynamic secret redaction for logs and container exec output.

pub const MAX_REDACTION_SECRETS: usize = 512;
pub const MAX_REDACTION_SECRET_BYTES: usize = 16 * 1024;

/// Redacts sensitive secret values from strings, replacing them with a safe label.
#[derive(Clone, Default)]
pub struct Redactor {
    /// Needles to replace, sorted longest-first to handle overlaps safely: (value, key)
    needles: Vec<(String, String)>,
}

impl Redactor {
    /// Create a bounded redactor from `(key, secret_value)` pairs.
    ///
    /// Short values are redacted too. This can cause benign log text to be
    /// replaced (for example, a one-character secret), but skipping short
    /// values silently leaks valid credentials such as PINs and short tokens.
    /// Limits are fail-closed so an oversized secret set cannot degrade into
    /// a partially redacted stream.
    pub fn try_from_secrets(
        secrets: impl Iterator<Item = (String, String)>,
    ) -> Result<Self, &'static str> {
        let mut needles: Vec<(String, String)> = Vec::new();

        for (index, (key, value)) in secrets.enumerate() {
            if index >= MAX_REDACTION_SECRETS {
                return Err("too many stored secrets to guarantee bounded redaction");
            }
            if value.len() > MAX_REDACTION_SECRET_BYTES {
                return Err("a stored secret exceeds the maximum redaction size");
            }
            if !value.is_empty() {
                needles.push((value, safe_label(&key)));
            }
        }

        // Longest first prevents a shorter overlapping value masking a longer one.
        needles.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
        Ok(Self { needles })
    }

    /// Redact exact, case-sensitive occurrences of every known secret value.
    ///
    /// This is a single pass over the original input. Generated redaction
    /// markers are never scanned again, avoiding marker corruption when a
    /// secret happens to occur inside another secret's label or replacement.
    pub fn apply(&self, line: &str) -> String {
        if self.needles.is_empty() || line.is_empty() {
            return line.to_owned();
        }

        let mut output = String::with_capacity(line.len());
        let mut cursor = 0usize;
        while cursor < line.len() {
            let remaining = &line[cursor..];
            if let Some((secret, label)) = self
                .needles
                .iter()
                .find(|(secret, _)| remaining.starts_with(secret))
            {
                output.push_str("[REDACTED:");
                output.push_str(label);
                output.push(']');
                cursor += secret.len();
            } else {
                let character = remaining.chars().next().expect("cursor is before end");
                output.push(character);
                cursor += character.len_utf8();
            }
        }
        output
    }

    /// Returns true when there are no active secret values.
    pub fn is_empty(&self) -> bool {
        self.needles.is_empty()
    }
}

fn safe_label(key: &str) -> String {
    let label: String = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(*character, '_' | '-' | '.'))
        .take(64)
        .collect();
    if label.is_empty() { "SECRET".to_string() } else { label }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redactor_replaces_exact_values_including_short_secrets() {
        let secrets = vec![
            ("API_KEY".to_string(), "supersecret123".to_string()),
            ("DB_PASS".to_string(), "password999".to_string()),
            ("PIN".to_string(), "123".to_string()),
        ];
        let redactor = Redactor::try_from_secrets(secrets.into_iter()).unwrap();
        assert_eq!(
            redactor.apply("Connecting with password999 and key supersecret123; pin=123"),
            "Connecting with [REDACTED:DB_PASS] and key [REDACTED:API_KEY]; pin=[REDACTED:PIN]"
        );
    }

    #[test]
    fn redactor_handles_overlaps_longest_first() {
        let secrets = vec![
            ("SUB".to_string(), "foobar123".to_string()),
            ("LONG".to_string(), "foobar123456".to_string()),
        ];
        let redactor = Redactor::try_from_secrets(secrets.into_iter()).unwrap();
        assert_eq!(redactor.apply("token: foobar123456"), "token: [REDACTED:LONG]");
    }

    #[test]
    fn generated_markers_are_not_reprocessed_as_secret_values() {
        let redactor = Redactor::try_from_secrets(vec![
            ("TOKEN_1".to_string(), "secret-value".to_string()),
            ("NUMBER".to_string(), "1".to_string()),
        ].into_iter()).unwrap();
        assert_eq!(redactor.apply("secret-value"), "[REDACTED:TOKEN_1]");
    }

    #[test]
    fn redactor_is_exact_case_sensitive_and_sanitizes_labels() {
        let redactor = Redactor::try_from_secrets(vec![
            ("API\nKEY".to_string(), "SecretValue123".to_string()),
            ("EMPTY".to_string(), String::new()),
        ].into_iter()).unwrap();
        assert_eq!(redactor.apply("SecretValue123 secretvalue123"), "[REDACTED:APIKEY] secretvalue123");
        assert!(!redactor.is_empty());
    }

    #[test]
    fn default_redactor_is_a_noop() {
        let redactor = Redactor::default();
        assert!(redactor.is_empty());
        assert_eq!(redactor.apply("ordinary output"), "ordinary output");
    }

    #[test]
    fn oversized_secret_sets_fail_closed() {
        let values = (0..=MAX_REDACTION_SECRETS)
            .map(|index| (format!("K{index}"), format!("value-{index}")));
        assert!(Redactor::try_from_secrets(values).is_err());
        assert!(Redactor::try_from_secrets(vec![("BIG".into(), "x".repeat(MAX_REDACTION_SECRET_BYTES + 1))].into_iter()).is_err());
    }
}
