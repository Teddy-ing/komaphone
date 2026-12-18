//! Local username + password accounts and admin-issued password resets.
//!
//! Coexists with Google OAuth/OIDC through the shared `identity_accounts` table
//! using dedicated issuer [`LOCAL_ISSUER`] and a stable opaque random `subject`,
//! so future username changes never break ownership or merge profiles.
//! Registration strictly requires redeeming a valid, unexpired, single-use
//! `hosted_admissions` token (no open sign-ups).
use super::{AuthContext, IssuedSession, SESSION_LIFETIME_MS, denied, hosted, issue_device_session, secret, sql_time};
use crate::store::read_u64;
use crate::{Error, Result, Store};
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::{Algorithm, Argon2, Params, Version};
use photocraft_party::contracts::{MAX_NAME_BYTES, validate_label};
use photocraft_party::{DeviceId, Error as DomainError, ParticipantId};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::path::Path;
use std::sync::OnceLock;
use zeroize::Zeroize;

pub const LOCAL_ISSUER: &str = "urn:komaphone:local";
pub const LOCAL_SCHEMA_VERSION: u32 = 9;
pub const USERNAME_MIN: usize = 3;
pub const USERNAME_MAX: usize = 32;
pub const PASSWORD_MIN: usize = 12;
pub const PASSWORD_MAX: usize = 256;
pub const MAX_PASSWORD_RESET_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_PASSWORD_RESETS: u64 = 256;
const MAX_PROFILES: u64 = 4096;

/// Bound concurrent Argon2id hashes (~19 MiB each) so a burst cannot OOM a small VM.
pub const MAX_CONCURRENT_PASSWORD_HASHES: usize = 4;

// OWASP minimum Argon2id v19 parameters (matching `argon2::Params::DEFAULT`).
const ARGON2_M_COST_KIB: u32 = 19 * 1024;
const ARGON2_T_COST: u32 = 2;
const ARGON2_P_COST: u32 = 1;
const ARGON2_OUTPUT_LEN: usize = 32;
const ARGON2_SALT_LEN: usize = 16;

// Upper verification bounds protect against a corrupted DB row requesting huge memory/CPU.
const MAX_VERIFY_M_COST_KIB: u32 = 64 * 1024;
const MAX_VERIFY_T_COST: u32 = 10;
const MAX_VERIFY_P_COST: u32 = 4;
const MIN_PHC_LEN: usize = 32;
const MAX_PHC_LEN: usize = 512;

const MAX_TRACKED_KEYS: usize = 4096;
const MAX_IP_ATTEMPTS_PER_MINUTE: u32 = 30;
const USERNAME_BACKOFF_THRESHOLD: u32 = 5;
const IP_BACKOFF_THRESHOLD: u32 = 10;
const BASE_BACKOFF_MS: u64 = 1_000;
const MAX_BACKOFF_MS: u64 = 15 * 60 * 1000;
const FAILURE_STALE_MS: u64 = 15 * 60 * 1000;

const TABLES: &str = "
CREATE TABLE local_credentials(
    profile TEXT PRIMARY KEY REFERENCES identity_profiles(profile) ON DELETE CASCADE,
    username TEXT NOT NULL UNIQUE,
    username_display TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    created_ms INTEGER NOT NULL CHECK(created_ms >= 0),
    updated_ms INTEGER NOT NULL CHECK(updated_ms >= 0),
    CHECK(length(CAST(username AS BLOB)) BETWEEN 3 AND 32),
    CHECK(username = lower(username)),
    CHECK(username NOT GLOB '*[^a-z0-9._-]*'),
    CHECK(length(CAST(username_display AS BLOB)) BETWEEN 3 AND 32),
    CHECK(lower(username_display) = username),
    CHECK(length(CAST(password_hash AS BLOB)) BETWEEN 32 AND 512),
    CHECK(password_hash LIKE '$argon2id$%')
);
CREATE TABLE local_password_resets(
    verifier TEXT PRIMARY KEY,
    profile TEXT NOT NULL REFERENCES local_credentials(profile) ON DELETE CASCADE,
    expires_ms INTEGER NOT NULL CHECK(expires_ms > 0),
    revoked INTEGER NOT NULL DEFAULT 0 CHECK(revoked IN (0, 1)),
    used_ms INTEGER CHECK(used_ms IS NULL OR used_ms >= 0),
    created_ms INTEGER NOT NULL CHECK(created_ms >= 0),
    CHECK(length(CAST(verifier AS BLOB)) = 64),
    CHECK(verifier NOT GLOB '*[^0-9a-f]*')
);
CREATE INDEX local_password_resets_profile ON local_password_resets(profile);
CREATE INDEX local_password_resets_expires ON local_password_resets(expires_ms);
";

