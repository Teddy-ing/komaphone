#![cfg_attr(not(test), windows_subsystem = "windows")]
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
//! Hosted candidate launcher, reusing K4's verified copy/lock/export primitives.

#[cfg(all(target_os = "windows", not(debug_assertions), not(target_feature = "crt-static")))]
compile_error!("The Windows launcher requires RUSTFLAGS='-C target-feature=+crt-static'");

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

type Result<T> = std::result::Result<T, String>;
const MAX_FILE_BYTES: u64 = 200 * 1024 * 1024;
const MAX_DEEP_LINK_BYTES: usize = 512;
const MAX_LAUNCHER_PATH_BYTES: usize = 1024;
static COPY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
struct Package<'a> {
    manifest_sha: &'a str,
    app_sha: &'a str,
    profile: &'a str,
}
impl Package<'_> {
    fn validate(&self) -> Result<()> {
        for hash in [self.manifest_sha, self.app_sha] {
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase()) {
                return Err("Package hashes must be uppercase SHA256".into());
            }
        }
        if !self.profile.starts_with("k65-hosted")
            || self.profile.len() > 64
            || !self.profile.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("Invalid isolated hosted profile".into());
        }
        Ok(())
    }
}
fn compiled_package() -> Result<Package<'static>> {
    let package = Package {
        manifest_sha: option_env!("KOMAPHONE_PACKAGE_MANIFEST_SHA").ok_or("Launcher missing manifest pin")?,
        app_sha: option_env!("KOMAPHONE_PACKAGE_APP_SHA").ok_or("Launcher missing app pin")?,
        profile: option_env!("KOMAPHONE_PACKAGE_PROFILE").ok_or("Launcher missing profile")?,
    };
    package.validate()?;
    Ok(package)
}
const FILES: &[&str] = &[
    "photocraft.exe",
    "google-desktop-client.json",
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "NOTICE",
    "ATTRIBUTION.md",
    "assets/fonts/OFL-Inter.txt",
    "assets/fonts/OFL-JetBrainsMono.txt",
    "assets/icons/LICENSE-lucide.txt",
    "assets/icons/LICENSE-noun-magnetic-lasso.txt",
    "assets/icons/LICENSE-symmetry-axes.txt",
    "assets/dict/LICENSE-SCOWL.txt",
    "assets/app-icon/LICENSE.txt",
    "crates/algo/data/LICENSE-libfacedetection.txt",
    "crates/ui-egui/src/LICENSE-solarized.txt",
    "crates/ui-egui/src/i18n/LICENSE-translations.txt",
    "docs/komaphone/k65-friends.md",
    "package-info.json",
    "SHA256SUMS",
];

// These bounded filesystem and process-lock helpers are retained from the K4
// launcher, with only its now-unused service binary pin removed.
include!("verified_files.rs");

