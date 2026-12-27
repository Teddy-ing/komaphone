use super::doc_state::DocState;
use super::error::{EngineError, Result};
use super::{
    Arc, Document, LayerId, LayerTarget, Session, Value, brush_cmds, channel_cmds, commands, hidden_target, jobs, layer_multi_cmds, retouch_cmds, smart_cmds,
    type_cmds,
};

mod documents;
mod execute;
mod history;
mod layers;

pub use documents::move_item;
pub(crate) use history::{carry_visibility, fix_selection, restore_target, visibility_changes};

impl Session {
    /// Install a thread-safe UI wakeup callback into every Komaphone background worker owned
    /// by this session (rooms, worlds, world assets, world thumbnails, local projects, gallery,
    /// and local canvases + identity linking). Safe to call before or after `enable_*`.
    pub fn set_wakeup(&mut self, wakeup: Arc<dyn Fn() + Send + Sync>) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.rooms.set_wakeup(Arc::clone(&wakeup));
            self.local_projects.set_wakeup(Arc::clone(&wakeup));
            self.gallery.set_wakeup(Arc::clone(&wakeup));
            self.canvases.set_wakeup(Arc::clone(&wakeup));
            self.worlds.set_wakeup(wakeup);
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = wakeup;
        }
    }

    /// Whether [`Self::set_wakeup`] has been installed on this session.
    pub fn has_wakeup(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.rooms.has_wakeup()
        }
        #[cfg(target_arch = "wasm32")]
        {
            true
        }
    }
}
