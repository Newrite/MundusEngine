//! Viewer adapter for the game module's typed WeaponDefinition consumer.

use std::{io, sync::Arc, time::Instant};

use bevy::{
    prelude::*,
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use bevy_egui::{EguiContexts, egui};
use mundus_game::{WEAPON_SCHEMA, WeaponCard, WeaponLookup, read_weapon};
use mundus_records::{
    Lookup, Operation, RecordKey, Registry,
    storage::{ReadMetrics, RecordStore},
};
use mundus_world::records_native::SurfaceTable;
use serde_json::json;

use crate::memory::{self, BackingKind, Consumer};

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

fn read_grant(store: &RecordStore, key: &RecordKey) -> Result<u64, String> {
    if matches!(store.snapshot().outcome(key), Lookup::Found(_)) {
        store
            .read_bound(key)
            .map(|bound| bound.working_memory)
            .ok_or_else(|| format!("{key}: record has no checked read bound"))
    } else {
        Ok(0)
    }
}

struct Pending {
    key: RecordKey,
    source: Arc<RecordStore>,
    surfaces: Arc<SurfaceTable>,
    task: Task<Result<Resolution, String>>,
    _lease: Arc<memory::Lease>,
}

#[derive(Resource)]
pub(super) struct Panel {
    registry: Arc<Registry>,
    source: Arc<RecordStore>,
    surfaces: Arc<SurfaceTable>,
    opened: bool,
    requested_key: String,
    current_key: Option<RecordKey>,
    current: Option<Result<Resolution, String>>,
    pending: Option<Pending>,
}

pub(super) struct StartupReceipt {
    pub catalog_open_us: u128,
    pub native_prepare_us: u128,
    pub host_budget_bytes: u64,
}

impl Panel {
    pub(super) fn open(
        source: Arc<RecordStore>,
        registry: Arc<Registry>,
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
            registry,
            source,
            surfaces,
            opened: false,
            requested_key: String::new(),
            current_key: None,
            current: None,
            pending: None,
        };
        let requested: &[_] = if queries.is_empty() {
            first.as_slice()
        } else {
            queries
        };
        let layout = (!queries.is_empty()).then(|| panel.source.layout_stats());
        for key in requested {
            crate::startup::require_current(&current)?;
            let started = Instant::now();
            let grant = read_grant(&panel.source, key);
            let read = grant.clone().and_then(|bytes| {
                if bytes > startup.host_budget_bytes {
                    return Err(format!(
                        "{key}: record does not fit the startup host budget"
                    ));
                }
                read(&panel.source, &panel.registry, &panel.surfaces, key)
            });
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
                let snapshot = panel.source.snapshot();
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
                        "release": provider.and_then(|id| panel.source.package_release(id)),
                        "stage": "effective_content",
                        // This function is called before the Bevy app, Stream or GPU are created.
                        "room_admitted": false,
                        "catalog_open_us": startup.catalog_open_us,
                        "native_prepare_us": startup.native_prepare_us,
                        "catalog_bytes": panel.source.catalog_bytes(),
                        "package_names": layout.package_names,
                        "package_name_bytes": layout.package_name_bytes,
                        "record_declarations": layout.records,
                        "stored_body_bytes": layout.body_bytes,
                        "request_host_bound": grant.ok(),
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

    fn request(&mut self, memory: &memory::Memory) -> Result<(), String> {
        let key = self
            .requested_key
            .trim()
            .parse::<RecordKey>()
            .map_err(|e| e.to_string())?;
        let grant = read_grant(&self.source, &key)?;
        let lease = memory
            .account(Consumer::Records, BackingKind::Dedicated)
            .reserve_staged(0, grant, 0)
            .ok_or_else(|| format!("Host budget cannot admit a {grant}-byte record read"))?;
        let lease = Arc::new(lease);
        let (source, registry, request, worker_lease) = (
            self.source.clone(),
            self.registry.clone(),
            key.clone(),
            lease.clone(),
        );
        let surfaces = self.surfaces.clone();
        let task = IoTaskPool::get().spawn(async move {
            let _lease = worker_lease;
            read(&source, &registry, &surfaces, &request)
        });
        self.pending = Some(Pending {
            key,
            source: self.source.clone(),
            surfaces: self.surfaces.clone(),
            task,
            _lease: lease,
        });
        Ok(())
    }
}

pub(super) fn poll(keys: Res<ButtonInput<KeyCode>>, mut panel: ResMut<Panel>) {
    if keys.just_pressed(KeyCode::F10) {
        panel.opened = !panel.opened;
    }
    let Some(pending) = panel.pending.as_mut() else {
        return;
    };
    let Some(result) = block_on(poll_once(&mut pending.task)) else {
        return;
    };
    let Some(pending) = panel.pending.take() else {
        return;
    };
    if Arc::ptr_eq(&panel.source, &pending.source)
        && Arc::ptr_eq(&panel.surfaces, &pending.surfaces)
    {
        panel.current_key = Some(pending.key);
        panel.current = Some(result);
    }
}

pub(super) fn draw(
    mut contexts: EguiContexts,
    memory: Res<memory::Memory>,
    mut panel: ResMut<Panel>,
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
                if ui
                    .add_enabled(panel.pending.is_none(), egui::Button::new("Open"))
                    .clicked()
                    && let Err(error) = panel.request(&memory)
                {
                    panel.current_key = None;
                    panel.current = Some(Err(error));
                }
            });
            if panel.pending.is_some() {
                ui.spinner();
            }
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
