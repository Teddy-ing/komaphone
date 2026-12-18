//! The only images requested for party presentation are those in the current projection.
//! Checkpoints, replay assets and old references are never speculative downloads.
use photocraft_party::room::{Phase, Reference, RevealedEntry, RoomView};
use photocraft_party::{AssetRef, Mode, ParticipantId};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_CACHE_BYTES: usize = 256 * 1024 * 1024;

pub fn images(view: &RoomView, actor: ParticipantId) -> Vec<AssetRef> {
    let players = view.members.len();
    let Ok(rounds) = view.mode.rounds(players) else {
        return Vec::new();
    };
    let mut members = BTreeSet::new();
    if view.members.iter().any(|member| !members.insert(member.participant.id)) || !members.contains(&actor) {
        return Vec::new();
    }
    let assignment_valid = |assignment: &photocraft_party::room::Assignment| {
        usize::from(assignment.id.chain) < players
            && assignment.id.round < rounds
            && view
                .members
                .get((usize::from(assignment.id.chain) + usize::from(assignment.id.round)) % players)
                .is_some_and(|member| member.participant.id == assignment.player)
    };
    let mut images = Vec::new();
    if matches!(view.phase, Phase::Drawing | Phase::Transfer)
        && let Some(assignment) =
            view.assignment.as_ref().filter(|a| a.assignment.player == actor && a.assignment.id.round == view.round && assignment_valid(&a.assignment))
    {
        match (&view.mode, view.round) {
            (Mode::Animation { .. }, 1..) => {
                // Prioritize the inherited background so the player's draft can seed its baseline
                // immediately (even when the immediately preceding round was skipped), followed by
                // foreground-only copy/onion-skin, full composite reference, and handoff guide.
                let mut seen: BTreeMap<photocraft_party::AssetHash, u64> = BTreeMap::new();
                let mut push_unique = |asset: AssetRef| -> bool {
                    if seen.get(&asset.hash).is_some_and(|bytes| *bytes != asset.bytes) {
                        return false;
                    }
                    if seen.insert(asset.hash, asset.bytes).is_none() {
                        images.push(asset);
                    }
                    true
                };
                if let Some(bg) = assignment.background.filter(|b| b.bytes > 0 && b.bytes <= photocraft_party::MAX_ANIMATION_LAYER_BYTES && valid_image(b))
                    && !push_unique(bg)
                {
                    return Vec::new();
                }
                if let Some(Reference::Animation { image, guide, foreground, .. }) = &assignment.reference {
                    if let Some(fg) = foreground.filter(|f| f.bytes > 0 && f.bytes <= photocraft_party::MAX_ANIMATION_LAYER_BYTES && valid_image(f))
                        && !push_unique(fg)
                    {
                        return Vec::new();
                    }
                    if valid_image(image) && !push_unique(*image) {
                        return Vec::new();
                    }
                    if let Some(guide) = guide.filter(|g| g.bytes > 0 && g.bytes <= photocraft_party::MAX_GUIDE_BYTES && valid_image(g))
                        && !push_unique(guide)
                    {
                        return Vec::new();
                    }
                }
            }
            (Mode::ExquisiteCorpse, 1 | 2) => {
                if let Some(Reference::Seam { image, width: 1024, height: 24, source_height }) = &assignment.reference
                    && source_height.is_none_or(|h| (photocraft_party::CORPSE_MIN_BAND_HEIGHT..=photocraft_party::CORPSE_MAX_BAND_HEIGHT).contains(&h))
                    && valid_image(image)
                {
                    images.push(*image);
                }
            }
            _ => {}
        }
    }
    if matches!(view.phase, Phase::Reveal | Phase::Archived) {
        if view.reveal.len() > players.saturating_mul(usize::from(rounds)) {
            return Vec::new();
        }
        let mut assignments = BTreeSet::new();
        let mut assets = BTreeMap::new();
        let mut game = None;
        for entry in &view.reveal {
            let assignment = match entry {
                RevealedEntry::Artwork { assignment, .. } | RevealedEntry::Missing { assignment, .. } => assignment,
            };
            if !assignment_valid(assignment) || !assignments.insert(assignment.id) || game.is_some_and(|id| id != assignment.id.game) {
                return Vec::new();
            }
            game = Some(assignment.id.game);
            if let RevealedEntry::Artwork { image, .. } = entry {
                if !valid_image(image) || assets.get(&image.hash).is_some_and(|bytes| *bytes != image.bytes) {
                    return Vec::new();
                }
                if assets.insert(image.hash, image.bytes).is_none() {
                    images.push(*image);
                }
            }
        }
    }
    images
}

fn valid_image(image: &AssetRef) -> bool {
    image.bytes > 0 && image.bytes <= MAX_IMAGE_BYTES
}
