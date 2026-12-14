//! Machine-enforceable Komaphone architectural guardrails (`cargo xtask komaphone-guard`).
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use std::fs;
use std::path::{Path, PathBuf};

const FORBIDDEN_PANIC_LINTS: [&str; 6] =
    ["clippy::unwrap_used", "clippy::expect_used", "clippy::panic", "clippy::unimplemented", "clippy::todo", "clippy::unreachable"];

const REQUIRED_ROOTS: [&str; 7] = [
    "crates/scene/src/lib.rs",
    "crates/party/src/lib.rs",
    "crates/sqlite/src/lib.rs",
    "crates/local-store/src/lib.rs",
    "crates/room-client/src/lib.rs",
    "apps/komaphone-service/src/lib.rs",
    "scripts/komaphone/k65-launcher/src/main.rs",
];

const KOMAPHONE_CRATE_SRCS: [&str; 7] = [
    "crates/scene/src",
    "crates/party/src",
    "crates/sqlite/src",
    "crates/local-store/src",
    "crates/room-client/src",
    "apps/komaphone-service/src",
    "scripts/komaphone/k65-launcher/src",
];

pub fn run(root: &Path) -> Result<(), String> {
    let mut violations = Vec::new();
    check_sqlite_ssot(root, &mut violations)?;
    check_kz1_codec_ssot(root, &mut violations)?;
    check_stale_storage_and_deploy(root, &mut violations)?;
    check_lf_line_endings(root, &mut violations)?;
    check_never_panic_and_unsafe(root, &mut violations)?;
    check_ui_env_var_hygiene(root, &mut violations)?;

    if violations.is_empty() {
        println!("OK: cargo xtask komaphone-guard passed all 6 checks.");
        Ok(())
    } else {
        println!("{} komaphone-guard violation(s):", violations.len());
        for v in &violations {
            println!("  - {v}");
        }
        Err(format!("{} komaphone-guard violation(s)", violations.len()))
    }
}

/// Check 1: SQLite SSoT — no direct `Connection::open` or raw `journal_mode` pragma outside `crates/sqlite/`.
fn check_sqlite_ssot(root: &Path, violations: &mut Vec<String>) -> Result<(), String> {
    for dir in ["crates/local-store/src", "crates/room-client/src", "apps/komaphone-service/src"] {
        let base = root.join(dir);
        if !base.exists() {
            continue;
        }
        for file in collect_rs_files(&base)? {
            let rel = rel_slash(root, &file);
            if is_test_or_bench_path(&rel) {
                continue;
            }
            let text = read_utf8(&file)?;
            for (line_no, code) in non_test_code_lines(&text) {
                if code.contains("Connection::open") || code.contains("pragma_update(None, \"journal_mode\"") {
                    violations.push(format!("[1:sqlite-ssot] {rel}:{line_no}: direct SQLite open/pragma outside crates/sqlite/"));
                }
            }
        }
    }
    Ok(())
}

/// Check 2: `KZ1\0` event codec SSoT — no duplicate codec outside `crates/scene/src/shared/event_codec.rs`.
fn check_kz1_codec_ssot(root: &Path, violations: &mut Vec<String>) -> Result<(), String> {
    for top in ["crates", "apps", "scripts/komaphone"] {
        let base = root.join(top);
        if !base.exists() {
            continue;
        }
        for file in collect_rs_files(&base)? {
            let rel = rel_slash(root, &file);
            if rel == "crates/scene/src/shared/event_codec.rs" || is_test_or_bench_path(&rel) {
                continue;
            }
            let text = read_utf8(&file)?;
            for (line_no, code) in non_test_code_lines(&text) {
                if code.contains("b\"KZ1\\0\"") || code.contains("const EVENT_ZLIB_MAGIC") || code.contains("static EVENT_ZLIB_MAGIC") {
                    violations
                        .push(format!("[2:kz1-codec-ssot] {rel}:{line_no}: duplicate KZ1\\0 codec definition outside crates/scene/src/shared/event_codec.rs"));
                }
            }
        }
    }
    Ok(())
}