/// Validated ASCII username with canonical lowercase key and trimmed display casing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedUsername {
    pub canonical: String,
    pub display: String,
}

/// Verified Argon2id PHC string; zeroized on drop and redacted from `Debug`.
pub struct HashedPassword(String);

impl HashedPassword {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for HashedPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HashedPassword(<redacted>)")
    }
}

impl Drop for HashedPassword {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Administrator-issued one-time password reset token.
/// Redacted in `Debug` and zeroized on drop (`HIC-09`).
pub struct PasswordResetToken {
    pub profile: ParticipantId,
    pub username: String,
    token: String,
    pub expires_at_ms: u64,
}

impl PasswordResetToken {
    pub fn token(&self) -> &str {
        &self.token
    }
}

impl fmt::Debug for PasswordResetToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasswordResetToken")
            .field("profile", &self.profile)
            .field("username", &self.username)
            .field("token", &"<redacted>")
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

impl Drop for PasswordResetToken {
    fn drop(&mut self) {
        self.token.zeroize();
    }
}

/// Internal lookup result passed from the SQLite worker to the blocking Argon2id task.
pub(crate) struct LoginLookup {
    pub(crate) profile: ParticipantId,
    password_hash: String,
    pub(crate) revoked: bool,
}

impl LoginLookup {
    pub(crate) fn password_hash(&self) -> &str {
        &self.password_hash
    }
}

impl fmt::Debug for LoginLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginLookup").field("profile", &self.profile).field("password_hash", &"<redacted>").field("revoked", &self.revoked).finish()
    }
}

impl Drop for LoginLookup {
    fn drop(&mut self) {
        self.password_hash.zeroize();
    }
}

/// Trim and validate a local username (`3..=32` ASCII `[A-Za-z0-9._-]`,
/// starting and ending with an ASCII letter or digit, no consecutive `..`).
pub fn normalize_username(raw: &str) -> Result<NormalizedUsername> {
    let trimmed = raw.trim();
    if !(USERNAME_MIN..=USERNAME_MAX).contains(&trimmed.len()) {
        return Err(Error::Invalid("username must be 3 to 32 ASCII characters"));
    }
    let bytes = trimmed.as_bytes();
    if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        return Err(Error::Invalid("username may use only ASCII letters, digits, '.', '_' and '-'"));
    }
    let first_ok = bytes.first().is_some_and(u8::is_ascii_alphanumeric);
    let last_ok = bytes.last().is_some_and(u8::is_ascii_alphanumeric);
    if !first_ok || !last_ok || trimmed.contains("..") {
        return Err(Error::Invalid("username must start and end with a letter or digit without consecutive dots"));
    }
    Ok(NormalizedUsername { canonical: trimmed.to_ascii_lowercase(), display: trimmed.to_owned() })
}

/// Validate a plaintext password length (`12..=256` UTF-8 bytes) and forbid control characters.
/// Passwords are never trimmed so intentional spaces remain intact.
pub fn validate_password(password: &str) -> Result<()> {
    if !(PASSWORD_MIN..=PASSWORD_MAX).contains(&password.len()) {
        return Err(Error::Invalid("password must be 12 to 256 bytes"));
    }
    if password.chars().any(char::is_control) {
        return Err(Error::Invalid("password must not contain control characters"));
    }
    Ok(())
}

fn argon2_instance() -> Result<Argon2<'static>> {
    let params = Params::new(ARGON2_M_COST_KIB, ARGON2_T_COST, ARGON2_P_COST, Some(ARGON2_OUTPUT_LEN)).map_err(|_| Error::Storage)?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

/// Hash a validated password using Argon2id v19 (`m=19456, t=2, p=1`) with a fresh 16-byte random salt.
/// Call on `tokio::task::spawn_blocking` from async handlers.
pub fn hash_password(password: &str) -> Result<HashedPassword> {
    validate_password(password)?;
    let mut salt = [0u8; ARGON2_SALT_LEN];
    getrandom::fill(&mut salt).map_err(|_| Error::Storage)?;
    if salt.iter().all(|b| *b == 0) {
        salt.zeroize();
        return Err(Error::Storage);
    }
    let hashed = argon2_instance()?.hash_password_with_salt(password.as_bytes(), &salt).map_err(|_| Error::Storage)?.to_string();
    salt.zeroize();
    if !(MIN_PHC_LEN..=MAX_PHC_LEN).contains(&hashed.len()) || !hashed.starts_with("$argon2id$") {
        return Err(Error::Storage);
    }
    Ok(HashedPassword(hashed))
}

