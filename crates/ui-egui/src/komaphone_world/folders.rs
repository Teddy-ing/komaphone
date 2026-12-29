//! Local per-account folder organization for Shared Canvases.
//!
//! Persisted inside `Preferences::komaphone_view["worldFolders"]` keyed by each account's
//! `OwnerId` so folders survive restarts without touching the remote sync service, wire protocol,
//! or SQLite schema, and without leaking folder names across accounts on the same machine.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};

use photocraft_engine::scene::{CanvasId, OwnerId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Maximum number of distinct accounts persisted in `worldFolders`.
pub const MAX_ACCOUNTS: usize = 32;
/// Maximum number of folders per account.
pub const MAX_FOLDERS_PER_ACCOUNT: usize = 256;
/// Maximum number of canvas-to-folder assignments persisted per account.
pub const MAX_ASSIGNMENTS_PER_ACCOUNT: usize = 65_536;
/// Maximum Unicode scalar length of a folder display name.
pub const MAX_FOLDER_NAME_CHARS: usize = 48;
/// Maximum ASCII byte length of an opaque local folder identifier.
pub const MAX_FOLDER_ID_CHARS: usize = 32;

/// One named local folder belonging to an account's Shared Canvases gallery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldFolder {
    pub id: String,
    pub name: String,
}

/// Per-account folder list and `CanvasId -> folder_id` membership map.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AccountWorldFolders {
    pub folders: Vec<WorldFolder>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub assignments: BTreeMap<String, String>,
}

/// Persisted per-account folder store (local-only, never synced to server or other accounts).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorldFoldersStore {
    accounts: BTreeMap<String, AccountWorldFolders>,
}

/// Precomputed single-pass `O(canvases)` folder membership snapshot for one Canvas Gallery frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderMembershipSummary {
    /// Per-folder canvas count, aligned by index with `WorldFoldersStore::folders_for(profile)`.
    pub counts: Vec<usize>,
    /// Up to 4 preview canvas IDs per folder (for 2×2 folder-card mosaics), aligned with `folders_for`.
    pub previews: Vec<Vec<CanvasId>>,
    /// Whether each folder contains the active canvas, aligned with `folders_for`.
    pub has_active: Vec<bool>,
    /// Item indices of canvases not assigned to any existing folder.
    pub unfiled_indices: Vec<usize>,
    /// Item indices belonging to the requested scoped folder, if any.
    pub scoped_indices: Vec<usize>,
}

/// Active browsing mode inside the Shared Canvases modal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FolderView {
    /// Root view: shows folder cards followed by unfiled canvases (or flat grid when zero folders exist).
    #[default]
    Browse,
    /// Flat view of all canvases across every folder, with subtle folder badges on filed cards.
    All,
    /// Scoped view inside a single named folder (`folder_id`).
    Folder(String),
}

/// Transient UI state for creating, browsing, renaming, and deleting Shared Canvas folders.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorldFolderUi {
    pub view: FolderView,
    pub creating: bool,
    pub create_input: String,
    pub create_focus_requested: bool,
    /// When creating a folder from a canvas card's move menu, auto-file this canvas on creation.
    pub create_and_assign: Option<CanvasId>,
    /// When creating a Local Folder from a Shared canvas card's `Copy to Local` menu, create under
    /// `local_account.profile` and immediately start copying `(source_canvas, source_name)` into it.
    pub create_local_for_copy: Option<(CanvasId, String)>,
    /// Inline folder rename draft `(folder_id, draft_name)`.
    pub renaming: Option<(String, String)>,
    pub rename_focus_requested: bool,
    /// Inline delete-folder confirmation `(folder_id, folder_name)`.
    pub pending_delete: Option<(String, String)>,
    /// Inline validation / error banner inside the folder UI.
    pub error: Option<String>,
    /// Auto-files a freshly created canvas into the active folder once `komaphone.world.create` confirms.
    pub pending_create_canvas_folder: Option<(OwnerId, CanvasId, String)>,
}

impl WorldFolderUi {
    /// Clears transient editing/modal sub-state when switching accounts.
    pub fn reset_for_account_switch(&mut self) {
        *self = Self::default();
    }

