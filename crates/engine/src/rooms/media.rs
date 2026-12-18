//! Read-only party derivatives, separate from editable documents and replay history.
use crate::{EngineError, Result};
use photocraft_party::{AssetHash, AssetRef, AssignmentId, GameId, RoomId};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[cfg(test)]
#[path = "media_tests.rs"]
mod tests;

/// Bounded decoded RGBA8 cache (~32 Animation 1536×1024 frames). Compressed PNGs stay
/// retained up to `MAX_CACHE_BYTES` (256 MiB) so evicted frames lazily re-decode on demand.
pub const MAX_DECODED_IMAGE_BYTES: usize = 192 * 1024 * 1024;

#[derive(Default)]
pub struct RoomMedia {
    room: Option<RoomId>,
    pub images: BTreeMap<AssetHash, Arc<RoomImage>>,
    pngs: BTreeMap<AssetHash, Arc<Vec<u8>>>,
    expected_extents: BTreeMap<AssetHash, (u32, u32)>,
    lru: BTreeMap<AssetHash, u64>,
    lru_tick: u64,
    pub notes: Vec<(AssignmentId, String)>,
    notes_epoch: Option<u64>,
    notes_game: Option<GameId>,
    pub error: Option<String>,
}
impl RoomMedia {
    pub fn notes_loaded(&self, room: RoomId, epoch: u64) -> bool {
        self.room == Some(room) && self.notes_epoch == Some(epoch)
    }
    pub fn reconcile(&mut self, status: &photocraft_room_client::ClientStatus) {
        let Some((room, actor)) = status.room.as_ref().zip(status.profile.as_ref()) else {
            *self = Self::default();
            return;
        };
        if self.room != Some(room.id) {
            *self = Self { room: Some(room.id), ..Self::default() };
        }
        let allowed = photocraft_room_client::media::images(room, actor.id);
        if allowed.is_empty() {
            self.error = None;
        }
        self.pngs.retain(|hash, _| allowed.iter().any(|asset| asset.hash == *hash));
        self.expected_extents.retain(|hash, _| self.pngs.contains_key(hash));
        self.images.retain(|hash, _| allowed.iter().any(|asset| asset.hash == *hash));
        self.lru.retain(|hash, _| self.images.contains_key(hash));
        if self.notes_epoch != Some(room.epoch)
            || self.notes_game
                != room.reveal.first().map(|entry| match entry {
                    photocraft_party::room::RevealedEntry::Artwork { assignment, .. } | photocraft_party::room::RevealedEntry::Missing { assignment, .. } => {
                        assignment.id.game
                    }
                })
            || room.reveal.is_empty()
            || !room.members.iter().any(|member| member.participant.id == actor.id)
            || !matches!(room.phase, photocraft_party::room::Phase::Reveal | photocraft_party::room::Phase::Archived)
        {
            self.notes.clear();
            self.notes_epoch = None;
            self.notes_game = None;
        }
    }
    pub fn png(&self, hash: AssetHash) -> Option<Arc<Vec<u8>>> {
        self.pngs.get(&hash).cloned()
    }
    pub fn has_image(&self, hash: AssetHash) -> bool {
        self.pngs.contains_key(&hash) || self.images.contains_key(&hash)
    }
    pub fn cached_hashes(&self) -> impl Iterator<Item = &AssetHash> + '_ {
        self.pngs.keys().chain(self.images.keys().filter(|hash| !self.pngs.contains_key(*hash)))
    }
    fn touch(&mut self, hash: AssetHash) {
        self.lru_tick = self.lru_tick.wrapping_add(1);
        self.lru.insert(hash, self.lru_tick);
    }
    fn insert_decoded(&mut self, hash: AssetHash, image: Arc<RoomImage>) -> Result<()> {
        let needed = image.rgba.len();
        if needed > MAX_DECODED_IMAGE_BYTES {
            return Err(EngineError::Other("Party image exceeds decoded cache budget".into()));
        }
        loop {
            let used: usize = self.images.iter().filter(|(h, _)| **h != hash).map(|(_, img)| img.rgba.len()).sum();
            if used.saturating_add(needed) <= MAX_DECODED_IMAGE_BYTES {
                break;
            }
            let victim = self.images.keys().filter(|h| **h != hash).min_by_key(|h| self.lru.get(h).copied().unwrap_or(0)).copied();
            let Some(victim) = victim else {
                return Err(EngineError::Other("Party image cache is full".into()));
            };
            self.images.remove(&victim);
            self.lru.remove(&victim);
        }
        self.images.insert(hash, image);
        self.touch(hash);
        Ok(())
    }
    /// Lazily decode an evicted PNG back into `self.images` using its stored authorized extent.
    /// Returns `Ok(true)` if cached/decoded, `Ok(false)` if the PNG has not been downloaded yet.
    pub fn ensure_decoded(&mut self, hash: AssetHash) -> Result<bool> {
        if self.images.contains_key(&hash) {
            self.touch(hash);
            return Ok(true);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some((png, expected)) = self.pngs.get(&hash).cloned().zip(self.expected_extents.get(&hash).copied()) else {
                return Ok(false);
            };
            let decoded = decode_png_checked(&png, expected)?;
            self.insert_decoded(hash, Arc::new(decoded))?;
            Ok(true)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = hash;
            Ok(false)
        }
    }
    /// Return the decoded RGBA8 image for `hash`, lazily re-decoding from `pngs` if evicted.
    pub fn decoded_image(&mut self, hash: AssetHash) -> Option<Arc<RoomImage>> {
        if self.ensure_decoded(hash).ok()? { self.images.get(&hash).cloned() } else { None }
    }
    /// Store a caller-digest-verified PNG for a currently-authorized `asset`, checking
    /// room authorization, byte length, `MAX_CACHE_BYTES`, and expected decoded dimensions.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn accept(&mut self, status: &photocraft_room_client::ClientStatus, room: RoomId, asset: AssetRef, bytes: Arc<Vec<u8>>) -> Result<()> {
        self.reconcile(status);
        let (view, actor) = status.room.as_ref().zip(status.profile.as_ref()).ok_or_else(|| EngineError::Other("No authorized image context".into()))?;
        if room != view.id || !photocraft_room_client::media::images(view, actor.id).contains(&asset) {
            return Ok(()); // A completed download may race a new assignment.
        }
        if self.pngs.get(&asset.hash).is_some_and(|png| png.len() as u64 == asset.bytes) {
            return Ok(());
        }
        if bytes.len() as u64 != asset.bytes || asset.bytes > photocraft_room_client::media::MAX_IMAGE_BYTES {
            return Err(EngineError::Other("Invalid party image size".into()));
        }
        let used_pngs: usize = self.pngs.iter().filter(|(hash, _)| **hash != asset.hash).map(|(_, png)| png.len()).sum();
        if used_pngs.saturating_add(bytes.len()) > photocraft_room_client::media::MAX_CACHE_BYTES {
            return Err(EngineError::Other("Party image cache is full".into()));
        }
        let expected = match view.mode {
            photocraft_party::Mode::Animation { .. } => (photocraft_party::ANIMATION_WIDTH, photocraft_party::ANIMATION_HEIGHT),
            photocraft_party::Mode::ExquisiteCorpse => {
                if matches!(view.phase, photocraft_party::room::Phase::Drawing | photocraft_party::room::Phase::Transfer) {
                    (photocraft_party::CORPSE_WIDTH, photocraft_party::CORPSE_SEAM_HEIGHT)
                } else {
                    let mut matched = None;
                    for entry in &view.reveal {
                        if let photocraft_party::room::RevealedEntry::Artwork { image, .. } = entry
                            && image.hash == asset.hash
                        {
                            let ext = entry.resolved_extent(view.mode).map_err(|e| EngineError::Other(e.to_string()))?;
                            if matched.is_some_and(|prev| prev != (ext.width, ext.height)) {
                                return Err(EngineError::Other("Conflicting dimensions for revealed party image".into()));
                            }
                            matched = Some((ext.width, ext.height));
                        }
                    }
                    matched.ok_or_else(|| EngineError::Other("Party image is not referenced by the revealed game".into()))?
                }
            }
        };
        let decoded = decode_png_checked(&bytes, expected)?;
        self.pngs.insert(asset.hash, bytes);
        self.expected_extents.insert(asset.hash, expected);
        self.insert_decoded(asset.hash, Arc::new(decoded))?;
        self.error = None;
        Ok(())
    }
    pub(crate) fn accept_notes(
        &mut self,
        status: &photocraft_room_client::ClientStatus,
        room: RoomId,
        game: GameId,
        epoch: u64,
        notes: Vec<(AssignmentId, String)>,
    ) {
        self.reconcile(status);
        if status.room.as_ref().is_some_and(|view| {
            view.id == room
                && view.epoch == epoch
                && !view.reveal.is_empty()
                && view.members.iter().any(|member| Some(member.participant.id) == status.profile.as_ref().map(|profile| profile.id))
                && view.reveal.iter().all(|entry| match entry {
                    photocraft_party::room::RevealedEntry::Artwork { assignment, .. } | photocraft_party::room::RevealedEntry::Missing { assignment, .. } => {
                        assignment.id.game == game
                    }
                })
                && notes.len() <= photocraft_party::MAX_ASSIGNMENTS
                && notes.iter().map(|(assignment, _)| assignment).collect::<std::collections::BTreeSet<_>>().len() == notes.len()
                && notes.iter().all(|(id, note)| {
                    photocraft_party::validate_label(note, photocraft_party::MAX_NOTE_BYTES, true).is_ok()
                        && view.reveal.iter().any(|entry| matches!(entry,photocraft_party::room::RevealedEntry::Artwork{assignment,..} if assignment.id==*id))
                })
                && matches!(view.phase, photocraft_party::room::Phase::Reveal | photocraft_party::room::Phase::Archived)
        }) {
            self.notes = notes;
            self.notes_epoch = Some(epoch);
            self.notes_game = Some(game);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn decode_png_checked(bytes: &[u8], expected: (u32, u32)) -> Result<RoomImage> {
    use image::ImageDecoder;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(photocraft_party::ANIMATION_WIDTH);
    limits.max_image_height = Some(photocraft_party::CORPSE_MAX_BAND_HEIGHT);
    limits.max_alloc = Some(32 * 1024 * 1024);
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|e| EngineError::Other(e.to_string()))?;
    let (width, height) = decoder.dimensions();
    if (width, height) != expected || decoder.total_bytes() > 8 * 1024 * 1024 {
        return Err(EngineError::Other("Party image dimensions do not match the authorized assignment".into()));
    }
    let rgba = image::DynamicImage::from_decoder(decoder).map_err(|e| EngineError::Other(e.to_string()))?.to_rgba8().into_raw();
    Ok(RoomImage { width, height, rgba })
}
