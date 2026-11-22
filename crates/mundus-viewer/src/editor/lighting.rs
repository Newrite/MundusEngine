//! Live controls for the viewer profile; world authoring has a separate save owner.
use super::{Editor, publish_record};
use crate::{
    config::{
        lighting::{
            AmbientOcclusionQuality, AmbientOcclusionResolution, AppliedAmbientOcclusion,
            AppliedContactShadows, LightingSettings,
        },
        quality::{Observation, PROFILE_KEY, Preset, QualityProfile},
    },
    render::{MainEye, lighting::EffectiveLighting},
};
use bevy::{pbr::ScreenSpaceAmbientOcclusion, prelude::*};
use bevy_egui::{EguiContexts, egui};
use std::{fmt::Debug, io::Write, path::Path};

pub(crate) fn panel(
    mut contexts: EguiContexts,
    editor: Res<Editor>,
    mut profile: ResMut<QualityProfile>,
    mut requested: ResMut<LightingSettings>,
    cameras: Query<
        (
            &Camera,
            &Msaa,
            &EffectiveLighting,
            Option<&ScreenSpaceAmbientOcclusion>,
        ),
        With<MainEye>,
    >,
    mut message: Local<String>,
) -> Result {
    let observation = cameras
        .single()
        .ok()
        .map(|(camera, msaa, effective, ao)| Observation {
            camera: effective.applied,
            msaa_samples: msaa.samples(),
            vbao_slice_samples: ao.map(|ao| ao.quality_level.sample_counts()),
            viewport_pixels: camera.physical_viewport_size().map(|size| size.to_array()),
        });
    let mut draft = *requested;
    let mut save = false;
    let old_base = profile.base;
    egui::Window::new("Lighting quality")
        .anchor(egui::Align2::RIGHT_TOP, [-12., 12.])
        .default_width(300.)
        .default_open(false)
        .vscroll(true)
        .show(contexts.ctx_mut()?, |ui| {
            preset_picker(ui, &mut profile, &mut draft);
            let base = profile.baseline();
            toggle(ui, "Ambient occlusion", &mut draft.ambient_occlusion.enabled, base.ambient_occlusion.enabled);
            toggle(ui, "Contact shadows", &mut draft.contact_shadows.enabled, base.contact_shadows.enabled);
            ui.collapsing("Advanced", |ui| advanced(ui, &mut draft, base));
            let custom = draft != base;
            let reset = egui::Button::new(format!("Reset to {}", profile.base.name()));
            if ui.add_enabled(custom, reset).clicked() {
                draft = base;
            }
            ui.collapsing("Applied to main camera", |ui| {
                if let Some(observed) = observation {
                    show_observation(ui, observed);
                } else {
                    ui.label("Waiting for camera configuration");
                }
            });
            save = ui.button("Save lighting quality").clicked();
            if profile.explicit_config {
                ui.label("The viewer config sets lighting at launch. Remove its lighting block to reopen the saved choice.");
            }
            if !message.is_empty() {
                ui.label(message.as_str());
            }
        });
    let edited = draft != *requested;
    if edited || old_base != profile.base {
        requested.set_if_neq(draft);
        *message = "Unsaved lighting changes".into();
    }
    if save {
        // A change and a save can arrive together before the camera has been updated.
        let applied = observation.filter(|_| !edited);
        *message = match save_profile(&editor.directory, &profile, draft, applied) {
            Ok(()) => format!("Saved {PROFILE_KEY}"),
            Err(error) => format!("Save failed · {error}"),
        };
    }
    Ok(())
}

fn preset_picker(ui: &mut egui::Ui, profile: &mut QualityProfile, draft: &mut LightingSettings) {
    let custom = *draft != profile.baseline();
    let title = if custom {
        format!("Custom · {}", profile.base.name())
    } else {
        profile.base.name().to_owned()
    };
    egui::ComboBox::from_label("Preset (provisional)")
        .selected_text(title)
        .show_ui(ui, |ui| {
            for preset in Preset::ALL {
                let selected = !custom && profile.base == preset;
                if ui.selectable_label(selected, preset.name()).clicked() {
                    profile.base = preset;
                    *draft = profile.baseline();
                }
            }
        });
}

fn toggle(ui: &mut egui::Ui, label: &str, value: &mut bool, base: bool) {
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(value, label);
        reset_field(ui, value, base);
    });
}