    /// Clears inline create/rename/delete drafts without forgetting the selected folder view.
    pub fn clear_inline_editors(&mut self) {
        self.creating = false;
        self.create_input.clear();
        self.create_focus_requested = false;
        self.create_and_assign = None;
        self.create_local_for_copy = None;
        self.renaming = None;
        self.rename_focus_requested = false;
        self.pending_delete = None;
        self.error = None;
    }

    /// True while any inline folder prompt (create, rename, or delete confirmation) is active.
    pub fn has_active_inline_editor(&self) -> bool {
        self.creating || self.renaming.is_some() || self.pending_delete.is_some()
    }

    /// Opens the inline create-folder bar, optionally pre-binding a canvas to move into it.
    pub fn begin_create(&mut self, assign_canvas: Option<CanvasId>) {
        self.renaming = None;
        self.rename_focus_requested = false;
        self.pending_delete = None;
        self.creating = true;
        self.create_input.clear();
        self.create_focus_requested = true;
        self.create_and_assign = assign_canvas;
        self.create_local_for_copy = None;
        self.error = None;
    }

    /// Opens the inline create-folder bar targeting a new Local Folder for a Shared-to-Local copy.
    pub fn begin_create_local_for_copy(&mut self, source_canvas: CanvasId, source_name: String) {
        self.renaming = None;
        self.rename_focus_requested = false;
        self.pending_delete = None;
        self.creating = true;
        self.create_input.clear();
        self.create_focus_requested = true;
        self.create_and_assign = None;
        self.create_local_for_copy = Some((source_canvas, source_name));
        self.error = None;
    }

    /// Opens inline rename for `(folder_id, current_name)`.
    pub fn begin_rename(&mut self, folder_id: String, current_name: String) {
        self.creating = false;
        self.create_input.clear();
        self.create_focus_requested = false;
        self.create_and_assign = None;
        self.create_local_for_copy = None;
        self.pending_delete = None;
        self.renaming = Some((folder_id, current_name));
        self.rename_focus_requested = true;
        self.error = None;
    }

    /// Opens inline delete confirmation for `(folder_id, folder_name)`.
    pub fn begin_delete(&mut self, folder_id: String, folder_name: String) {
        self.creating = false;
        self.create_input.clear();
        self.create_focus_requested = false;
        self.create_and_assign = None;
        self.create_local_for_copy = None;
        self.renaming = None;
        self.rename_focus_requested = false;
        self.pending_delete = Some((folder_id, folder_name));
        self.error = None;
    }
}

/// Validates and trims a user-entered folder name.
pub fn normalize_folder_name(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a folder name.");
    }
    if trimmed.chars().any(char::is_control) {
        return Err("Folder name cannot contain control characters.");
    }
    if trimmed.chars().count() > MAX_FOLDER_NAME_CHARS {
        return Err("Folder name must be 48 characters or fewer.");
    }
    Ok(trimmed.to_owned())
}