/// Verify a candidate password against a stored Argon2id v19 PHC hash in constant time.
/// Rejects downgraded algorithms/versions and out-of-range cost parameters.
/// Call on `tokio::task::spawn_blocking` from async handlers.
pub fn verify_password(password: &str, stored_phc: &str) -> bool {
    if validate_password(password).is_err() || !(MIN_PHC_LEN..=MAX_PHC_LEN).contains(&stored_phc.len()) {
        return false;
    }
    let Ok(parsed) = PasswordHash::new(stored_phc) else {
        return false;
    };
    if parsed.algorithm.as_str() != Algorithm::Argon2id.as_str() || parsed.version != Some(u32::from(Version::V0x13)) {
        return false;
    }
    if !parsed.salt.as_ref().is_some_and(|s| s.len() >= ARGON2_SALT_LEN) || !parsed.hash.as_ref().is_some_and(|h| h.len() >= 16) {
        return false;
    }
    let Ok(params) = Params::try_from(&parsed) else {
        return false;
    };
    if params.m_cost() < ARGON2_M_COST_KIB
        || params.m_cost() > MAX_VERIFY_M_COST_KIB
        || params.t_cost() < ARGON2_T_COST
        || params.t_cost() > MAX_VERIFY_T_COST
        || params.p_cost() == 0
        || params.p_cost() > MAX_VERIFY_P_COST
    {
        return false;
    }
    Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok()
}

/// Lazily generated dummy Argon2id hash with identical production parameters so unknown
/// usernames incur the same verification work and timing as existing accounts.
pub(crate) fn dummy_password_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        let mut seed = [0u8; 24];
        let _ = getrandom::fill(&mut seed);
        let mut placeholder: String = seed.iter().map(|b| format!("{b:02x}")).collect();
        seed.zeroize();
        let computed = hash_password(&placeholder).map(|h| {
            let s = h.0.clone();
            drop(h);
            s
        });
        placeholder.zeroize();
        // Fallback literal is an unreachable pre-formatted placeholder with matching parameters
        // only used if OS CSPRNG fails on first call.
        computed.unwrap_or_else(|_| "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into())
    })
}

/// Warm up the dummy hash off the async reactor during hosted service startup so the
/// very first unknown-username attempt has no extra initialization latency.
pub(crate) fn warm_dummy_hash() {
    let _ = dummy_password_hash();
}

#[derive(Clone, Copy, Debug)]
struct FailureState {
    failures: u32,
    last_ms: u64,
    blocked_until_ms: u64,
}

/// Bounded in-memory attempt counter and exponential failure backoff for local auth.
/// Username buckets are keyed strictly by SHA-256 digest of the canonical username (`HIC-09`).
#[derive(Default)]
pub struct LocalAuthRates {
    ip_minute: BTreeMap<IpAddr, (u64, u32)>,
    ip_failures: BTreeMap<IpAddr, FailureState>,
    user_failures: BTreeMap<String, FailureState>,
}

impl fmt::Debug for LocalAuthRates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalAuthRates")
            .field("ip_minute_len", &self.ip_minute.len())
            .field("ip_failures_len", &self.ip_failures.len())
            .field("user_failures_len", &self.user_failures.len())
            .finish()
    }
}

impl LocalAuthRates {
    /// Returns `true` when the request may proceed; records the per-IP per-minute attempt.
    pub fn check_and_record_attempt(&mut self, ip: IpAddr, canonical_username: Option<&str>, now_ms: u64) -> bool {
        let minute = now_ms / 60_000;
        self.ip_minute.retain(|_, (m, _)| *m == minute);
        prune_failures(&mut self.ip_failures, now_ms);
        prune_failures(&mut self.user_failures, now_ms);

        if self.ip_failures.get(&ip).is_some_and(|s| now_ms < s.blocked_until_ms) {
            return false;
        }
        if let Some(username) = canonical_username {
            let key = crate::store::digest(username.as_bytes());
            if self.user_failures.get(&key).is_some_and(|s| now_ms < s.blocked_until_ms) {
                return false;
            }
        }
        if !self.ip_minute.contains_key(&ip)
            && self.ip_minute.len() >= MAX_TRACKED_KEYS
            && let Some(evict) = self.ip_minute.keys().next().copied()
        {
            self.ip_minute.remove(&evict);
        }
        let entry = self.ip_minute.entry(ip).or_insert((minute, 0));
        if entry.1 >= MAX_IP_ATTEMPTS_PER_MINUTE {
            return false;
        }
        entry.1 = entry.1.saturating_add(1);
        true
    }

    pub fn record_failure(&mut self, ip: IpAddr, canonical_username: Option<&str>, now_ms: u64) {
        record_failure_entry(&mut self.ip_failures, ip, now_ms, IP_BACKOFF_THRESHOLD);
        if let Some(username) = canonical_username {
            let key = crate::store::digest(username.as_bytes());
            record_failure_entry(&mut self.user_failures, key, now_ms, USERNAME_BACKOFF_THRESHOLD);
        }
    }

