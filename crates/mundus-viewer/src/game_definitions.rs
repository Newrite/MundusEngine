//! Viewer adapter for the game module's typed WeaponDefinition consumer.

use std::{io, sync::Arc, time::Instant};

use bevy::prelude::*;
use bevy_egui::{EguiContexts, egui};
use mundus_game::{WEAPON_SCHEMA, WeaponCard, WeaponLookup, read_weapon};
use mundus_records::{
    Lookup, Operation, RecordKey, Registry,
    storage::{ReadMetrics, RecordStore},
};
use mundus_world::records_native::SurfaceTable;
use serde_json::json;

use crate::records_host::SessionRecords;

enum Resolution {
    Found {
        card: WeaponCard,
        visual_base_slot: usize,
        metrics: ReadMetrics,
    },
    Removed,
    Missing,
}

fn read(
    store: &RecordStore,
    registry: &Registry,
    surfaces: &SurfaceTable,
    key: &RecordKey,
) -> Result<Resolution, String> {
    let (card, metrics) = match read_weapon(store, registry, key)? {
        WeaponLookup::Found(card, metrics) => (card, metrics),
        WeaponLookup::Removed => return Ok(Resolution::Removed),
        WeaponLookup::Missing => return Ok(Resolution::Missing),
    };
    let visual_base_slot = surfaces.base_slot(&card.visual_base).ok_or_else(|| {
        format!(
            "{key}: adopted native base export {} unavailable",
            card.visual_base
        )
    })?;
    Ok(Resolution::Found {
        card,
        visual_base_slot,
        metrics,
    })
}

#[derive(Resource)]
pub(super) struct Panel {
    surfaces: Arc<SurfaceTable>,
    opened: bool,
    requested_key: String,
    current_key: Option<RecordKey>,
    current: Option<Result<Resolution, String>>,
}

pub(super) struct StartupReceipt {
    pub catalog_open_us: u128,
    pub native_prepare_us: u128,
}

impl Panel {
    pub(super) fn open(
        source: &RecordStore,
        registry: &Registry,
        surfaces: Arc<SurfaceTable>,
        queries: &[RecordKey],
        startup: StartupReceipt,
        current: impl Fn() -> bool,
    ) -> io::Result<Option<Self>> {
        let snapshot = source.snapshot();
        let first = snapshot
            .entries()
            .find(|winner| winner.op == Operation::Put && winner.schema.as_str() == WEAPON_SCHEMA)
            .and_then(|winner| snapshot.key(winner.key));
        if first.is_none() && queries.is_empty() {
            return Ok(None);
        }
        let mut panel = Self {
            surfaces,
            opened: false,
            requested_key: String::new(),
            current_key: None,
            current: None,
        };
        let requested: &[_] = if queries.is_empty() {
            first.as_slice()
        } else {
            queries
        };
        let layout = (!queries.is_empty()).then(|| source.layout_stats());
        for key in requested {
            crate::startup::require_current(&current)?;
            let started = Instant::now();
            let read = read(source, registry, &panel.surfaces, key);
            if let Some(layout) = layout {
                let elapsed_us = started.elapsed().as_micros();
                let value = match &read {
                    Ok(Resolution::Found {
                        card,
                        visual_base_slot,
                        metrics,
                    }) => json!({
                        "status": "found",
                        "damage": card.damage,
                        "mass_grams": card.mass_grams,
                        "visual_base": card.visual_base,
                        "visual_base_slot": visual_base_slot,
                        "body_bytes": metrics.body_bytes,
                        "payload_bytes_read": metrics.payload_bytes_read,
                    }),
                    Ok(Resolution::Removed) => json!({"status": "removed"}),
                    Ok(Resolution::Missing) => json!({"status": "missing"}),
                    Err(error) => json!({"status": "data_error", "message": error}),
                };
                let snapshot = source.snapshot();
                let provider = match snapshot.outcome(key) {
                    Lookup::Found(winner) | Lookup::Removed(winner) => {
                        snapshot.package(winner.provider)
                    }
                    Lookup::Missing => None,
                };
                println!(
                    "RECORDS_RECEIPT {}",
                    json!({
                        "key": key,
                        "origin": key.origin(),
                        "provider": provider,
                        "release": provider.and_then(|id| source.package_release(id)),
                        "stage": "effective_content",
                        // This function is called before the Bevy app, Stream or GPU are created.
                        "room_admitted": false,
                        "catalog_open_us": startup.catalog_open_us,
                        "native_prepare_us": startup.native_prepare_us,
                        "catalog_bytes": source.catalog_bytes(),
                        "package_names": layout.package_names,
                        "package_name_bytes": layout.package_name_bytes,
                        "record_declarations": layout.records,
                        "stored_body_bytes": layout.body_bytes,
                        "elapsed_us": elapsed_us,
                        "result": value,
                    })
                );
            }
            let result = read.map_err(io::Error::other)?;
            panel.requested_key = key.to_string();
            panel.current_key = Some(key.clone());
            panel.current = Some(Ok(result));
        }
        Ok(Some(panel))
    }

    pub(super) fn replace_surfaces(&mut self, surfaces: Arc<SurfaceTable>) {
        self.surfaces = surfaces;
    }

    fn request(&mut self, source: &RecordStore) -> Result<(), String> {
        let key = self
            .requested_key
            .trim()
            .parse::<RecordKey>()
            .map_err(|e| e.to_string())?;
        self.current = Some(read(source, source.registry(), &self.surfaces, &key));
        self.current_key = Some(key);
        Ok(())
    }
}

