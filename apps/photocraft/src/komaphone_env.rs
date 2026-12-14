//! Centralized `KOMAPHONE_*` environment variable names and parsers for the desktop app.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

pub const SERVICE_ENDPOINT: &str = "KOMAPHONE_SERVICE_ENDPOINT";
pub const DATA_DIR: &str = "KOMAPHONE_DATA_DIR";
pub const EXPORTS_DIR: &str = "KOMAPHONE_EXPORTS_DIR";
pub const SINGLE_INSTANCE: &str = "KOMAPHONE_SINGLE_INSTANCE";
pub const FORWARD_ONLY: &str = "KOMAPHONE_FORWARD_ONLY";
#[cfg(test)]
pub const TEST_GPU_FALLBACK_EXIT: &str = "KOMAPHONE_TEST_GPU_FALLBACK_EXIT";

pub fn is_truthy(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim(), "1" | "true"))
}

pub fn single_instance_raw() -> Option<String> {
    std::env::var(SINGLE_INSTANCE).ok()
}

pub fn forward_only() -> bool {
    is_truthy(std::env::var(FORWARD_ONLY).ok().as_deref())
}

pub fn service_endpoint_raw() -> Option<OsString> {
    std::env::var_os(SERVICE_ENDPOINT).filter(|v| !v.is_empty())
}

pub fn exports_dir() -> Option<PathBuf> {
    std::env::var_os(EXPORTS_DIR).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn data_dir() -> Option<PathBuf> {
    resolve_data_dir(std::env::var_os(DATA_DIR).as_deref(), std::env::var_os("LOCALAPPDATA").as_deref(), std::env::current_dir().ok().as_deref())
}

fn resolve_data_dir(explicit: Option<&OsStr>, local_app_data: Option<&OsStr>, cwd: Option<&Path>) -> Option<PathBuf> {
    explicit
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(|root| {
            if root.is_absolute() {
                root
            } else if let Some(dir) = cwd {
                dir.join(&root)
            } else {
                root
            }
        })
        .or_else(|| local_app_data.filter(|v| !v.is_empty()).map(|base| PathBuf::from(base).join("Komaphone")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truthy_flags_and_data_dir_resolution_are_bounded() {
        assert!(is_truthy(Some("1")));
        assert!(is_truthy(Some(" true ")));
        assert!(!is_truthy(Some("0")));
        assert!(!is_truthy(Some("false")));
        assert!(!is_truthy(None));

        let cwd = Path::new("C:/work");
        assert_eq!(resolve_data_dir(Some(OsStr::new("relative-data")), Some(OsStr::new("C:/local")), Some(cwd)), Some(cwd.join("relative-data")));
        assert_eq!(resolve_data_dir(Some(OsStr::new("")), Some(OsStr::new("C:/local")), Some(cwd)), Some(PathBuf::from("C:/local").join("Komaphone")));
        assert_eq!(resolve_data_dir(None, None, Some(cwd)), None);
    }
}