    pub fn clear_username_failures(&mut self, canonical_username: &str) {
        let key = crate::store::digest(canonical_username.as_bytes());
        self.user_failures.remove(&key);
    }

    #[cfg(test)]
    pub(crate) fn tracked_counts(&self) -> (usize, usize, usize) {
        (self.ip_minute.len(), self.ip_failures.len(), self.user_failures.len())
    }
}

fn prune_failures<K: Ord>(map: &mut BTreeMap<K, FailureState>, now_ms: u64) {
    map.retain(|_, state| now_ms < state.blocked_until_ms || now_ms.saturating_sub(state.last_ms) < FAILURE_STALE_MS);
}

fn record_failure_entry<K: Ord + Clone>(map: &mut BTreeMap<K, FailureState>, key: K, now_ms: u64, threshold: u32) {
    prune_failures(map, now_ms);
    if !map.contains_key(&key)
        && map.len() >= MAX_TRACKED_KEYS
        && let Some(oldest) = map.iter().min_by_key(|(_, s)| s.last_ms).map(|(k, _)| k.clone())
    {
        map.remove(&oldest);
    }
    let state = map.entry(key).or_insert(FailureState { failures: 0, last_ms: now_ms, blocked_until_ms: 0 });
    state.failures = state.failures.saturating_add(1);
    state.last_ms = now_ms;
    if state.failures >= threshold {
        let shift = state.failures.saturating_sub(threshold).min(16);
        let delay = BASE_BACKOFF_MS.saturating_mul(1u64 << shift).min(MAX_BACKOFF_MS);
        state.blocked_until_ms = now_ms.saturating_add(delay);
    }
}

fn local_table_count(db: &Connection) -> Result<u32> {
    let count: u32 =
        db.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('local_credentials','local_password_resets')", [], |r| r.get(0))?;
    Ok(count)
}

/// Initialize or migrate SQLite schema `8 -> 9` for local password accounts.
/// Existing databases always receive a verified `.before-schema9-<UTC>.sqlite3`
/// snapshot before DDL runs inside a single transaction (`HIC-05`).
pub(crate) fn initialize(db: &mut Connection, path: &Path, was_fresh: bool) -> Result<()> {
    let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version >= LOCAL_SCHEMA_VERSION {
        return verify(db);
    }
    if version != 8 || local_table_count(db)? != 0 {
        return Err(Error::Schema);
    }
    if !was_fresh {
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
        let file_name = path.file_name().ok_or(Error::Invalid("local auth migration database path"))?;
        let mut name = file_name.to_os_string();
        name.push(format!(".before-schema9-{stamp}.sqlite3"));
        let mut backup_path = path.with_file_name(&name);
        if backup_path.try_exists()? {
            let mut random = [0u8; 4];
            getrandom::fill(&mut random).map_err(|_| Error::Storage)?;
            let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
            let mut alt = file_name.to_os_string();
            alt.push(format!(".before-schema9-{stamp}-{suffix}.sqlite3"));
            backup_path = path.with_file_name(alt);
        }
        crate::backup::copy(db, &backup_path)?;
    }
    let tx = db.transaction()?;
    tx.execute_batch(TABLES)?;
    tx.pragma_update(None, "user_version", LOCAL_SCHEMA_VERSION)?;
    verify(&tx)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn verify(db: &Connection) -> Result<()> {
    let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let tables = local_table_count(db)?;
    if version < LOCAL_SCHEMA_VERSION {
        return if tables == 0 { Ok(()) } else { Err(Error::Schema) };
    }
    if tables != 2 {
        return Err(Error::Schema);
    }
    let invalid_creds: u64 = db.query_row(
        "SELECT count(*) FROM local_credentials lc \
         LEFT JOIN identity_profiles ip ON ip.profile = lc.profile \
         LEFT JOIN identity_accounts ia ON ia.profile = lc.profile AND ia.issuer = ?1 \
         WHERE ip.profile IS NULL OR ia.profile IS NULL \
            OR typeof(lc.username) != 'text' \
            OR length(CAST(lc.username AS BLOB)) NOT BETWEEN 3 AND 32 \
            OR lc.username != lower(lc.username) \
            OR lc.username GLOB '*[^a-z0-9._-]*' \
            OR substr(lc.username, 1, 1) NOT GLOB '[a-z0-9]' \
            OR substr(lc.username, length(lc.username), 1) NOT GLOB '[a-z0-9]' \
            OR instr(lc.username, '..') > 0 \
            OR typeof(lc.username_display) != 'text' \
            OR lower(lc.username_display) != lc.username \
            OR typeof(lc.password_hash) != 'text' \
            OR length(CAST(lc.password_hash AS BLOB)) NOT BETWEEN 32 AND 512 \
            OR lc.password_hash NOT LIKE '$argon2id$%' \
            OR typeof(lc.created_ms) != 'integer' OR lc.created_ms < 0 \
            OR typeof(lc.updated_ms) != 'integer' OR lc.updated_ms < 0",
        [LOCAL_ISSUER],
        |r| read_u64(r, 0),
    )?;
    let invalid_resets: u64 = db.query_row(
        "SELECT count(*) FROM local_password_resets r \
         LEFT JOIN local_credentials lc ON lc.profile = r.profile \
         WHERE lc.profile IS NULL \
            OR typeof(r.verifier) != 'text' \
            OR length(CAST(r.verifier AS BLOB)) != 64 \
            OR r.verifier GLOB '*[^0-9a-f]*' \
            OR typeof(r.expires_ms) != 'integer' OR r.expires_ms <= 0 \
            OR r.revoked NOT IN (0, 1) \
            OR (r.used_ms IS NOT NULL AND (typeof(r.used_ms) != 'integer' OR r.used_ms < 0)) \
            OR typeof(r.created_ms) != 'integer' OR r.created_ms < 0",
        [],
        |r| read_u64(r, 0),
    )?;
    let fk_broken: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)", [], |r| r.get(0))?;
    if invalid_creds != 0 || invalid_resets != 0 || fk_broken {
        return Err(Error::Storage);
    }
    Ok(())
}