fn program_directory(destination: &Path, package: Package<'_>) -> PathBuf {
    destination.join("programs").join(package.manifest_sha)
}
fn prepare(source: &Path, destination: &Path, package: Package<'_>) -> Result<()> {
    package.validate()?;
    let hashes = verify_candidate(&source.join("candidate"), package)?;
    let program = program_directory(destination, package);
    for (path, hash) in hashes {
        copy_verified(&source.join("candidate").join(&path), &program.join(path), &destination.join("copy-staging"), &hash, MAX_FILE_BYTES)?;
    }
    verify_candidate(&program, package)?;
    ensure_directory(&destination.join("data"))?;
    ensure_directory(&destination.join("config"))?;
    Ok(())
}
fn validate_komaphone_join_uri(raw: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > MAX_DEEP_LINK_BYTES {
        return Err("komaphone:// link is empty or exceeds 512 bytes".into());
    }
    if !raw.bytes().all(|b| b.is_ascii_graphic()) || raw.contains('"') || raw.contains('\'') || raw.contains('#') || raw.contains("..") || raw.contains('\\') {
        return Err("komaphone:// link contains disallowed characters".into());
    }
    let Some(prefix) = raw.get(..12) else {
        return Err("Unsupported URI scheme".into());
    };
    if !prefix.eq_ignore_ascii_case("komaphone://") {
        return Err("Unsupported URI scheme".into());
    }
    let after_scheme = raw.get(12..).ok_or("Unsupported URI scheme")?;
    let (authority_and_path, query) = match after_scheme.split_once('?') {
        Some((head, q)) => (head, Some(q)),
        None => (after_scheme, None),
    };
    if authority_and_path.contains('@') {
        return Err("Credentials are not allowed in komaphone:// links".into());
    }
    let Some((host, code_or_token)) = authority_and_path.split_once('/') else {
        return Err("komaphone:// link must use komaphone://join/<CODE>".into());
    };
    if !host.eq_ignore_ascii_case("join") || code_or_token.is_empty() || code_or_token.contains('/') {
        return Err("Invalid komaphone://join/ invite code".into());
    }
    if let Some(q) = query {
        if q.is_empty() || q.contains('&') {
            return Err("Invalid query string in komaphone:// link".into());
        }
        let Some((key, value)) = q.split_once('=') else {
            return Err("Malformed query parameter in komaphone:// link".into());
        };
        if key != "endpoint" || value.is_empty() {
            return Err("Unsupported query parameter in komaphone:// link".into());
        }
    }
    Ok(())
}

fn parse_launch_arg<I, S>(args: I) -> Result<Option<String>>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut iter = args.into_iter();
    let _program = iter.next();
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    if iter.next().is_some() {
        return Err("This helper accepts only an optional komaphone://join/ link".into());
    }
    let raw = first.into().into_string().map_err(|_| "This helper accepts only an optional komaphone://join/ link".to_owned())?;
    validate_komaphone_join_uri(&raw).map_err(|_| "This helper accepts only an optional komaphone://join/ link".to_owned())?;
    Ok(Some(raw))
}

fn preferred_uri_launcher(current_exe: &Path) -> PathBuf {
    let is_safe_gpu = current_exe.file_name().and_then(|s| s.to_str()).is_some_and(|name| name.eq_ignore_ascii_case("start-komaphone-safe-gpu.exe"));
    if is_safe_gpu {
        if let Some(parent) = current_exe.parent() {
            let normal = parent.join("Start-Komaphone.exe");
            if metadata(&normal).is_ok_and(|info| info.is_file()) {
                return normal;
            }
        }
    }
    current_exe.to_path_buf()
}

fn uri_registration_commands(launcher_exe: &Path) -> Result<Vec<Vec<String>>> {
    if !launcher_exe.is_absolute() {
        return Err("URI launcher path must be absolute".into());
    }
    let exe_str = launcher_exe.to_str().ok_or("URI launcher path must be valid Unicode")?;
    if exe_str.is_empty()
        || exe_str.len() > MAX_LAUNCHER_PATH_BYTES
        || exe_str.contains('"')
        || exe_str.chars().any(|c| c.is_control())
        || !exe_str.to_ascii_lowercase().ends_with(".exe")
    {
        return Err("URI launcher path contains unsupported characters".into());
    }
    Ok(vec![
        vec![
            "add".into(),
            r"HKCU\Software\Classes\komaphone".into(),
            "/ve".into(),
            "/t".into(),
            "REG_SZ".into(),
            "/d".into(),
            "URL:Komaphone Invite Protocol".into(),
            "/f".into(),
        ],
        vec![
            "add".into(),
            r"HKCU\Software\Classes\komaphone".into(),
            "/v".into(),
            "URL Protocol".into(),
            "/t".into(),
            "REG_SZ".into(),
            "/d".into(),
            String::new(),
            "/f".into(),
        ],
        vec![
            "add".into(),
            r"HKCU\Software\Classes\komaphone\DefaultIcon".into(),
            "/ve".into(),
            "/t".into(),
            "REG_SZ".into(),
            "/d".into(),
            format!("{exe_str},0"),
            "/f".into(),
        ],
        vec![
            "add".into(),
            r"HKCU\Software\Classes\komaphone\shell\open\command".into(),
            "/ve".into(),
            "/t".into(),
            "REG_SZ".into(),
            "/d".into(),
            format!("\"{exe_str}\" \"%1\""),
            "/f".into(),
        ],
    ])
}

