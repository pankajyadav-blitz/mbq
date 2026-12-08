//! Secrets (the password, the session token, cookies) are registered here as soon
//! as they are read, and every message mbq prints or logs passes through
//! [`redact`], so a secret can't leak through an error body or a log line.

use std::sync::{OnceLock, RwLock};

fn registry() -> &'static RwLock<Vec<String>> {
    static SECRETS: OnceLock<RwLock<Vec<String>>> = OnceLock::new();
    SECRETS.get_or_init(|| RwLock::new(Vec::new()))
}

/// Remembers a secret so later output never contains it. Very short values are
/// ignored: masking "a" everywhere would wreck normal output and protect nothing.
pub fn register(secret: &str) {
    let secret = secret.trim();
    if secret.len() < 4 {
        return;
    }
    if let Ok(mut secrets) = registry().write()
        && !secrets.iter().any(|known| known == secret)
    {
        secrets.push(secret.to_string());
        // Longest first, so a secret that contains another is masked whole.
        secrets.sort_by_key(|known| std::cmp::Reverse(known.len()));
    }
}

pub fn redact(text: &str) -> String {
    let mut output = text.to_string();
    if let Ok(secrets) = registry().read() {
        for secret in secrets.iter() {
            if output.contains(secret.as_str()) {
                output = output.replace(secret.as_str(), "***");
            }
            // Also catch the JSON-escaped form of the secret.
            let escaped = serde_json::to_string(secret).unwrap_or_default();
            let escaped = escaped.trim_matches('"');
            if escaped != secret && output.contains(escaped) {
                output = output.replace(escaped, "***");
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_registered_secrets() {
        register("hunter2-secret-pass");
        register("abcd-session-token-1234");
        let text = "login with hunter2-secret-pass failed, token abcd-session-token-1234";
        let masked = redact(text);
        assert!(!masked.contains("hunter2"));
        assert!(!masked.contains("abcd-session"));
        assert_eq!(masked, "login with *** failed, token ***");
    }

    #[test]
    fn masks_json_escaped_form() {
        register(r#"p"ss\word99"#);
        let body = serde_json::json!({"password": r#"p"ss\word99"#}).to_string();
        assert!(!redact(&body).contains("ss\\\\word99"));
        assert!(redact(&body).contains("***"));
    }

    #[test]
    fn ignores_tiny_values() {
        register("ab");
        assert_eq!(redact("abc"), "abc");
    }
}
