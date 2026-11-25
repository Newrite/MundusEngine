use super::{Editor, publish_record};
use crate::config::texture_retention::{KEY, TextureRetention};
use bevy::prelude::*;
use bevy_egui::{EguiContexts, egui};
use std::io::Write;

pub(crate) fn panel(
    mut contexts: EguiContexts,
    editor: Res<Editor>,
    mut settings: ResMut<TextureRetention>,
    mut message: Local<String>,
) -> Result {
    let mut draft = *settings;
    let mut save = false;
    egui::Window::new("Texture retention")
        .default_open(false)
        .show(contexts.ctx_mut()?, |ui| {
            ui.add(egui::DragValue::new(&mut draft.recent_ms).suffix(" ms"));
            ui.label("Grace after leaving the camera");
            ui.add(egui::DragValue::new(&mut draft.retained_bytes).suffix(" B"));
            ui.label("Preferred retention byte cap (0 disables preference)");
            ui.add(egui::DragValue::new(&mut draft.color_baseline_max_edge).suffix(" px"));
            ui.label("Opaque baseline maximum edge (0 disables baseline)");
            save = ui.button("Save texture retention").clicked();
            if !message.is_empty() {
                ui.label(message.as_str());
            }
        });
    settings.set_if_neq(draft);
    if save {
        let result = publish_record(&editor.directory.join(KEY), |writer| {
            serde_json::to_writer_pretty(&mut *writer, &draft)?;
            writer.write_all(b"\n")?;
            Ok(())
        });
        *message = match result {
            Ok(()) => format!("Saved {KEY}. Launch configuration takes precedence."),
            Err(error) => format!("Save failed · {error}"),
        };
    }
    Ok(())
}