fn valid_folder_id(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= MAX_FOLDER_ID_CHARS && raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn allocate_folder_id(existing: &[WorldFolder]) -> String {
    let max_num = existing.iter().filter_map(|f| f.id.strip_prefix('f').and_then(|rest| rest.parse::<u64>().ok())).max().unwrap_or(0);
    let mut candidate = max_num.saturating_add(1).max(1);
    loop {
        let id = format!("f{candidate}");
        if !existing.iter().any(|f| f.id == id) {
            return id;
        }
        candidate = candidate.saturating_add(1);
    }
}

fn sort_folders(folders: &mut [WorldFolder]) {
    folders.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
}

impl WorldFoldersStore {
    /// True when no account has any persisted folders.
    pub fn is_empty(&self) -> bool {
        self.accounts.values().all(|acct| acct.folders.is_empty())
    }

    /// Returns the sorted folder list for `profile`.
    pub fn folders_for(&self, profile: OwnerId) -> &[WorldFolder] {
        self.accounts.get(profile.as_str()).map_or(&[], |acct| acct.folders.as_slice())
    }

    /// Looks up one folder by `folder_id` for `profile`.
    pub fn folder_by_id(&self, profile: OwnerId, folder_id: &str) -> Option<&WorldFolder> {
        self.folders_for(profile).iter().find(|f| f.id == folder_id)
    }

    /// Returns the assigned `folder_id` for `canvas` (verified to exist in `profile`'s folders).
    pub fn folder_id_for_canvas(&self, profile: OwnerId, canvas: CanvasId) -> Option<&str> {
        let acct = self.accounts.get(profile.as_str())?;
        let fid = acct.assignments.get(canvas.as_str())?;
        acct.folders.iter().any(|f| f.id == *fid).then_some(fid.as_str())
    }

    /// Returns the assigned folder metadata for `canvas`, if any.
    pub fn folder_for_canvas(&self, profile: OwnerId, canvas: CanvasId) -> Option<&WorldFolder> {
        let fid = self.folder_id_for_canvas(profile, canvas)?;
        self.folder_by_id(profile, fid)
    }

    /// Computes folder counts, up-to-4 2×2 preview IDs per folder, active-canvas folder flags,
    /// unfiled canvas indices, and optional scoped-folder indices in a single `O(canvases)` pass.
    pub fn summarize_membership(
        &self,
        profile: OwnerId,
        canvases: impl Iterator<Item = CanvasId>,
        active_canvas: Option<CanvasId>,
        scoped_folder_id: Option<&str>,
    ) -> FolderMembershipSummary {
        let Some(acct) = self.accounts.get(profile.as_str()).filter(|a| !a.folders.is_empty()) else {
            return FolderMembershipSummary { unfiled_indices: (0..canvases.count()).collect(), ..Default::default() };
        };
        let folder_count = acct.folders.len();
        let mut id_to_slot: HashMap<&str, usize> = HashMap::with_capacity(folder_count);
        let mut scoped_slot = None;
        for (slot, folder) in acct.folders.iter().enumerate() {
            id_to_slot.insert(folder.id.as_str(), slot);
            if scoped_folder_id == Some(folder.id.as_str()) {
                scoped_slot = Some(slot);
            }
        }
        let mut counts = vec![0usize; folder_count];
        let mut previews: Vec<Vec<CanvasId>> = (0..folder_count).map(|_| Vec::new()).collect();
        let mut has_active = vec![false; folder_count];
        let mut unfiled_indices = Vec::new();
        let mut scoped_indices = Vec::new();

        for (idx, canvas) in canvases.enumerate() {
            let slot =
                if acct.assignments.is_empty() { None } else { acct.assignments.get(canvas.as_str()).and_then(|fid| id_to_slot.get(fid.as_str()).copied()) };
            if let Some(s) = slot {
                if let Some(c) = counts.get_mut(s) {
                    *c = c.saturating_add(1);
                }
                if let Some(p) = previews.get_mut(s)
                    && p.len() < 4
                {
                    p.push(canvas);
                }
                if active_canvas == Some(canvas)
                    && let Some(a) = has_active.get_mut(s)
                {
                    *a = true;
                }
                if scoped_slot == Some(s) {
                    scoped_indices.push(idx);
                }
            } else {
                unfiled_indices.push(idx);
            }
        }

        FolderMembershipSummary { counts, previews, has_active, unfiled_indices, scoped_indices }
    }

    /// Returns item indices for canvases that are not currently assigned to `folder_id` in one pass.
    pub fn indices_not_in_folder(&self, profile: OwnerId, folder_id: &str, canvases: impl Iterator<Item = CanvasId>) -> Vec<usize> {
        let Some(acct) = self.accounts.get(profile.as_str()) else {
            return (0..canvases.count()).collect();
        };
        if !acct.folders.iter().any(|f| f.id == folder_id) || acct.assignments.is_empty() {
            return (0..canvases.count()).collect();
        }
        canvases.enumerate().filter_map(|(idx, cid)| (acct.assignments.get(cid.as_str()).map(String::as_str) != Some(folder_id)).then_some(idx)).collect()
    }

    /// Short-circuiting check for whether any canvas is outside `folder_id`.
    pub fn has_canvas_outside_folder(&self, profile: OwnerId, folder_id: &str, mut canvases: impl Iterator<Item = CanvasId>) -> bool {
        let Some(acct) = self.accounts.get(profile.as_str()) else {
            return canvases.next().is_some();
        };
        if !acct.folders.iter().any(|f| f.id == folder_id) || acct.assignments.is_empty() {
            return canvases.next().is_some();
        }
        canvases.any(|cid| acct.assignments.get(cid.as_str()).map(String::as_str) != Some(folder_id))
    }

    /// Creates a new named folder for `profile`.
    pub fn create_folder(&mut self, profile: OwnerId, raw_name: &str) -> Result<WorldFolder, String> {
        let clean = normalize_folder_name(raw_name).map_err(str::to_owned)?;
        let key = profile.as_str().to_owned();
        if !self.accounts.contains_key(&key) && self.accounts.len() >= MAX_ACCOUNTS {
            return Err("Folder storage limit reached for accounts on this device.".into());
        }
        let acct = self.accounts.entry(key).or_default();
        let lower = clean.to_lowercase();
        if acct.folders.iter().any(|f| f.name.to_lowercase() == lower) {
            return Err(format!("A folder named \"{clean}\" already exists."));
        }
        if acct.folders.len() >= MAX_FOLDERS_PER_ACCOUNT {
            return Err(format!("Folder limit reached ({MAX_FOLDERS_PER_ACCOUNT})."));
        }
        let folder = WorldFolder { id: allocate_folder_id(&acct.folders), name: clean };
        acct.folders.push(folder.clone());
        sort_folders(&mut acct.folders);
        Ok(folder)
    }

    /// Renames an existing folder belonging to `profile`.
    pub fn rename_folder(&mut self, profile: OwnerId, folder_id: &str, raw_name: &str) -> Result<WorldFolder, String> {
        let clean = normalize_folder_name(raw_name).map_err(str::to_owned)?;
        let Some(acct) = self.accounts.get_mut(profile.as_str()) else {
            return Err("Folder not found.".into());
        };
        let lower = clean.to_lowercase();
        if acct.folders.iter().any(|f| f.id != folder_id && f.name.to_lowercase() == lower) {
            return Err(format!("A folder named \"{clean}\" already exists."));
        }
        let Some(target) = acct.folders.iter_mut().find(|f| f.id == folder_id) else {
            return Err("Folder not found.".into());
        };
        target.name = clean;
        let updated = target.clone();
        sort_folders(&mut acct.folders);
        Ok(updated)
    }

    /// Deletes a folder for `profile` and moves all canvases inside it back to Unfiled (never deletes canvases).
    pub fn delete_folder(&mut self, profile: OwnerId, folder_id: &str) -> bool {
        let Some(acct) = self.accounts.get_mut(profile.as_str()) else {
            return false;
        };
        let before = acct.folders.len();
        acct.folders.retain(|f| f.id != folder_id);
        let removed = acct.folders.len() < before;
        if removed {
            acct.assignments.retain(|_, fid| fid != folder_id);
        }
        if acct.folders.is_empty() {
            self.accounts.remove(profile.as_str());
        }
        removed
    }

    /// Moves `canvas` into `folder_id` (or removes it from its current folder when `None`).
    /// When the assignment map is full, orphaned assignments not present in `live_canvases` are pruned first.
    pub fn assign_canvas(&mut self, profile: OwnerId, canvas: CanvasId, folder_id: Option<&str>, live_canvases: &[CanvasId]) -> Result<(), String> {
        let Some(acct) = self.accounts.get_mut(profile.as_str()) else {
            return match folder_id {
                None => Ok(()),
                Some(_) => Err("Folder not found.".into()),
            };
        };
        let canvas_key = canvas.as_str().to_owned();
        let Some(fid) = folder_id else {
            acct.assignments.remove(&canvas_key);
            return Ok(());
        };
        if !acct.folders.iter().any(|f| f.id == fid) {
            return Err("Folder not found.".into());
        }
        if !acct.assignments.contains_key(&canvas_key) && acct.assignments.len() >= MAX_ASSIGNMENTS_PER_ACCOUNT {
            let orphan = if live_canvases.is_empty() {
                None
            } else {
                let live_set: BTreeSet<&str> = live_canvases.iter().map(CanvasId::as_str).collect();
                acct.assignments.keys().find(|k| !live_set.contains(k.as_str())).cloned()
            };
            if let Some(stale) = orphan {
                acct.assignments.remove(&stale);
            } else {
                return Err(format!("Folder assignment limit reached ({MAX_ASSIGNMENTS_PER_ACCOUNT})."));
            }
        }
        acct.assignments.insert(canvas_key, fid.to_owned());
        Ok(())
    }

    /// Feeds persisted folder state into the `persist_view_prefs` fingerprint hash.
    pub fn hash_into(&self, h: &mut impl Hasher) {
        let non_empty = self.accounts.values().filter(|acct| !acct.folders.is_empty()).count();
        non_empty.hash(h);
        for (profile, acct) in &self.accounts {
            if acct.folders.is_empty() {
                continue;
            }
            profile.hash(h);
            acct.folders.len().hash(h);
            for folder in &acct.folders {
                folder.id.hash(h);
                folder.name.hash(h);
            }
            acct.assignments.len().hash(h);
            for (canvas, fid) in &acct.assignments {
                canvas.hash(h);
                fid.hash(h);
            }
        }
    }

    /// Writes non-empty per-account folders into `Preferences::komaphone_view["worldFolders"]`.
    pub fn write_to_view_prefs(&self, map: &mut Map<String, Value>) {
        let mut outer = Map::new();
        for (profile, acct) in &self.accounts {
            if acct.folders.is_empty() {
                continue;
            }
            let valid_ids: BTreeSet<&str> = acct.folders.iter().map(|f| f.id.as_str()).collect();
            let assignments: BTreeMap<String, String> =
                acct.assignments.iter().filter(|(_, fid)| valid_ids.contains(fid.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
            let clean = AccountWorldFolders { folders: acct.folders.clone(), assignments };
            if let Ok(val) = serde_json::to_value(clean) {
                outer.insert(profile.clone(), val);
            }
        }
        if !outer.is_empty() {
            map.insert("worldFolders".into(), Value::Object(outer));
        }
    }

    /// Restores per-account folders from `Preferences::komaphone_view`, safely ignoring corrupt entries.
    pub fn restore_from_view_prefs(saved: &Value) -> Self {
        let mut store = Self::default();
        let Some(outer) = saved.get("worldFolders").and_then(Value::as_object) else {
            return store;
        };
        for (profile_raw, acct_val) in outer.iter().take(MAX_ACCOUNTS) {
            let Ok(owner) = OwnerId::new(profile_raw) else {
                continue;
            };
            let Some(acct_obj) = acct_val.as_object() else {
                continue;
            };
            let Some(folders_arr) = acct_obj.get("folders").and_then(Value::as_array) else {
                continue;
            };
            let mut folders = Vec::new();
            let mut seen_ids = BTreeSet::new();
            let mut seen_names = BTreeSet::new();
            for item in folders_arr.iter().take(MAX_FOLDERS_PER_ACCOUNT) {
                let Some(obj) = item.as_object() else { continue };
                let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| valid_folder_id(s)) else {
                    continue;
                };
                let Some(raw_name) = obj.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(clean_name) = normalize_folder_name(raw_name) else {
                    continue;
                };
                let lower = clean_name.to_lowercase();
                if seen_ids.contains(id) || seen_names.contains(&lower) {
                    continue;
                }
                seen_ids.insert(id.to_owned());
                seen_names.insert(lower);
                folders.push(WorldFolder { id: id.to_owned(), name: clean_name });
            }
            if folders.is_empty() {
                continue;
            }
            sort_folders(&mut folders);

            let mut assignments = BTreeMap::new();
            if let Some(assign_obj) = acct_obj.get("assignments").and_then(Value::as_object) {
                for (canvas_raw, fid_val) in assign_obj.iter().take(MAX_ASSIGNMENTS_PER_ACCOUNT) {
                    let Ok(canvas) = CanvasId::new(canvas_raw) else {
                        continue;
                    };
                    let Some(fid) = fid_val.as_str() else {
                        continue;
                    };
                    if seen_ids.contains(fid) {
                        assignments.insert(canvas.as_str().to_owned(), fid.to_owned());
                    }
                }
            }
            store.accounts.insert(owner.as_str().to_owned(), AccountWorldFolders { folders, assignments });
        }
        store
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn owner(n: u128) -> OwnerId {
        OwnerId::new(&format!("{n:032x}")).unwrap()
    }

    fn canvas(n: u128) -> CanvasId {
        CanvasId::new(&format!("{n:032x}")).unwrap()
    }

    #[test]
    fn create_rename_assign_delete_and_case_insensitive_dedup() {
        let mut store = WorldFoldersStore::default();
        let alice = owner(1);
        let bob = owner(2);
        let c1 = canvas(10);
        let c2 = canvas(20);

        assert!(store.is_empty());
        assert!(store.create_folder(alice, "   ").is_err());
        assert!(store.create_folder(alice, "bad\nname").is_err());
        assert!(store.create_folder(alice, &"a".repeat(MAX_FOLDER_NAME_CHARS + 1)).is_err());

        let dnd = store.create_folder(alice, "  D&D Maps  ").unwrap();
        assert_eq!(dnd.name, "D&D Maps");
        let comics = store.create_folder(alice, "Comics").unwrap();
        assert_eq!(comics.name, "Comics");
        assert_ne!(dnd.id, comics.id);

        // Case-insensitive duplicate rejected for same account, allowed for different account.
        assert!(store.create_folder(alice, "comics").is_err());
        let bob_comics = store.create_folder(bob, "Comics").unwrap();
        assert_eq!(bob_comics.name, "Comics");

        // Alphabetical ordering.
        let names: Vec<&str> = store.folders_for(alice).iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["Comics", "D&D Maps"]);

        // Assign & reassign & unassign.
        store.assign_canvas(alice, c1, Some(&dnd.id), &[c1, c2]).unwrap();
        store.assign_canvas(alice, c2, Some(&dnd.id), &[c1, c2]).unwrap();
        assert_eq!(store.folder_for_canvas(alice, c1).map(|f| f.name.as_str()), Some("D&D Maps"));
        assert_eq!(store.folder_for_canvas(bob, c1), None, "assignments stay isolated per account");

        store.assign_canvas(alice, c2, Some(&comics.id), &[c1, c2]).unwrap();
        assert_eq!(store.folder_for_canvas(alice, c2).map(|f| f.name.as_str()), Some("Comics"));

        // Case-only rename on self succeeds; colliding with another folder fails.
        let renamed_self = store.rename_folder(alice, &comics.id, "COMICS").unwrap();
        assert_eq!(renamed_self.name, "COMICS");
        assert!(store.rename_folder(alice, &comics.id, "d&d maps").is_err());

        let renamed = store.rename_folder(alice, &dnd.id, "Adventure Maps").unwrap();
        assert_eq!(renamed.name, "Adventure Maps");
        assert_eq!(store.folder_for_canvas(alice, c1).map(|f| f.name.as_str()), Some("Adventure Maps"));
        let names_after: Vec<&str> = store.folders_for(alice).iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names_after, vec!["Adventure Maps", "COMICS"]);

        // Delete folder moves its canvases cleanly back to unfiled.
        assert!(store.delete_folder(alice, &dnd.id));
        assert_eq!(store.folder_for_canvas(alice, c1), None);
        assert_eq!(store.folder_for_canvas(alice, c2).map(|f| f.name.as_str()), Some("COMICS"));

        // Unassign canvas directly.
        store.assign_canvas(alice, c2, None, &[c1, c2]).unwrap();
        assert_eq!(store.folder_for_canvas(alice, c2), None);

        // Deleting last folder removes account entry cleanly.
        assert!(store.delete_folder(alice, &comics.id));
        assert!(store.folders_for(alice).is_empty());
        assert!(!store.is_empty(), "Bob's folder remains untouched");
        assert!(store.delete_folder(bob, &bob_comics.id));
        assert!(store.is_empty());
    }

    #[test]
    fn view_prefs_roundtrip_and_corrupt_json_resilience() {
        let alice = owner(0xAA);
        let c1 = canvas(0x11);
        let c2 = canvas(0x22);
        let mut store = WorldFoldersStore::default();
        let mut map = Map::new();
        store.write_to_view_prefs(&mut map);
        assert!(map.is_empty(), "empty store writes nothing so komaphoneView stays null");

        let f1 = store.create_folder(alice, "Character Art").unwrap();
        store.assign_canvas(alice, c1, Some(&f1.id), &[c1, c2]).unwrap();
        store.write_to_view_prefs(&mut map);
        let saved = Value::Object(map);

        let restored = WorldFoldersStore::restore_from_view_prefs(&saved);
        assert_eq!(restored, store);
        assert_eq!(restored.folder_for_canvas(alice, c1).map(|f| f.name.as_str()), Some("Character Art"));
        assert_eq!(restored.folder_for_canvas(alice, c2), None);

        // Malformed / hostile payloads never panic and drop invalid accounts, folders, and dangling assignments.
        let hostile = json!({
            "worldFolders": {
                "not-an-owner": { "folders": [{"id": "f1", "name": "Bad"}] },
                alice.as_str(): {
                    "folders": [
                        {"id": "f1", "name": "  Keep Me  "},
                        {"id": "f1", "name": "Duplicate ID"},
                        {"id": "f2", "name": "keep me"},
                        {"id": "bad id!", "name": "Bad ID"},
                        {"id": "f3", "name": "   "},
                        {"id": "f4", "name": "has\u{0000}ctrl"},
                        42
                    ],
                    "assignments": {
                        c1.as_str(): "f1",
                        c2.as_str(): "missing_folder",
                        "not-a-canvas": "f1"
                    }
                }
            }
        });
        let safe = WorldFoldersStore::restore_from_view_prefs(&hostile);
        assert_eq!(safe.folders_for(alice).len(), 1);
        assert_eq!(safe.folders_for(alice)[0].name, "Keep Me");
        assert_eq!(safe.folder_id_for_canvas(alice, c1), Some("f1"));
        assert_eq!(safe.folder_id_for_canvas(alice, c2), None);

        for garbage in [Value::Null, json!(123), json!("oops"), json!({"worldFolders": []}), json!({"worldFolders": 99})] {
            assert!(WorldFoldersStore::restore_from_view_prefs(&garbage).is_empty());
        }
    }

    #[test]
    fn high_scale_bounds_and_single_pass_membership_summary() {
        assert_eq!(MAX_FOLDERS_PER_ACCOUNT, 256);
        assert_eq!(MAX_ASSIGNMENTS_PER_ACCOUNT, 65_536);

        let alice = owner(0x42);
        let mut store = WorldFoldersStore::default();
        let mut folder_ids = Vec::with_capacity(MAX_FOLDERS_PER_ACCOUNT);
        for i in 0..MAX_FOLDERS_PER_ACCOUNT {
            let folder = store.create_folder(alice, &format!("Folder {i:03}")).expect("create up to 256 folders");
            folder_ids.push(folder.id);
        }
        assert!(store.create_folder(alice, "Folder 256 overflow").is_err(), "257th folder must be rejected");
        assert_eq!(store.folders_for(alice).len(), MAX_FOLDERS_PER_ACCOUNT);

        // Assign 2,500 canvases across folders, leaving 500 unfiled.
        let total = 3_000usize;
        let all_canvases: Vec<CanvasId> = (1..=total).map(|n| canvas(n as u128)).collect();
        for (i, &cid) in all_canvases.iter().enumerate().take(2_500) {
            let fid = &folder_ids[i % 10];
            store.assign_canvas(alice, cid, Some(fid), &all_canvases).expect("assign canvas");
        }

        let active = all_canvases[13]; // assigned to folder_ids[3]
        let scoped = folder_ids[0].as_str();
        let summary = store.summarize_membership(alice, all_canvases.iter().copied(), Some(active), Some(scoped));

        assert_eq!(summary.counts.len(), MAX_FOLDERS_PER_ACCOUNT);
        assert_eq!(summary.unfiled_indices.len(), 500);
        assert_eq!(summary.unfiled_indices.first(), Some(&2_500));
        assert_eq!(summary.scoped_indices.len(), 250);
        for (slot, fid) in folder_ids.iter().enumerate().take(10) {
            let idx = store.folders_for(alice).iter().position(|f| f.id == *fid).expect("folder slot");
            assert_eq!(summary.counts[idx], 250);
            assert_eq!(summary.previews[idx].len(), 4, "2x2 mosaic preview capped at 4");
            assert_eq!(summary.has_active[idx], slot == 3);
        }
        let not_in_scoped = store.indices_not_in_folder(alice, scoped, all_canvases.iter().copied());
        assert_eq!(not_in_scoped.len(), total - 250);
        assert!(store.has_canvas_outside_folder(alice, scoped, all_canvases.iter().copied()));
    }
}
