use regex::Regex;
use std::{borrow::Cow, sync::LazyLock};

const MASK: &str = "[REDACTED]";

// Order matters: consume the entire private key before inspecting individual lines.
static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?ms:-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----.*?(?:-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----|\z))"
).expect("valid PEM pattern")
});
static CREDENTIALS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:gh[pousr]_[A-Za-z0-9_]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{16,}",
        r"|sk-[A-Za-z0-9_-]{20,}|xox[baprs]-[A-Za-z0-9-]{12,}|(?:AKIA|ASIA)[A-Z0-9]{16}",
        r"|[0-9]{6,16}:[A-Za-z0-9_-]{30,}|eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)",
        r"|(?i:\b(?:bearer|basic)[ \t]+[A-Za-z0-9+/_=.-]{8,})",
        // Cover compound names, type annotations and multi-character operators.
        // Mask the rest of the line so a type, operator or expression cannot
        // consume the match while leaving the actual credential in the output.
        r#"|(?i:\b[a-z0-9_-]*(?:api[_-]?key|password|passwd|secret|token|access[_-]?key)(?:[_-]?key(?:[_-]?base)?)?["']?[ \t]*[:=][^\r\n]*)"#,
    )).expect("valid built-in credential patterns")
});

pub fn text(input: &str) -> Cow<'_, str> {
    let pem = PRIVATE_KEY.replace_all(input, |caps: &regex::Captures<'_>| {
        // Keep 1-based line numbers valid for the staged version of a file.
        let mut out = String::new();
        for line in caps[0].split_inclusive('\n') {
            out.push_str(MASK);
            if line.ends_with('\n') {
                out.push('\n');
            }
        }
        out
    });
    match CREDENTIALS.replace_all(&pem, MASK) {
        Cow::Borrowed(_) => pem,
        Cow::Owned(masked) => Cow::Owned(masked),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn removes_multiline_and_prefixed_credentials_without_moving_source_lines() {
        let data = "before\n-----BEGIN OPENSSH PRIVATE KEY-----\nbody bytes\n-----END OPENSSH PRIVATE KEY-----\nafter\n";
        assert_eq!(
            text(data),
            "before\n[REDACTED]\n[REDACTED]\n[REDACTED]\nafter\n"
        );
        assert_eq!(
            text("pwd: DB_PASSWORD = \"fake pass phrase\"."),
            "pwd: [REDACTED]"
        );
        assert_eq!(
            text("Authorization: Bearer example123"),
            "Authorization: [REDACTED]"
        );
        assert_eq!(text("ghp_012345678901234567890"), MASK);
        assert_eq!(
            text("-----BEGIN RSA PRIVATE KEY-----\nunfinished"),
            "[REDACTED]\n[REDACTED]"
        );
        assert_eq!(
            text("Compare eighteen articles."),
            "Compare eighteen articles."
        );
    }
    #[test]
    fn masks_assignment_values_and_preserves_pem_boundaries() {
        for assignment in [
            "password := \"EXAMPLE_ONLY\"",
            "'token' => 'EXAMPLE_ONLY'",
            "password: str = \"EXAMPLE_ONLY\"",
            "password == 'EXAMPLE_ONLY'",
            "SECRET_KEY_BASE=EXAMPLE_ONLY",
            "authToken = EXAMPLE_ONLY",
            "dbPassword = EXAMPLE_ONLY",
            "clientSecret = prefix + 'EXAMPLE_ONLY'",
            "api_key = -----BEGIN PRIVATE KEY-----\nEXAMPLE_ONLY\n-----END PRIVATE KEY-----",
        ] {
            let masked = text(assignment);
            assert!(!masked.contains("EXAMPLE_ONLY"), "{assignment}");
            assert_eq!(masked.lines().count(), assignment.lines().count());
        }
    }
}