#[cfg(windows)]
fn skip_uri_registration() -> bool {
    std::env::var_os("KOMAPHONE_SKIP_URI_REGISTER").is_some_and(|v| !v.is_empty() && v != "0")
}

#[cfg(windows)]
fn register_uri_scheme(launcher_exe: &Path, destination: &Path) {
    if skip_uri_registration() {
        return;
    }
    let outcome: Result<()> = (|| {
        check_ancestors(launcher_exe)?;
        if !metadata(launcher_exe)?.is_file() {
            return Err("URI launcher is not a regular file".into());
        }
        let windows = std::env::var_os("SystemRoot").ok_or("SystemRoot is unavailable")?;
        let reg_exe = PathBuf::from(windows).join("System32").join("reg.exe");
        if !reg_exe.is_absolute() || !reg_exe.is_file() {
            return Err("Windows reg.exe is unavailable".into());
        }
        let commands = uri_registration_commands(launcher_exe)?;
        use std::os::windows::process::CommandExt;
        for args in commands {
            let status = Command::new(&reg_exe)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(0x08000000)
                .status()
                .map_err(|e| format!("Invoke reg.exe: {e}"))?;
            if !status.success() {
                return Err(format!("reg.exe exited with {status}"));
            }
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            let _ = append_event(destination, serde_json::json!({"event":"uri_scheme_registered"}));
        }
        Err(message) => {
            let _ = append_event(destination, serde_json::json!({"event":"uri_scheme_register_failed","message":message}));
        }
    }
}

#[cfg(not(windows))]
fn register_uri_scheme(_launcher_exe: &Path, _destination: &Path) {}

fn app_command(app: &Path, destination: &Path, safe_gpu: bool, deep_link: Option<&str>, forward_only: bool) -> Result<Command> {
    let google_configuration = app.parent().ok_or("Missing installed program folder")?.join("google-desktop-client.json");
    if !google_configuration.is_absolute() {
        return Err("Installed Google Desktop configuration path must be absolute".into());
    }
    let exports = destination.join("exports");
    ensure_directory(&exports)?;
    let mut command = Command::new(app);
    command
        .current_dir(&exports)
        .env("KOMAPHONE_DATA_DIR", destination.join("data"))
        .env("KOMAPHONE_EXPORTS_DIR", exports)
        .env("PHOTOCRAFT_CONFIG_DIR", destination.join("config"))
        // Opt this isolated per-user profile into single-instance IPC so komaphone:// links
        // clicked while Komaphone is open hand off to the running window.
        .env("KOMAPHONE_SINGLE_INSTANCE", "1")
        // Only the verified sidecar path enters the child environment, never its value.
        .env("KOMAPHONE_GOOGLE_CLIENT_CONFIG", google_configuration)
        // Use the application's compiled hosted endpoint and normal public trust.
        .env_remove("KOMAPHONE_TRUSTED_CERT")
        .env_remove("KOMAPHONE_SERVICE_ENDPOINT")
        .env_remove("PHOTOCRAFT_CONTROL_TOKEN");
    if forward_only {
        command.env("KOMAPHONE_FORWARD_ONLY", "1");
    } else {
        command.env_remove("KOMAPHONE_FORWARD_ONLY");
    }
    if safe_gpu && !forward_only {
        command.arg("--safe-gpu");
    }
    if let Some(uri) = deep_link {
        validate_komaphone_join_uri(uri)?;
        command.arg(uri);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    Ok(command)
}

fn forward_deep_link(app: &Path, destination: &Path, uri: &str) -> Result<()> {
    append_event(destination, serde_json::json!({"event":"deep_link_forward"}))?;
    let status =
        app_command(app, destination, false, Some(uri), true)?.status().map_err(|e| format!("Cannot forward komaphone:// link to running Komaphone: {e}"))?;
    let forwarded = append_event(destination, serde_json::json!({"event":"deep_link_forwarded","success":status.success(),"code":status.code()}));
    forwarded?;
    if !status.success() {
        return Err(
            "Komaphone is already running and could not accept the invite link. Copy the code and paste it in Shared canvases > Join by code, or close Komaphone and click the link again."
                .into(),
        );
    }
    Ok(())
}

fn launch(source: &Path, destination: &Path, safe_gpu: bool, package: Package<'_>, deep_link: Option<&str>, register_launcher: Option<&Path>) -> Result<()> {
    let Some(_profile_lock) = try_lock_profile(destination)? else {
        let Some(uri) = deep_link else {
            return Err("Cannot exclusively open this profile; close its existing Komaphone window before relaunching".into());
        };
        let program = program_directory(destination, package);
        verify_candidate(&program, package)?;
        let app = program.join("photocraft.exe");
        require_hash(&app, package.app_sha, MAX_FILE_BYTES)?;
        return forward_deep_link(&app, destination, uri);
    };
    append_event(destination, serde_json::json!({"event":"prepare","safe_gpu":safe_gpu,"deep_link":deep_link.is_some()}))?;
    prepare(source, destination, package)?;
    let app = program_directory(destination, package).join("photocraft.exe");
    require_hash(&app, package.app_sha, MAX_FILE_BYTES)?;
    append_event(
        destination,
        serde_json::json!({"event":"verified","manifest_sha256":package.manifest_sha,"app_sha256":package.app_sha,"profile":package.profile}),
    )?;
    if let Some(launcher_exe) = register_launcher {
        register_uri_scheme(launcher_exe, destination);
    }
    let mut child = app_command(&app, destination, safe_gpu, deep_link, false)?
        .spawn()
        .map_err(|e| format!("Cannot start Komaphone: {e}. Check the Microsoft Visual C++ x64 runtime and graphics driver."))?;
    let launched = append_event(destination, serde_json::json!({"event":"launched","pid":child.id(),"safe_gpu":safe_gpu,"deep_link":deep_link.is_some()}));
    // Keep the exclusive profile lock even if log writing fails after spawning.
    let status = child.wait().map_err(|e| format!("Wait for Komaphone: {e}"))?;
    let exited = append_event(destination, serde_json::json!({"event":"process_exit","success":status.success(),"code":status.code()}));
    launched?;
    exited?;
    if !status.success() {
        return Err(format!("Komaphone exited with {status}. Try Start-Komaphone-Safe-GPU.exe after closing the app."));
    }
    Ok(())
}
fn run() -> Result<()> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is unavailable")?);
    if !local.is_absolute() {
        return Err("LOCALAPPDATA must be absolute".into());
    }
    let package = compiled_package()?;
    let destination = local.join("Komaphone").join(package.profile);
    let result = (|| {
        let deep_link = parse_launch_arg(std::env::args_os())?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let safe_gpu = match exe.file_name().and_then(|s| s.to_str()).map(str::to_ascii_lowercase).as_deref() {
            Some("start-komaphone.exe") => false,
            Some("start-komaphone-safe-gpu.exe") => true,
            _ => return Err("Unexpected launcher filename".into()),
        };
        let uri_launcher = preferred_uri_launcher(&exe);
        launch(exe.parent().ok_or("Missing launcher folder")?, &destination, safe_gpu, package, deep_link.as_deref(), Some(&uri_launcher))
    })();
    if let Err(error) = &result {
        let _ = append_event(&destination, serde_json::json!({"event":"error","message":error}));
        // Show the concrete diagnostic instead of a silent no-window failure.
        #[cfg(windows)]
        if let Some(windows) = std::env::var_os("SystemRoot") {
            let notepad = PathBuf::from(windows).join("System32/notepad.exe");
            if notepad.is_absolute() && destination.join("launcher-log.txt").is_file() {
                let _ = Command::new(notepad).arg(destination.join("launcher-log.txt")).spawn();
            }
        }
    }
    result
}
fn main() {
    if run().is_err() {
        std::process::exit(1);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests;
