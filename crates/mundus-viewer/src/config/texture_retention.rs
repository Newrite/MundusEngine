use bevy::prelude::Resource;
use mundus_vfs::{Mount, Vfs};
use serde::{Deserialize, Serialize};
use std::{error::Error, path::Path};

pub(crate) const KEY: &str = "settings/texture-retention.json";

/// Optional reclaim preference for confirmed tails in the current main room.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Resource, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TextureRetention {
    pub recent_ms: u32,
    pub retained_bytes: u64,
    pub color_baseline_max_edge: u32,
}

impl TextureRetention {
    pub(crate) fn enabled(self) -> bool {
        self.retained_bytes > 0 && (self.recent_ms > 0 || self.color_baseline_max_edge > 0)
    }

    pub(crate) fn open(
        vfs: &Vfs,
        editor: Option<&Path>,
        explicit: Option<Self>,
    ) -> Result<Self, Box<dyn Error>> {
        if let Some(settings) = explicit {
            return Ok(settings);
        }
        let saved = if let Some(path) = editor {
            let user = Vfs::new(vec![Mount::loose(path)?]);
            super::quality::optional(&user, KEY)?
        } else {
            None
        };
        let bytes = match saved {
            Some(bytes) => Some(bytes),
            None => super::quality::optional(vfs, KEY)?,
        };
        bytes
            .map(|bytes| super::quality::parse(KEY, &bytes))
            .transpose()
            .map(Option::unwrap_or_default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_the_saved_editor_record_with_viewer_override_precedence() {
        let editor = tempfile::tempdir().unwrap();
        let record = editor.path().join(KEY);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        let saved = TextureRetention {
            recent_ms: 10_000,
            retained_bytes: 4_194_304,
            color_baseline_max_edge: 128,
        };
        std::fs::write(record, serde_json::to_vec(&saved).unwrap()).unwrap();
        let vfs = Vfs::new(vec![]);
        assert_eq!(
            TextureRetention::open(&vfs, Some(editor.path()), None).unwrap(),
            saved
        );
        let disabled = TextureRetention::default();
        assert_eq!(
            TextureRetention::open(&vfs, Some(editor.path()), Some(disabled)).unwrap(),
            disabled
        );
    }
}