/// Check 3: No `storage_v*.rs` in `room-client`/`komaphone-service`, and no `scripts/komaphone/k6-deploy/`.
fn check_stale_storage_and_deploy(root: &Path, violations: &mut Vec<String>) -> Result<(), String> {
    for dir in ["crates/room-client", "apps/komaphone-service"] {
        let base = root.join(dir);
        if !base.exists() {
            continue;
        }
        for file in collect_rs_files(&base)? {
            let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with("storage_v") && name.ends_with(".rs") {
                violations.push(format!("[3:stale-storage] {}: version-named storage module must be storage.rs", rel_slash(root, &file)));
            }
        }
    }

    let k6_deploy = root.join("scripts/komaphone/k6-deploy");
    if k6_deploy.exists() {
        violations.push("[3:duplicate-deploy] scripts/komaphone/k6-deploy/ must remain retired; k65-deploy/ is the sole deploy directory".into());
    }
    Ok(())
}

/// Check 4: Exact LF-only (`!\r\n`) on pinned launcher lockfiles/notices and Linux deploy/smoke scripts.
fn check_lf_line_endings(root: &Path, violations: &mut Vec<String>) -> Result<(), String> {
    let exact_files = [
        "scripts/komaphone/k65-launcher/Cargo.lock",
        "scripts/komaphone/k65-launcher/THIRD-PARTY-NOTICES.txt",
        "scripts/komaphone/k4-launcher/Cargo.lock",
        "scripts/komaphone/k65-deploy/Caddyfile",
    ];
    for rel in exact_files {
        let path = root.join(rel);
        if !path.is_file() {
            violations.push(format!("[4:lf-pin] missing pinned file: {rel}"));
            continue;
        }
        assert_no_crlf(root, &path, violations)?;
    }

    for (dir, exts) in [("scripts/komaphone/k65-deploy", &["sh", "py", "Caddyfile"][..]), ("scripts/komaphone/k6-smoke", &["sh", "py"][..])] {
        let base = root.join(dir);
        if !base.exists() {
            continue;
        }
        let entries = fs::read_dir(&base).map_err(|e| format!("read_dir {}: {e}", base.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let matches = exts.iter().any(|ext| name.ends_with(&format!(".{ext}")));
            if matches {
                assert_no_crlf(root, &path, violations)?;
            }
        }
    }
    Ok(())
}

fn assert_no_crlf(root: &Path, path: &Path, violations: &mut Vec<String>) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    if bytes.windows(2).any(|w| w == b"\r\n") {
        violations.push(format!("[4:lf-pin] {}: contains CRLF (\\r\\n) bytes", rel_slash(root, path)));
    }
    Ok(())
}

/// Check 5: Required `#![forbid(unsafe_code)]` + `#![deny(...)]` at Komaphone crate roots, and no
/// `#[allow(clippy::...)]` panic bypasses in non-test Komaphone code.
fn check_never_panic_and_unsafe(root: &Path, violations: &mut Vec<String>) -> Result<(), String> {
    for rel in REQUIRED_ROOTS {
        let path = root.join(rel);
        if !path.is_file() {
            violations.push(format!("[5:crate-root] missing Komaphone root: {rel}"));
            continue;
        }
        let text = read_utf8(&path)?;
        let header: String = non_test_code_lines(&text).into_iter().map(|(_, c)| c).collect::<Vec<_>>().join("\n");
        let compact = strip_whitespace(&header);
        if !compact.contains("#![forbid(unsafe_code)]") {
            violations.push(format!("[5:crate-root] {rel}: missing #![forbid(unsafe_code)]"));
        }
        for lint in FORBIDDEN_PANIC_LINTS {
            if !has_crate_deny(&compact, lint) {
                violations.push(format!("[5:crate-root] {rel}: missing crate-level #![deny({lint})]"));
            }
        }
    }

    let mut targets = Vec::new();
    for dir in KOMAPHONE_CRATE_SRCS {
        let base = root.join(dir);
        if base.exists() {
            targets.extend(collect_rs_files(&base)?);
        }
    }
    for dir in ["crates/engine/src", "crates/ui-egui/src", "apps/photocraft/src"] {
        let base = root.join(dir);
        if !base.exists() {
            continue;
        }
        for file in collect_rs_files(&base)? {
            let rel = rel_slash(root, &file);
            if is_komaphone_shared_module(&rel) {
                targets.push(file);
            }
        }
    }

    for file in targets {
        let rel = rel_slash(root, &file);
        if is_test_or_bench_path(&rel) {
            continue;
        }
        let text = read_utf8(&file)?;
        for (line_no, lint) in find_forbidden_allows(&text) {
            violations.push(format!("[5:never-panic] {rel}:{line_no}: forbidden non-test #[allow({lint})]"));
        }
    }
    Ok(())
}