pub(crate) fn revoke_pending_resets(tx: &Transaction<'_>, profile: &str) -> Result<()> {
    tx.execute("UPDATE local_password_resets SET revoked = 1 WHERE profile = ?1 AND used_ms IS NULL", [profile])?;
    Ok(())
}

pub(crate) fn revoke_all_pending_resets(tx: &Transaction<'_>) -> Result<()> {
    tx.execute("UPDATE local_password_resets SET revoked = 1 WHERE used_ms IS NULL", [])?;
    Ok(())
}

fn check_admission_available(db: &Connection, admission: &str, now: i64) -> Result<()> {
    photocraft_party::protocol::validate_secret(admission).map_err(|_| denied())?;
    let verifier = crate::store::digest(admission.as_bytes());
    let available: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM hosted_admissions WHERE verifier = ?1 AND expires > ?2 AND revoked = 0 AND redeemed_profile IS NULL)",
        params![verifier, now],
        |r| r.get(0),
    )?;
    if !available {
        return Err(denied());
    }
    Ok(())
}

fn resolve_local_profile(tx: &Transaction<'_>, target: &str) -> Result<(ParticipantId, String)> {
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(Error::Invalid("local account not found"));
    }
    if let Ok(normalized) = normalize_username(trimmed)
        && let Some((profile, username)) = tx
            .query_row("SELECT profile, username FROM local_credentials WHERE username = ?1", [&normalized.canonical], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?
    {
        return Ok((ParticipantId::new(&profile)?, username));
    }
    if let Ok(pid) = ParticipantId::new(trimmed)
        && let Some(username) =
            tx.query_row("SELECT username FROM local_credentials WHERE profile = ?1", [pid.as_str()], |r| r.get::<_, String>(0)).optional()?
    {
        return Ok((pid, username));
    }
    Err(Error::Invalid("local account not found"))
}