fn advanced(ui: &mut egui::Ui, draft: &mut LightingSettings, base: LightingSettings) {
    let ao = &mut draft.ambient_occlusion;
    let contact = &mut draft.contact_shadows;
    field(
        ui,
        "VBAO sampling",
        &mut ao.quality,
        base.ambient_occlusion.quality,
        |ui, current| {
            egui::ComboBox::from_id_salt("ao sampling")
                .selected_text(format!("{current:?}"))
                .show_ui(ui, |ui| {
                    use AmbientOcclusionQuality::*;
                    for quality in [Low, Medium, High, Ultra] {
                        ui.selectable_value(current, quality, format!("{quality:?}"));
                    }
                });
        },
    );
    field(
        ui,
        "VBAO resolution",
        &mut ao.resolution,
        base.ambient_occlusion.resolution,
        |ui, current| {
            egui::ComboBox::from_id_salt("ao resolution")
                .selected_text(format!("{current:?}"))
                .show_ui(ui, |ui| {
                    ui.selectable_value(current, AmbientOcclusionResolution::Full, "Full");
                    ui.selectable_value(current, AmbientOcclusionResolution::Half, "Half");
                });
        },
    );
    meters(
        ui,
        "AO radius",
        &mut ao.radius_meters,
        base.ambient_occlusion.radius_meters,
        f32::MAX,
    );
    meters(
        ui,
        "AO thickness",
        &mut ao.thickness_meters,
        base.ambient_occlusion.thickness_meters,
        f32::MAX,
    );
    field(
        ui,
        "Contact steps",
        &mut contact.linear_steps,
        base.contact_shadows.linear_steps,
        |ui, value| {
            ui.add(egui::DragValue::new(value).range(2..=64).speed(0.1));
        },
    );
    meters(
        ui,
        "Contact length",
        &mut contact.length_meters,
        base.contact_shadows.length_meters,
        2.,
    );
    meters(
        ui,
        "Contact thickness",
        &mut contact.thickness_meters,
        base.contact_shadows.thickness_meters,
        f32::MAX,
    );
}

fn reset_field<T: Copy + PartialEq + Debug>(ui: &mut egui::Ui, value: &mut T, base: T) {
    if *value != base && ui.small_button(format!("Reset · {base:?}")).clicked() {
        *value = base;
    }
}

fn field<T: Copy + PartialEq + Debug>(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut T,
    base: T,
    edit: impl FnOnce(&mut egui::Ui, &mut T),
) {
    ui.push_id(label, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(label);
            edit(ui, value);
            reset_field(ui, value, base);
        })
    });
}

fn meters(ui: &mut egui::Ui, label: &str, value: &mut f32, base: f32, max: f32) {
    field(ui, label, value, base, |ui, v| {
        ui.add(
            egui::DragValue::new(v)
                .range(f32::from_bits(1)..=max)
                .speed(0.01)
                .suffix(" m"),
        );
    });
}

fn show_observation(ui: &mut egui::Ui, observed: Observation) {
    if let Some([w, h]) = observed.viewport_pixels {
        ui.label(format!("Viewport {w} × {h} px"));
    }
    ui.label(format!("MSAA samples {}", observed.msaa_samples));
    if let Some((slices, samples)) = observed.vbao_slice_samples {
        ui.label(format!(
            "VBAO · {slices} slices · {samples} samples per side"
        ));
    }
    match observed.camera.ambient_occlusion {
        AppliedAmbientOcclusion::Disabled => ui.label("Ambient occlusion off"),
        AppliedAmbientOcclusion::UnsupportedDevice => ui.label("VBAO unavailable on this device"),
        AppliedAmbientOcclusion::Multisampled => ui.label("VBAO requires single-sample rendering"),
        AppliedAmbientOcclusion::Vbao(ao) => ui.label(format!(
            "VBAO {:?} · {:?} resolution · radius {} m · thickness {} m",
            ao.quality, ao.resolution, ao.radius_meters, ao.thickness_meters
        )),
    };
    match observed.camera.contact_shadows {
        AppliedContactShadows::Disabled => ui.label("Contact shadows off"),
        AppliedContactShadows::UnsupportedDevice => {
            ui.label("Contact shadows unavailable without a render device")
        }
        AppliedContactShadows::Enabled(contact) => ui.label(format!(
            "Contact shadows · {} steps · {} m · thickness {} m",
            contact.linear_steps, contact.length_meters, contact.thickness_meters
        )),
    };
}

