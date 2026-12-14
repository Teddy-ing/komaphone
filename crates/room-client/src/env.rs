//! Centralized `KOMAPHONE_*` environment variable constants and readers for `photocraft-room-client`.
use std::ffi::OsString;

pub const TRUSTED_CERT_ENV: &str = "KOMAPHONE_TRUSTED_CERT";
pub const GOOGLE_CLIENT_CONFIG_ENV: &str = "KOMAPHONE_GOOGLE_CLIENT_CONFIG";

pub fn trusted_cert_path() -> Option<OsString> {
    std::env::var_os(TRUSTED_CERT_ENV)
}

pub fn google_client_config_path() -> Option<OsString> {
    std::env::var_os(GOOGLE_CLIENT_CONFIG_ENV)
}