pub(super) fn poll(keys: Res<ButtonInput<KeyCode>>, mut panel: ResMut<Panel>) {
    if keys.just_pressed(KeyCode::F10) {
        panel.opened = !panel.opened;
    }
}

pub(super) fn draw(
    mut contexts: EguiContexts,
    mut panel: ResMut<Panel>,
    session: Res<SessionRecords>,
) -> Result<()> {
    if !panel.opened {
        return Ok(());
    }
    let mut opened = panel.opened;
    egui::Window::new("Weapon definitions")
        .open(&mut opened)
        .show(contexts.ctx_mut()?, |ui| {
            ui.horizontal(|ui| {
                ui.label("Record key");
                ui.text_edit_singleline(&mut panel.requested_key);
                if ui.button("Open").clicked()
                    && let Err(error) = panel.request(&session.current())
                {
                    panel.current_key = None;
                    panel.current = Some(Err(error));
                }
            });
            if let Some(key) = &panel.current_key {
                ui.monospace(key.to_string());
            }
            match &panel.current {
                Some(Ok(Resolution::Found { card, .. })) => {
                    ui.label(format!("Damage  {}", card.damage));
                    ui.label(format!("Mass  {} g", card.mass_grams));
                    ui.label(format!("Visual base  {}", card.visual_base));
                }
                Some(Ok(Resolution::Removed)) => {
                    ui.label("Removed by an active package");
                }
                Some(Ok(Resolution::Missing)) => {
                    ui.label("Record not found");
                }
                Some(Err(error)) => {
                    ui.colored_label(egui::Color32::LIGHT_RED, error);
                }
                None => {}
            }
        });
    panel.opened = opened;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Pilot, SceneIndex,
        stream::{Stream, test_editor_app, wait_for_editor_stream},
    };
    use mundus_vfs::{Mount, Vfs};
    use mundus_world::{WORLD_INDEX_KEY, WorldIndex};
    use std::path::Path;

    fn observed_weapon(panel: &Panel) -> (&RecordKey, u16, u32, usize) {
        let Some(Ok(Resolution::Found {
            card,
            visual_base_slot,
            metrics,
        })) = &panel.current
        else {
            panic!("expected resident WeaponDefinition");
        };
        assert_eq!(metrics.payload_bytes_read, 0);
        (&card.key, card.damage, card.mass_grams, *visual_base_slot)
    }

    #[test]
    fn accepted_weapon_is_readable_before_room_admission_and_after_unloading() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let vfs = Vfs::new(vec![Mount::loose(&source).unwrap()]);
        let canonical =
            Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
        let current = &canonical.spawn.space;
        let next = &canonical.portals[0].endpoints(current).unwrap().1.space;
        let seed = mundus_game::registry().unwrap();
        let packed = tempfile::tempdir().unwrap();
        RecordStore::open_for_cooking(&vfs, &seed)
            .unwrap()
            .unwrap()
            .stage(&seed, packed.path())
            .unwrap();
        let accepted = Arc::new(
            RecordStore::open(
                &Vfs::new(vec![Mount::loose(packed.path()).unwrap()]),
                &Registry::default(),
            )
            .unwrap()
            .unwrap(),
        );
        let registry = Arc::new(accepted.registry().clone());
        let surfaces =
            Arc::new(SurfaceTable::build(&canonical, &accepted, &registry, &vfs, None).unwrap());
        // The temporary packed source can disappear after acceptance.
        packed.close().unwrap();
        let layer = tempfile::tempdir().unwrap();
        let mut app = test_editor_app(&source, layer.path(), &canonical);
        app.world_mut().remove_resource::<crate::editor::Editor>();
        app.insert_resource(SceneIndex::with_surfaces(
            canonical.clone(),
            surfaces.clone(),
        ));
        assert_eq!(app.world().resource::<Stream>().resident_names().count(), 0);

        let panel = Panel::open(
            &accepted,
            &registry,
            surfaces,
            &[],
            StartupReceipt {
                catalog_open_us: 0,
                native_prepare_us: 0,
            },
            || true,
        )
        .unwrap()
        .unwrap();
        let key = "mundus.base:0x2".parse().unwrap();
        let native = panel
            .surfaces
            .base_slot(&"mundus.base:0x10".parse().unwrap())
            .unwrap();
        assert_eq!(observed_weapon(&panel), (&key, 10, 800, native));
        let original = accepted.view(&key).unwrap().fields();
        let damage = original.field_handle("damage").unwrap();
        app.insert_resource(panel);

        wait_for_editor_stream(&mut app, &|stream| {
            stream.resident_names().any(|name| name == current)
        });
        app.world_mut().resource_mut::<Pilot>().space = next.clone();
        wait_for_editor_stream(&mut app, &|stream| {
            stream.resident_names().any(|name| name == next)
                && !stream.resident_names().any(|name| name == current)
        });
        let mut panel = app.world_mut().resource_mut::<Panel>();
        panel.request(&accepted).unwrap();
        assert_eq!(observed_weapon(&panel), (&key, 10, 800, native));
        let reopened = accepted.view(&key).unwrap().fields();
        assert_eq!(reopened.field(&damage).unwrap().unwrap().as_u16(), Some(10));
    }
}