/// Check 6: No direct `KOMAPHONE_DATA_DIR` lookup in non-test `crates/ui-egui/src/`.
fn check_ui_env_var_hygiene(root: &Path, violations: &mut Vec<String>) -> Result<(), String> {
    let base = root.join("crates/ui-egui/src");
    if !base.exists() {
        return Ok(());
    }
    for file in collect_rs_files(&base)? {
        let rel = rel_slash(root, &file);
        if is_test_or_bench_path(&rel) {
            continue;
        }
        let text = read_utf8(&file)?;
        for (line_no, code) in non_test_code_lines(&text) {
            if code.contains("KOMAPHONE_DATA_DIR") {
                violations.push(format!("[6:env-hygiene] {rel}:{line_no}: direct KOMAPHONE_DATA_DIR reference in ui-egui"));
            }
        }
    }
    Ok(())
}

fn collect_rs_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    collect_rs_recursive(dir, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_rs_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
        let path = entry.path();
        if path.is_dir() {
            collect_rs_recursive(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn rel_slash(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

fn read_utf8(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))
}

fn is_test_or_bench_path(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.iter().any(|p| matches!(*p, "tests" | "benches")) {
        return true;
    }
    let Some(name) = parts.last().copied() else {
        return false;
    };
    name == "tests.rs"
        || name == "test.rs"
        || name.ends_with("_tests.rs")
        || name.ends_with("_test.rs")
        || name.starts_with("test_")
        || name.contains("bench")
        || name == "qol009_evidence.rs"
}

fn is_komaphone_shared_module(rel: &str) -> bool {
    if let Some(rest) = rel.strip_prefix("crates/engine/src/") {
        return rest.starts_with("canvases")
            || rest.starts_with("worlds")
            || rest.starts_with("world_")
            || rest.starts_with("rooms")
            || rest.starts_with("gallery")
            || rest.starts_with("local_projects")
            || rest.starts_with("local_replay")
            || rest.starts_with("cmd/komaphone_")
            || rest == "cmd/updates_cmds.rs"
            || rest == "account_cmds.rs"
            || rest == "canvas_link_cmds.rs";
    }
    if let Some(rest) = rel.strip_prefix("crates/ui-egui/src/") {
        return rest.starts_with("komaphone_")
            || rest == "updates_ui.rs"
            || rest.starts_with("world_probe")
            || rest.starts_with("dialogs/discard_ui/canvas_close")
            || rest.starts_with("dialogs/discard_ui/world_close");
    }
    if let Some(rest) = rel.strip_prefix("apps/photocraft/src/") {
        return rest == "komaphone_launch.rs"
            || rest == "komaphone_env.rs"
            || rest == "launch_args.rs"
            || rest.starts_with("single_instance")
            || rest == "updates.rs";
    }
    false
}

fn strip_whitespace(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn has_crate_deny(compact_header: &str, lint: &str) -> bool {
    let mut rest = compact_header;
    while let Some(idx) = rest.find("#![deny(") {
        let after = &rest[idx + "#![deny(".len()..];
        if let Some(end) = after.find(")]") {
            let inner = &after[..end];
            if inner.split(',').any(|item| item == lint) {
                return true;
            }
            rest = &after[end + 2..];
        } else {
            break;
        }
    }
    false
}

/// Return `(1-based line_no, code_without_comments)` for all lines outside `#[cfg(test)]` items/blocks.
fn non_test_code_lines(src: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut brace_depth: usize = 0;
    let mut block_comment_depth: usize = 0;
    let mut pending_cfg_test = false;
    let mut cfg_test_block_entry_depth: Option<usize> = None;

    for (idx, raw_line) in src.lines().enumerate() {
        let line_no = idx + 1;
        let (code, next_block_depth) = strip_comments_on_line(raw_line, block_comment_depth);
        block_comment_depth = next_block_depth;

        let trimmed = code.trim();
        let compact = strip_whitespace(trimmed);
        let starting_cfg_test = cfg_test_block_entry_depth.is_none() && is_cfg_test_attr(&compact);
        if starting_cfg_test {
            pending_cfg_test = true;
        }

        let skip_line = cfg_test_block_entry_depth.is_some() || pending_cfg_test;

        let (opens, closes, saw_semicolon_at_zero_brace_delta) = scan_delims_ignoring_literals(&code, brace_depth);
        let mut depth_after = brace_depth;
        if let Some(entry_depth) = cfg_test_block_entry_depth {
            depth_after = update_depth_tracking(brace_depth, opens, closes);
            if depth_after <= entry_depth && closes > 0 {
                cfg_test_block_entry_depth = None;
            }
        } else if pending_cfg_test {
            if opens > 0 {
                cfg_test_block_entry_depth = Some(brace_depth);
                pending_cfg_test = false;
                depth_after = update_depth_tracking(brace_depth, opens, closes);
                if depth_after <= brace_depth && closes > 0 {
                    cfg_test_block_entry_depth = None;
                }
            } else if saw_semicolon_at_zero_brace_delta && !is_attribute_only(&compact) {
                // e.g. `#[cfg(test)] #[allow(...)] mod tests;`
                pending_cfg_test = false;
            }
        } else {
            depth_after = update_depth_tracking(brace_depth, opens, closes);
        }
        brace_depth = depth_after;

        if !skip_line && !trimmed.is_empty() {
            out.push((line_no, code));
        }
    }
    out
}

fn is_cfg_test_attr(compact: &str) -> bool {
    let Some(rest) = compact.strip_prefix("#[cfg(") else {
        return false;
    };
    let Some((inner, _)) = split_balanced_parens(rest) else {
        return false;
    };
    if inner == "test" {
        return true;
    }
    if let Some(all_inner) = inner.strip_prefix("all(").and_then(|s| s.strip_suffix(')')) {
        return split_top_level_commas(all_inner).any(|item| item == "test");
    }
    false
}

fn split_balanced_parens(s: &str) -> Option<(&str, &str)> {
    let mut depth = 1usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&s[..idx], &s[idx + 1..]));
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(s: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut parts = Vec::new();
    for (idx, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts.into_iter()
}

fn is_attribute_only(compact: &str) -> bool {
    compact.is_empty() || (compact.starts_with("#[") && compact.ends_with(']'))
}

fn update_depth_tracking(mut depth: usize, opens: usize, closes: usize) -> usize {
    depth = depth.saturating_add(opens);
    depth.saturating_sub(closes)
}

/// Strip `//` and `/* ... */` comments on one line while preserving string/raw-string/char literals.
fn strip_comments_on_line(line: &str, mut block_comment_depth: usize) -> (String, usize) {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escape = false;

    while i < bytes.len() {
        if block_comment_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_comment_depth += 1;
                i += 2;
            } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                block_comment_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if in_string {
            let ch = line[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_comment_depth += 1;
            i += 2;
            continue;
        }

        let ch = line[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
        if ch == '"' {
            in_string = true;
        }
    }
    (out, block_comment_depth)
}

/// Count `{`, `}` and top-level `;` outside string/char literals on a comment-stripped line.
fn scan_delims_ignoring_literals(code: &str, base_depth: usize) -> (usize, usize, bool) {
    let bytes = code.as_bytes();
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut depth = base_depth;
    let mut saw_semi = false;
    let mut i = 0usize;
    let mut in_string = false;
    let mut in_char = false;
    let mut escape = false;

    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        if in_char {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'\'' {
                in_char = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            // Distinguish char literal `'x'` / `'\n'` from lifetime `'a` / `'static`:
            // lifetime starts with `'` followed by ident without closing `'` within 4 bytes.
            b'\'' => {
                let tail = &bytes[i..];
                if let Some(close_pos) = tail.iter().take(6).position(|&c| c == b'\'')
                    && close_pos > 0
                {
                    in_char = true;
                }
            }
            b'{' => {
                opens += 1;
                depth += 1;
            }
            b'}' => {
                closes += 1;
                depth = depth.saturating_sub(1);
            }
            b';' if depth == base_depth => saw_semi = true,
            _ => {}
        }
    }
    (opens, closes, saw_semi)
}

/// Detect `#[allow(...)]` (including multi-line attributes) containing any forbidden `clippy::*` panic lint
/// outside `#[cfg(test)]` blocks.
fn find_forbidden_allows(src: &str) -> Vec<(usize, &'static str)> {
    let lines = non_test_code_lines(src);
    let mut hits = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let (start_line, ref code) = lines[i];
        let trimmed = code.trim_start();
        if let Some(attr_start) = find_allow_attr_start(trimmed) {
            let mut buf = trimmed[attr_start..].to_owned();
            let mut j = i;
            while !buf.contains(']') && j + 1 < lines.len() {
                j += 1;
                buf.push(' ');
                buf.push_str(lines[j].1.trim());
            }
            let compact = strip_whitespace(&buf);
            for lint in FORBIDDEN_PANIC_LINTS {
                if compact.contains(lint) {
                    hits.push((start_line, lint));
                }
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
    hits
}

fn find_allow_attr_start(trimmed: &str) -> Option<usize> {
    for pat in ["#[allow(", "#![allow(", "#[ allow(", "#![ allow("] {
        if let Some(pos) = trimmed.find(pat) {
            return Some(pos);
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempTree {
        root: PathBuf,
    }

    impl TempTree {
        fn new() -> Self {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("komaphone-guard-test-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn write(&self, rel: &str, bytes: &[u8]) {
            let p = self.root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, bytes).unwrap();
        }

        fn write_valid_baseline(&self) {
            let root_header = "#![forbid(unsafe_code)]\n#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]\n";
            for rel in REQUIRED_ROOTS {
                self.write(rel, root_header.as_bytes());
            }
            self.write("crates/scene/src/shared/event_codec.rs", b"pub const EVENT_ZLIB_MAGIC: &[u8; 4] = b\"KZ1\\0\";\n");
            self.write("scripts/komaphone/k65-launcher/Cargo.lock", b"# lock\n");
            self.write("scripts/komaphone/k65-launcher/THIRD-PARTY-NOTICES.txt", b"notices\n");
            self.write("scripts/komaphone/k4-launcher/Cargo.lock", b"# lock\n");
            self.write("scripts/komaphone/k65-deploy/Caddyfile", b"komaphone.tedsoftware.org {}\n");
            self.write("scripts/komaphone/k65-deploy/deploy.sh", b"#!/usr/bin/env bash\n");
            self.write("scripts/komaphone/k65-deploy/probe.py", b"print('ok')\n");
            self.write("scripts/komaphone/k6-smoke/linux-smoke.py", b"print('ok')\n");
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn valid_baseline_passes_all_six_checks_and_ignores_cfg_test_and_comments() {
        let tree = TempTree::new();
        tree.write_valid_baseline();
        // Comments & inline #[cfg(test)] / #[cfg(all(test, ...))] blocks must not trigger false positives.
        tree.write(
            "crates/room-client/src/store.rs",
            b"// Connection::open\n#[cfg(test)]\nmod tests {\n    #[allow(clippy::unwrap_used)]\n    fn t() { let _ = Connection::open(\"x\").unwrap(); }\n}\n#[cfg(all(test, not(target_arch = \"wasm32\")))]\nmod native_tests {\n    #[allow(clippy::expect_used)]\n    fn t2() { let _ = Connection::open(\"y\").expect(\"ok\"); }\n}\n",
        );
        tree.write(
            "scripts/komaphone/k65-launcher/src/main.rs",
            b"#![forbid(unsafe_code)]\n#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]\n#[cfg(test)]\n#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]\nmod tests;\n",
        );
        tree.write("crates/ui-egui/src/services.rs", b"/// Docs mentioning <KOMAPHONE_DATA_DIR>/tile-cache\npub struct Services;\n");
        tree.write("crates/ui-egui/src/komaphone_world_gpu/cp6_bench.rs", b"#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]\n");
        run(&tree.root).unwrap();
    }

    #[test]
    fn rejects_direct_sqlite_open_in_non_test_code() {
        let tree = TempTree::new();
        tree.write_valid_baseline();
        tree.write("crates/local-store/src/native.rs", b"fn bad() { let _ = Connection::open(\"a\"); }\n");
        let err = run(&tree.root).unwrap_err();
        assert!(err.contains("violation"), "{err}");
        let mut v = Vec::new();
        check_sqlite_ssot(&tree.root, &mut v).unwrap();
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("[1:sqlite-ssot]"));
    }

    #[test]
    fn rejects_duplicate_kz1_codec_outside_scene() {
        let tree = TempTree::new();
        tree.write_valid_baseline();
        tree.write("apps/komaphone-service/src/worlds/storage.rs", b"const M: &[u8; 4] = b\"KZ1\\0\";\n");
        let mut v = Vec::new();
        check_kz1_codec_ssot(&tree.root, &mut v).unwrap();
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("[2:kz1-codec-ssot]"));
    }

    #[test]
    fn rejects_stale_storage_version_and_k6_deploy_dir() {
        let tree = TempTree::new();
        tree.write_valid_baseline();
        tree.write("crates/room-client/src/world_queue/storage_v4.rs", b"");
        tree.write("scripts/komaphone/k6-deploy/Caddyfile", b"stale");
        let mut v = Vec::new();
        check_stale_storage_and_deploy(&tree.root, &mut v).unwrap();
        assert_eq!(v.len(), 2);
        assert!(v.iter().any(|m| m.contains("[3:stale-storage]")));
        assert!(v.iter().any(|m| m.contains("[3:duplicate-deploy]")));
    }

    #[test]
    fn rejects_crlf_on_pinned_files() {
        let tree = TempTree::new();
        tree.write_valid_baseline();
        tree.write("scripts/komaphone/k65-deploy/activate.sh", b"#!/bin/sh\r\necho hi\r\n");
        tree.write("scripts/komaphone/k65-launcher/THIRD-PARTY-NOTICES.txt", b"line1\r\n");
        let mut v = Vec::new();
        check_lf_line_endings(&tree.root, &mut v).unwrap();
        assert_eq!(v.len(), 2);
        assert!(v.iter().all(|m| m.contains("[4:lf-pin]")));
    }

    #[test]
    fn rejects_missing_forbid_unsafe_or_non_test_allow_unwrap() {
        let tree = TempTree::new();
        tree.write_valid_baseline();
        tree.write("crates/party/src/lib.rs", b"#![deny(clippy::unwrap_used)]\n");
        tree.write("crates/ui-egui/src/komaphone_time.rs", b"fn f() {\n    #[allow(clippy::expect_used)]\n    let _ = 1;\n}\n");
        let mut v = Vec::new();
        check_never_panic_and_unsafe(&tree.root, &mut v).unwrap();
        assert!(v.iter().any(|m| m.contains("[5:crate-root]") && m.contains("crates/party/src/lib.rs")));
        assert!(v.iter().any(|m| m.contains("[5:never-panic]") && m.contains("komaphone_time.rs:2")));
        assert!(is_cfg_test_attr("#[cfg(test)]"));
        assert!(is_cfg_test_attr("#[cfg(all(test,windows))]"));
        assert!(is_cfg_test_attr("#[cfg(all(not(target_arch=\"wasm32\"),test))]"));
        assert!(!is_cfg_test_attr("#[cfg(not(test))]"));
        assert!(!is_cfg_test_attr("#[cfg(all(not(test),windows))]"));
    }

    #[test]
    fn rejects_direct_komaphone_data_dir_in_ui_egui() {
        let tree = TempTree::new();
        tree.write_valid_baseline();
        tree.write("crates/ui-egui/src/komaphone_world/render.rs", b"fn f() { let _ = std::env::var_os(\"KOMAPHONE_DATA_DIR\"); }\n");
        let mut v = Vec::new();
        check_ui_env_var_hygiene(&tree.root, &mut v).unwrap();
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("[6:env-hygiene]"));
    }
}
