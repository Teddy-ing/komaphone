//! Native Komaphone GitHub Releases update check.
//! Queries only `Teddy-ing/komaphone` GitHub Releases with a generic User-Agent and never offers
//! upstream PhotoCraft releases or performs in-place self-replacement of launcher-verified binaries.

use std::sync::mpsc::{self, Receiver};

use photocraft_engine::updates_cmds::{CheckFn, CheckResult, RELEASES, Release};

const USER_AGENT: &str = "Komaphone/Update";
const MAX_TAG_BYTES: usize = 128;

pub fn service() -> Option<CheckFn> {
    Some(Box::new(start))
}

fn start() -> Result<Receiver<CheckResult>, String> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("komaphone-update-check".into())
        .spawn(move || {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(check_once)).unwrap_or_else(|_| Err("The update check stopped unexpectedly".into()));
            let _ = tx.send(result);
        })
        .map_err(|e| format!("Could not start update check: {e}"))?;
    Ok(rx)
}

fn check_once() -> CheckResult {
    let http = craft_update::Http::new(USER_AGENT)?;
    let found = craft_update::check_for_update(&photocraft_ui_egui::UPDATE_APP, &http, photocraft_engine::build_info::VERSION)?;
    match found {
        Some(release) => to_engine_release(&release).map(Some),
        None => Ok(None),
    }
}

/// Convert a release returned by `craft_update` into the engine's `Release`, constructing the
/// download page strictly from our pinned `RELEASES` origin and a validated tag.
fn to_engine_release(release: &craft_update::Release) -> Result<Release, String> {
    let tag = release.tag.as_str();
    if tag.is_empty() || tag.len() > MAX_TAG_BYTES || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+')) {
        return Err("Invalid release tag".into());
    }
    let version = match &release.version {
        Some(v) => v.to_string(),
        None => tag.strip_prefix('v').unwrap_or(tag).to_string(),
    };
    if version.is_empty() {
        return Err("Invalid release version".into());
    }
    Ok(Release { version, url: format!("{RELEASES}/tag/{tag}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_url_is_pinned_to_komaphone_repo_and_rejects_bad_tags() {
        assert_eq!(photocraft_ui_egui::UPDATE_APP.repo, "Teddy-ing/komaphone");
        assert_eq!(photocraft_ui_egui::UPDATE_APP.name, "Komaphone");
        assert!(!photocraft_ui_egui::UPDATE_APP.developer.contains("ArtCraft"));
        assert_eq!(RELEASES, "https://github.com/Teddy-ing/komaphone/releases");

        let parsed = to_engine_release(&craft_update::Release {
            tag: "v0.21.0".into(),
            version: craft_update::parse_version("0.21.0"),
            name: "Komaphone 0.21.0".into(),
            html_url: "https://untrusted.example/malicious".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(parsed.version, "0.21.0");
        assert_eq!(parsed.url, "https://github.com/Teddy-ing/komaphone/releases/tag/v0.21.0");

        for bad_tag in ["", "v1.0.0/../evil", "v1.0.0?x=1", "v1.0.0\n", &"a".repeat(MAX_TAG_BYTES + 1)] {
            assert!(to_engine_release(&craft_update::Release { tag: bad_tag.into(), ..Default::default() }).is_err(), "must reject tag {bad_tag:?}");
        }
    }
}
