//! Portable validation helpers for local username + password authentication.
//! Kept in sync with `apps/komaphone-service/src/identity/local.rs`.
use crate::{Error, Result};

pub const USERNAME_MIN: usize = 3;
pub const USERNAME_MAX: usize = 32;
pub const PASSWORD_MIN: usize = 12;
pub const PASSWORD_MAX: usize = 256;

/// Trim and validate a local username (`3..=32` ASCII `[A-Za-z0-9._-]`,
/// starting and ending with an ASCII letter or digit, no consecutive `..`).
/// Returns the trimmed display username; callers compare/store ASCII lowercase.
pub fn normalize_username(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if !(USERNAME_MIN..=USERNAME_MAX).contains(&trimmed.len()) {
        return Err(Error::Invalid("Username must be 3 to 32 ASCII characters".into()));
    }
    let bytes = trimmed.as_bytes();
    if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        return Err(Error::Invalid("Username may use only ASCII letters, digits, '.', '_' and '-'".into()));
    }
    let first_ok = bytes.first().is_some_and(u8::is_ascii_alphanumeric);
    let last_ok = bytes.last().is_some_and(u8::is_ascii_alphanumeric);
    if !first_ok || !last_ok || trimmed.contains("..") {
        return Err(Error::Invalid("Username must start and end with a letter or digit without consecutive dots".into()));
    }
    Ok(trimmed.to_owned())
}

/// Validate a plaintext password length (`12..=256` UTF-8 bytes) and forbid control characters.
/// Passwords are never trimmed so intentional spaces remain intact.
pub fn validate_password(password: &str) -> Result<()> {
    if !(PASSWORD_MIN..=PASSWORD_MAX).contains(&password.len()) {
        return Err(Error::Invalid("Password must be 12 to 256 bytes".into()));
    }
    if password.chars().any(char::is_control) {
        return Err(Error::Invalid("Password must not contain control characters".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn username_and_password_validation_rules() {
        assert_eq!(normalize_username("  Alice_99 ").unwrap(), "Alice_99");
        assert_eq!(normalize_username("a-b.c").unwrap(), "a-b.c");
        for bad in ["", "ab", &"a".repeat(33), ".alice", "alice.", "-a1", "a1-", "_a1", "a1_", "a..b", "a b", "a\tb", "alicé", "a@b.com"] {
            assert!(normalize_username(bad).is_err(), "expected invalid username: {bad:?}");
        }
        assert!(validate_password("correct horse battery staple").is_ok());
        assert!(validate_password(&"p".repeat(12)).is_ok());
        assert!(validate_password(&"p".repeat(256)).is_ok());
        for bad in ["", "short-11-ch", &"p".repeat(257), "valid-prefix\nline", "valid-prefix\0nul", "valid-prefix\ttab"] {
            assert!(validate_password(bad).is_err(), "expected invalid password");
        }
    }
}