impl Store {
    /// Fast read-only preflight before running Argon2id off the authority thread.
    /// Checks admission validity before username uniqueness to prevent unauthenticated enumeration.
    pub(crate) fn identity_local_register_preflight(
        &self,
        username: &str,
        device: DeviceId,
        device_proof: &str,
        admission: &str,
        label: &str,
        now_ms: u64,
    ) -> Result<NormalizedUsername> {
        let normalized = normalize_username(username)?;
        photocraft_party::protocol::validate_secret(device_proof).map_err(|_| Error::Invalid("device credential"))?;
        let now = sql_time(now_ms)?;
        validate_label(label, MAX_NAME_BYTES, false)?;
        check_admission_available(&self.db, admission, now)?;
        let taken: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM local_credentials WHERE username = ?1)", [&normalized.canonical], |r| r.get(0))?;
        if taken {
            return Err(DomainError::Conflict.into());
        }
        let device_used: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM identity_devices WHERE device = ?1)", [device.as_str()], |r| r.get(0))?;
        if device_used {
            return Err(denied());
        }
        let profiles: u64 = self.db.query_row("SELECT count(*) FROM identity_profiles", [], |r| read_u64(r, 0))?;
        if profiles >= MAX_PROFILES {
            return Err(DomainError::Limit("service admitted profiles").into());
        }
        Ok(normalized)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn identity_local_register_commit(
        &mut self,
        username: &NormalizedUsername,
        password_hash: &HashedPassword,
        device: DeviceId,
        device_proof: &str,
        admission: &str,
        label: &str,
        now_ms: u64,
    ) -> Result<IssuedSession> {
        photocraft_party::protocol::validate_secret(device_proof).map_err(|_| denied())?;
        let now = sql_time(now_ms)?;
        let expires_at_ms = now_ms.checked_add(SESSION_LIFETIME_MS).ok_or(Error::Invalid("identity clock range"))?;
        let token = secret()?;
        let opaque_subject = secret()?;
        let tx = self.db.transaction()?;
        check_admission_available(&tx, admission, now)?;
        let taken: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM local_credentials WHERE username = ?1)", [&username.canonical], |r| r.get(0))?;
        if taken {
            return Err(DomainError::Conflict.into());
        }
        let device_used: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM identity_devices WHERE device = ?1)", [device.as_str()], |r| r.get(0))?;
        if device_used {
            return Err(denied());
        }
        // Strictly pass `proof = None` so local registration can never bypass single-use admission.
        let profile = hosted::link_or_admit(&tx, device, None, Some(admission), label, now)?;
        tx.execute("INSERT INTO identity_accounts(issuer, subject, profile) VALUES(?1, ?2, ?3)", params![LOCAL_ISSUER, opaque_subject, profile.as_str()])?;
        tx.execute(
            "INSERT INTO local_credentials(profile, username, username_display, password_hash, created_ms, updated_ms) VALUES(?1, ?2, ?3, ?4, ?5, ?5)",
            params![profile.as_str(), &username.canonical, &username.display, password_hash.as_str(), now],
        )?;
        let device_credential = issue_device_session(&tx, profile, device, Some(device_proof), now, expires_at_ms, &token)?;
        tx.commit()?;
        Ok(IssuedSession::new(AuthContext { profile, device }, expires_at_ms, token, device_credential))
    }

    /// Synchronous helper for direct `Store` callers/tests.
    /// Production HTTP handlers split preflight -> `spawn_blocking` Argon2id -> commit.
    #[allow(clippy::too_many_arguments)]
    pub fn identity_local_register(
        &mut self,
        username: &str,
        password: &str,
        device: DeviceId,
        device_proof: &str,
        admission: &str,
        label: &str,
        now_ms: u64,
    ) -> Result<IssuedSession> {
        let normalized = self.identity_local_register_preflight(username, device, device_proof, admission, label, now_ms)?;
        let hashed = hash_password(password)?;
        self.identity_local_register_commit(&normalized, &hashed, device, device_proof, admission, label, now_ms)
    }

    pub(crate) fn identity_local_login_lookup(&self, canonical_username: &str) -> Result<Option<LoginLookup>> {
        let row: Option<(String, String, bool)> = self
            .db
            .query_row(
                "SELECT lc.profile, lc.password_hash, hp.revoked \
                 FROM local_credentials lc \
                 JOIN hosted_profiles hp ON hp.profile = lc.profile \
                 JOIN identity_accounts ia ON ia.profile = lc.profile AND ia.issuer = ?2 \
                 WHERE lc.username = ?1",
                params![canonical_username, LOCAL_ISSUER],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match row {
            Some((profile, password_hash, revoked)) => Ok(Some(LoginLookup { profile: ParticipantId::new(&profile)?, password_hash, revoked })),
            None => Ok(None),
        }
    }

    pub(crate) fn identity_local_login_commit(&mut self, profile: ParticipantId, device: DeviceId, device_proof: &str, now_ms: u64) -> Result<IssuedSession> {
        photocraft_party::protocol::validate_secret(device_proof).map_err(|_| denied())?;
        let now = sql_time(now_ms)?;
        let expires_at_ms = now_ms.checked_add(SESSION_LIFETIME_MS).ok_or(Error::Invalid("identity clock range"))?;
        let token = secret()?;
        let tx = self.db.transaction()?;
        hosted::check_admission(&tx, profile.as_str())?;
        let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM local_credentials WHERE profile = ?1)", [profile.as_str()], |r| r.get(0))?;
        if !exists {
            return Err(denied());
        }
        let device_credential = issue_device_session(&tx, profile, device, Some(device_proof), now, expires_at_ms, &token)?;
        tx.commit()?;
        Ok(IssuedSession::new(AuthContext { profile, device }, expires_at_ms, token, device_credential))
    }

    /// Synchronous helper for direct `Store` callers/tests (including dummy verify on unknown users).
    pub fn identity_local_login(&mut self, username: &str, password: &str, device: DeviceId, device_proof: &str, now_ms: u64) -> Result<IssuedSession> {
        let normalized = normalize_username(username)?;
        validate_password(password)?;
        photocraft_party::protocol::validate_secret(device_proof).map_err(|_| denied())?;
        let lookup = self.identity_local_login_lookup(&normalized.canonical)?;
        let (profile, matched) = match &lookup {
            Some(found) if !found.revoked => (Some(found.profile), verify_password(password, found.password_hash())),
            _ => {
                let _ = verify_password(password, dummy_password_hash());
                (None, false)
            }
        };
        drop(lookup);
        if !matched {
            return Err(denied());
        }
        let profile = profile.ok_or_else(denied)?;
        self.identity_local_login_commit(profile, device, device_proof, now_ms)
    }

    /// Administrator-only local method; never exposed as a public HTTP endpoint.
    /// Mints a short-lived, single-use, SHA-256-hashed password reset token for an
    /// existing local username or profile ID, revoking any prior unused reset tokens.
    pub fn identity_create_password_reset(&mut self, target: &str, lifetime_ms: u64, now_ms: u64) -> Result<PasswordResetToken> {
        if lifetime_ms == 0 || lifetime_ms > MAX_PASSWORD_RESET_LIFETIME_MS {
            return Err(Error::Invalid("password reset lifetime must be between 1 ms and 24 hours"));
        }
        let expires_at_ms = now_ms.checked_add(lifetime_ms).ok_or(Error::Invalid("password reset expiry"))?;
        let expires = sql_time(expires_at_ms)?;
        let now = sql_time(now_ms)?;
        let token = secret()?;
        let verifier = crate::store::digest(token.as_bytes());
        let tx = self.db.transaction()?;
        let (profile, username) = resolve_local_profile(&tx, target)?;
        hosted::check_admission(&tx, profile.as_str()).map_err(|_| Error::Invalid("profile is revoked; readmit it before resetting its password"))?;
        tx.execute("DELETE FROM local_password_resets WHERE expires_ms <= ?1 OR used_ms IS NOT NULL OR revoked = 1", [now])?;
        revoke_pending_resets(&tx, profile.as_str())?;
        let active: u64 = tx.query_row("SELECT count(*) FROM local_password_resets WHERE revoked = 0 AND used_ms IS NULL", [], |r| read_u64(r, 0))?;
        if active >= MAX_PASSWORD_RESETS {
            return Err(DomainError::Limit("active password resets").into());
        }
        tx.execute(
            "INSERT INTO local_password_resets(verifier, profile, expires_ms, revoked, used_ms, created_ms) VALUES(?1, ?2, ?3, 0, NULL, ?4)",
            params![verifier, profile.as_str(), expires, now],
        )?;
        tx.commit()?;
        Ok(PasswordResetToken { profile, username, token, expires_at_ms })
    }

    pub(crate) fn identity_local_reset_preflight(&self, canonical_username: &str, reset_token: &str, now_ms: u64) -> Result<ParticipantId> {
        photocraft_party::protocol::validate_secret(reset_token).map_err(|_| denied())?;
        let now = sql_time(now_ms)?;
        let verifier = crate::store::digest(reset_token.as_bytes());
        let profile: Option<String> = self
            .db
            .query_row(
                "SELECT r.profile \
                 FROM local_password_resets r \
                 JOIN local_credentials lc ON lc.profile = r.profile \
                 JOIN hosted_profiles hp ON hp.profile = r.profile \
                 WHERE r.verifier = ?1 AND lc.username = ?2 AND r.expires_ms > ?3 AND r.revoked = 0 AND r.used_ms IS NULL AND hp.revoked = 0",
                params![verifier, canonical_username, now],
                |r| r.get(0),
            )
            .optional()?;
        let profile = profile.ok_or_else(denied)?;
        Ok(ParticipantId::new(&profile)?)
    }

    pub(crate) fn identity_local_reset_commit(
        &mut self,
        canonical_username: &str,
        reset_token: &str,
        new_hash: &HashedPassword,
        now_ms: u64,
    ) -> Result<ParticipantId> {
        photocraft_party::protocol::validate_secret(reset_token).map_err(|_| denied())?;
        let now = sql_time(now_ms)?;
        let verifier = crate::store::digest(reset_token.as_bytes());
        let tx = self.db.transaction()?;
        let profile_str: String =
            tx.query_row("SELECT profile FROM local_credentials WHERE username = ?1", [canonical_username], |r| r.get(0)).optional()?.ok_or_else(denied)?;
        let profile = ParticipantId::new(&profile_str)?;
        hosted::check_admission(&tx, profile.as_str())?;
        let consumed = tx.execute(
            "UPDATE local_password_resets SET used_ms = ?1 WHERE verifier = ?2 AND profile = ?3 AND expires_ms > ?1 AND revoked = 0 AND used_ms IS NULL",
            params![now, verifier, profile.as_str()],
        )?;
        if consumed != 1 {
            return Err(denied());
        }
        revoke_pending_resets(&tx, profile.as_str())?;
        let updated = tx.execute(
            "UPDATE local_credentials SET password_hash = ?1, updated_ms = ?2 WHERE profile = ?3",
            params![new_hash.as_str(), now, profile.as_str()],
        )?;
        if updated != 1 {
            return Err(denied());
        }
        // Revoke every prior session for this profile while preserving durable devices,
        // queued drafts, art, rooms, and canvas memberships.
        tx.execute("UPDATE identity_sessions SET revoked = 1 WHERE device IN (SELECT device FROM identity_devices WHERE profile = ?1)", [profile.as_str()])?;
        tx.commit()?;
        if let Ok(owner) = photocraft_scene::OwnerId::new(profile.as_str()) {
            self.world_presence.remove_profile(owner);
            self.ws_hub.kick_profile_sessions(owner);
        }
        Ok(profile)
    }

    /// Synchronous helper for direct `Store` callers/tests.
    pub fn identity_local_reset_password(&mut self, username: &str, reset_token: &str, new_password: &str, now_ms: u64) -> Result<ParticipantId> {
        let normalized = normalize_username(username)?;
        validate_password(new_password)?;
        let _ = self.identity_local_reset_preflight(&normalized.canonical, reset_token, now_ms)?;
        let new_hash = hash_password(new_password)?;
        self.identity_local_reset_commit(&normalized.canonical, reset_token, &new_hash, now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn rate_limiter_enforces_backoff_clears_on_success_and_bounds_maps() {
        let mut rates = LocalAuthRates::default();
        let ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10));
        let user = "alice";
        for i in 0..USERNAME_BACKOFF_THRESHOLD {
            assert!(rates.check_and_record_attempt(ip, Some(user), 1_000 + u64::from(i)));
            rates.record_failure(ip, Some(user), 1_000 + u64::from(i));
        }
        // Immediately after threshold failure, backoff blocks the next attempt for 1s.
        let blocked_at = 1_000 + u64::from(USERNAME_BACKOFF_THRESHOLD - 1);
        assert!(!rates.check_and_record_attempt(ip, Some(user), blocked_at + 500));
        // After backoff expires, a retry is allowed; clearing removes the user bucket.
        assert!(rates.check_and_record_attempt(ip, Some(user), blocked_at + BASE_BACKOFF_MS));
        rates.clear_username_failures(user);
        assert_eq!(rates.tracked_counts().2, 0);

        // Stale entries are pruned once FAILURE_STALE_MS elapses.
        rates.record_failure(ip, Some("stale_user"), 20_000);
        assert_eq!(rates.tracked_counts().2, 1);
        assert!(rates.check_and_record_attempt(ip, Some("other"), 20_000 + FAILURE_STALE_MS + 1));
        assert_eq!(rates.tracked_counts().2, 0);

        // Bounded map size prevents OOM under distinct IPs and usernames.
        let base = 1_000_000;
        for i in 0..(MAX_TRACKED_KEYS as u32 + 50) {
            let synthetic_ip = IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + i));
            let uname = format!("user_{i}");
            let _ = rates.check_and_record_attempt(synthetic_ip, Some(&uname), base + u64::from(i % 100));
            rates.record_failure(synthetic_ip, Some(&uname), base + u64::from(i % 100));
        }
        let (ip_min, ip_fail, user_fail) = rates.tracked_counts();
        assert!(ip_min <= MAX_TRACKED_KEYS);
        assert!(ip_fail <= MAX_TRACKED_KEYS);
        assert!(user_fail <= MAX_TRACKED_KEYS);
    }

    #[test]
    fn internal_secret_types_redact_debug_and_reject_downgraded_hashes() {
        let pw = "correct-horse-battery-staple";
        let hashed = hash_password(pw).unwrap();
        let raw_hash = hashed.as_str().to_owned();
        assert!(raw_hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(!format!("{hashed:?}").contains(&raw_hash));
        assert!(!format!("{hashed:?}").contains(pw));
        let lookup = LoginLookup { profile: ParticipantId::new(&"1".repeat(32)).unwrap(), password_hash: raw_hash.clone(), revoked: false };
        assert!(!format!("{lookup:?}").contains(&raw_hash));
        assert!(verify_password(pw, &raw_hash));
        assert!(!verify_password("wrong-horse-battery-staple!!", &raw_hash));
        // Downgraded algorithm, version, weak m_cost, and excessive m_cost must fail closed.
        for bad in [
            raw_hash.replacen("$argon2id$", "$argon2i$", 1),
            raw_hash.replacen("$argon2id$", "$argon2d$", 1),
            raw_hash.replacen("$v=19$", "$v=16$", 1),
            raw_hash.replacen("m=19456", "m=1024", 1),
            raw_hash.replacen("m=19456", "m=524288", 1),
            raw_hash.replacen("t=2", "t=1", 1),
            "not-a-phc-string".into(),
        ] {
            assert!(!verify_password(pw, &bad), "downgraded hash accepted: {bad}");
        }
        // Dummy hash verifies cleanly as false without panicking.
        assert!(!verify_password(pw, dummy_password_hash()));
    }
}