fn save_profile(
    directory: &Path,
    profile: &QualityProfile,
    requested: LightingSettings,
    observation: Option<Observation>,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let record = profile.record(requested, observation)?;
    publish_record(&directory.join(PROFILE_KEY), |writer| {
        serde_json::to_writer_pretty(&mut *writer, &record)?;
        writer.write_all(b"\n")?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::lighting::{AppliedAmbientOcclusion, AppliedLighting};
    use mundus_vfs::{Mount, Vfs};
    use std::fs;

    #[test]
    fn editor_save_reopens_custom_from_loose_and_packed_vfs() {
        let temp = tempfile::tempdir().unwrap();
        let edit = temp.path().join("edit");
        fs::create_dir(&edit).unwrap();
        let empty = Vfs::new(vec![]);
        let (mut profile, original) = QualityProfile::open(&empty, Some(&edit), None).unwrap();
        assert_eq!(original, LightingSettings::default());
        profile.base = Preset::Balanced;
        let mut requested = profile.baseline();
        requested.ambient_occlusion.resolution = AmbientOcclusionResolution::Half;
        requested.contact_shadows.linear_steps = 21;
        let observed = Observation {
            camera: AppliedLighting {
                ambient_occlusion: AppliedAmbientOcclusion::UnsupportedDevice,
                contact_shadows: AppliedContactShadows::Enabled(requested.contact_shadows),
            },
            viewport_pixels: Some([1280, 720]),
            msaa_samples: 1,
            vbao_slice_samples: None,
        };
        save_profile(&edit, &profile, requested, Some(observed)).unwrap();
        let saved = fs::read(edit.join(PROFILE_KEY)).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(json["base"], "balanced");
        assert_eq!(json["custom"]["ambient_occlusion"]["resolution"], "half");
        assert_eq!(json["custom"]["contact_shadows"]["linear_steps"], 21);
        assert_eq!(
            json["last_applied"]["camera"]["ambient_occlusion"],
            "unsupported_device"
        );
        assert!(!edit.join(mundus_world::USER_LAYER_KEY).exists());
        let (reopened, loaded) = QualityProfile::open(&empty, Some(&edit), None).unwrap();
        assert_eq!(reopened.base, Preset::Balanced);
        assert_eq!(loaded, requested);
        assert!(loaded.ambient_occlusion.enabled);
        let loose = Vfs::new(vec![Mount::loose(&edit).unwrap()]);
        let packed = temp.path().join("pack");
        mundus_vfs::publish(&loose, &packed).unwrap();
        let pack = Vfs::new(vec![Mount::packed(&packed).unwrap()]);
        let (packed_profile, packed_values) = QualityProfile::open(&pack, None, None).unwrap();
        assert_eq!(packed_values, requested);
        assert_eq!(packed_profile.base, Preset::Balanced);
        let (forced, effective_requested) =
            QualityProfile::open(&pack, None, Some(original)).unwrap();
        assert!(forced.explicit_config);
        assert_eq!(effective_requested, original);
        // Invalid edits never replace the prior file. A reset serializes the
        // preset reference, allowing later changes to the mounted catalog.
        requested.contact_shadows.length_meters = f32::NAN;
        assert!(save_profile(&edit, &profile, requested, None).is_err());
        assert_eq!(fs::read(edit.join(PROFILE_KEY)).unwrap(), saved);
        save_profile(&edit, &profile, profile.baseline(), None).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(edit.join(PROFILE_KEY)).unwrap()).unwrap();
        assert!(json.get("custom").is_none());
        assert!(!json.as_object().unwrap().contains_key("last_applied"));
        let (_, current) = QualityProfile::open(&pack, Some(&edit), None).unwrap();
        assert_eq!(current, profile.baseline());
        let runtime = Vfs::new(vec![
            Mount::packed(&packed).unwrap(),
            Mount::loose(&edit).unwrap(),
        ]);
        let (_, current) = QualityProfile::open(&runtime, None, None).unwrap();
        assert_eq!(current, profile.baseline());
    }

    #[test]
    fn mounted_catalog_controls_values_and_unknown_versions_fail() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::create_dir(dir.join("settings")).unwrap();
        fs::write(dir.join("settings/lighting-presets.json"), r#"{
            "version":1, "low":{}, "balanced":{"contact_shadows":{"enabled":true,"linear_steps":37}}, "high":{}
        }"#).unwrap();
        fs::write(dir.join(PROFILE_KEY), r#"{"version":1,"base":"balanced"}"#).unwrap();
        let loose = Vfs::new(vec![Mount::loose(dir).unwrap()]);
        let (_, requested) = QualityProfile::open(&loose, None, None).unwrap();
        assert_eq!(requested.contact_shadows.linear_steps, 37);
        for bad in [
            r#"{"version":0,"base":"balanced"}"#,
            r#"{"version":2,"base":"balanced"}"#,
            r#"{"version":1,"base":"ultra"}"#,
            r#"{"version":1,"base":"high","custom":{"contact_shadows":{"length_meters":3.0}}}"#,
            r#"{"version":1,"base":"high","custom":[]}"#,
        ] {
            fs::write(dir.join(PROFILE_KEY), bad).unwrap();
            assert!(QualityProfile::open(&loose, None, None).is_err(), "{bad}");
        }
    }
}
