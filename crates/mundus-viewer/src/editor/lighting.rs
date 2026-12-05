//! Live controls for the viewer profile; world authoring has a separate save owner.
pub(crate) mod proof;

use super::{Editor, publish_record};
use crate::{
    config::{
        lighting::{
            AmbientOcclusionQuality, AmbientOcclusionResolution, AppliedAmbientOcclusion,
            AppliedContactShadows, AppliedVolumetricFog, FogViewRequirement, LightingSettings,
            RasterShadowFilter, VolumetricFogObservation, VolumetricFogResolution,
            VolumetricFogSettings, VolumetricLocalLight, VolumetricSunLight, VolumetricWaterPrefix,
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
    fog: Option<Res<VolumetricFogObservation>>,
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
    let observation = cameras.single().ok().map(|(camera, msaa, effective, ao)| {
        observe(camera, msaa, effective, ao, fog.as_deref().copied())
    });
    let mut draft = *requested;
    let mut save = false;
    let mut base_preset = profile.base;
    egui::Window::new("Lighting quality")
        .anchor(egui::Align2::RIGHT_TOP, [-12., 12.])
        .default_width(300.)
        .default_open(false)
        .vscroll(true)
        .show(contexts.ctx_mut()?, |ui| {
            preset_picker(ui, &profile, &mut base_preset, &mut draft);
            let base = profile.settings_for(base_preset);
            toggle(ui, "Ambient occlusion", &mut draft.ambient_occlusion.enabled, base.ambient_occlusion.enabled);
            toggle(ui, "Contact shadows", &mut draft.contact_shadows.enabled, base.contact_shadows.enabled);
            toggle(ui, "Volumetric fog", &mut draft.volumetric_fog.enabled, base.volumetric_fog.enabled);
            ui.collapsing("Advanced", |ui| advanced(ui, &mut draft, base));
            let custom = draft != base;
            let reset = egui::Button::new(format!("Reset to {}", base_preset.name()));
            if ui.add_enabled(custom, reset).clicked() {
                draft = base;
            }
            ui.collapsing("Applied to main camera", |ui| {
                if let Some(observed) = observation {
                    show_observation(ui, observed);
                } else {
                    ui.label("Waiting for camera configuration");
                    if let Some(fog) = fog.as_deref() {
                        show_fog_observation(ui, *fog);
                    }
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
    let save = save.then_some((editor.directory.as_path(), observation));
    match apply_action(&mut profile, &mut requested, base_preset, draft, save) {
        Ok(Some(Action::Edited)) => *message = "Unsaved lighting changes".into(),
        Ok(Some(Action::Saved)) => *message = format!("Saved {PROFILE_KEY}"),
        Ok(None) => {}
        Err(error) => *message = error,
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Edited,
    Saved,
}

fn apply_action(
    profile: &mut ResMut<'_, QualityProfile>,
    requested: &mut ResMut<'_, LightingSettings>,
    base: Preset,
    draft: LightingSettings,
    save: Option<(&Path, Option<Observation>)>,
) -> Result<Option<Action>, String> {
    let edited = draft != **requested;
    let changed = edited || base != profile.base;
    if changed {
        draft
            .validate()
            .map_err(|error| format!("Invalid lighting change · {error}"))?;
        profile.base = base;
        requested.set_if_neq(draft);
    }
    if let Some((directory, observation)) = save {
        // A change and a save can arrive together before the camera has been updated.
        save_profile(directory, profile, draft, observation.filter(|_| !edited))
            .map_err(|error| format!("Save failed · {error}"))?;
        return Ok(Some(Action::Saved));
    }
    Ok(changed.then_some(Action::Edited))
}

fn observe(
    camera: &Camera,
    msaa: &Msaa,
    effective: &EffectiveLighting,
    ao: Option<&ScreenSpaceAmbientOcclusion>,
    fog: Option<VolumetricFogObservation>,
) -> Observation {
    Observation {
        camera: effective.applied,
        msaa_samples: msaa.samples(),
        vbao_slice_samples: ao.map(|ao| ao.quality_level.sample_counts()),
        viewport_pixels: camera.physical_viewport_size().map(|size| size.to_array()),
        volumetric_fog: fog,
    }
}

fn preset_picker(
    ui: &mut egui::Ui,
    profile: &QualityProfile,
    base: &mut Preset,
    draft: &mut LightingSettings,
) {
    let custom = *draft != profile.settings_for(*base);
    let title = if custom {
        format!("Custom · {}", base.name())
    } else {
        base.name().to_owned()
    };
    egui::ComboBox::from_label("Preset (provisional)")
        .selected_text(title)
        .show_ui(ui, |ui| {
            for preset in Preset::ALL {
                let selected = !custom && *base == preset;
                if ui.selectable_label(selected, preset.name()).clicked() {
                    *base = preset;
                    *draft = profile.settings_for(preset);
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
    ui.horizontal_wrapped(|ui| {
        egui::ComboBox::from_label("Main-view raster shadow filter")
            .selected_text(
                draft
                    .raster_shadow_filter
                    .map_or("Viewer default", RasterShadowFilter::label),
            )
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut draft.raster_shadow_filter, None, "Viewer default");
                for filter in [
                    RasterShadowFilter::Gaussian,
                    RasterShadowFilter::Hardware2x2,
                ] {
                    ui.selectable_value(
                        &mut draft.raster_shadow_filter,
                        Some(filter),
                        filter.label(),
                    );
                }
            });
        if draft.raster_shadow_filter != base.raster_shadow_filter
            && ui.small_button("Reset filter").clicked()
        {
            draft.raster_shadow_filter = base.raster_shadow_filter;
        }
    });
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
    ui.collapsing("Volumetric fog", |ui| {
        fog_advanced(ui, &mut draft.volumetric_fog, base.volumetric_fog);
    });
}

fn fog_advanced(ui: &mut egui::Ui, fog: &mut VolumetricFogSettings, base: VolumetricFogSettings) {
    let mut resolution = fog.resolution;
    field(
        ui,
        "Fog resolution",
        &mut resolution,
        base.resolution,
        |ui, value| {
            egui::ComboBox::from_id_salt("fog resolution")
                .selected_text(format!("{value:?}"))
                .show_ui(ui, |ui| {
                    ui.selectable_value(value, VolumetricFogResolution::Full, "Full");
                    ui.selectable_value(value, VolumetricFogResolution::Half, "Half");
                    ui.selectable_value(value, VolumetricFogResolution::Quarter, "Quarter");
                });
        },
    );
    if resolution != fog.resolution {
        fog.resolution = resolution;
        fog.transparent_water &= resolution != VolumetricFogResolution::Full;
    }
    toggle(
        ui,
        "Water fog prefix",
        &mut fog.transparent_water,
        base.transparent_water,
    );
    if fog.transparent_water && fog.resolution == VolumetricFogResolution::Full {
        fog.resolution = VolumetricFogResolution::Half;
    }
    field(ui, "Fog steps", &mut fog.steps, base.steps, |ui, value| {
        ui.add(egui::DragValue::new(value).range(1..=64).speed(0.1));
    });
    meters(
        ui,
        "Fog integration distance",
        &mut fog.distance_meters,
        base.distance_meters,
        f32::MAX,
    );
    field(
        ui,
        "Shadowed spot budget",
        &mut fog.local_light_budget,
        base.local_light_budget,
        |ui, value| {
            ui.add(egui::DragValue::new(value).range(0..=1).speed(0.1));
        },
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
    if let Some(filter) = observed.camera.raster_shadow_filter {
        ui.label(format!("Raster shadow filter · {}", filter.label()));
    }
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
    if let Some(fog) = observed.volumetric_fog {
        show_fog_observation(ui, fog);
    }
}

fn show_fog_observation(ui: &mut egui::Ui, fog: VolumetricFogObservation) {
    let caps = fog.capabilities;
    let support = |available| if available { "yes" } else { "no" };
    ui.label(format!(
        "Fog support · full {} · half/quarter {} · water prefix {}",
        support(caps.full_resolution),
        support(caps.half_resolution),
        support(caps.transparent_water)
    ));
    ui.label(format!(
        "Fog shadow support · sun {} · spotlight {}",
        support(caps.shadowed_sun),
        support(caps.shadowed_spot)
    ));
    use AppliedVolumetricFog::*;
    let status = match fog.applied {
        Disabled => "Volumetric fog off",
        ZeroExtinction => "Volumetric fog inactive at zero extinction",
        UnsupportedDevice => "The device cannot run the requested volumetric fog mode",
        UnsupportedView(requirement) => match requirement {
            FogViewRequirement::MainCamera => "Volumetric fog is waiting for the main camera",
            FogViewRequirement::Active => "Volumetric fog requires an active camera",
            FogViewRequirement::Hdr => "Volumetric fog requires HDR",
            FogViewRequirement::SingleSample => "Volumetric fog requires single-sample rendering",
            FogViewRequirement::Perspective => "Volumetric fog requires perspective projection",
        },
        MissingSun => "Sun-only volumetric fog needs an authored shadow-casting sun",
        MultipleSuns => "Volumetric fog supports one authored shadow-casting sun per view",
        NoEligibleLight { sun, local_light } => {
            show_fog_emitters(ui, sun, local_light);
            "Volumetric fog needs an eligible light in this view"
        }
        Active {
            settings,
            march_pixels,
            water,
            sun,
            local_light,
        } => {
            ui.label(format!(
                "Volumetric fog · {:?} resolution · {} steps · {} m",
                settings.resolution, settings.steps, settings.distance_meters
            ));
            if let Some([width, height]) = march_pixels {
                ui.label(format!("Fog march grid {width} × {height} px"));
            }
            ui.label(format!(
                "Medium · extinction {} m⁻¹ · albedo {} · anisotropy {}",
                settings.extinction_per_meter, settings.scattering_albedo, settings.anisotropy
            ));
            use VolumetricWaterPrefix as Water;
            ui.label(match water {
                Water::Disabled => "Water fog prefix off".into(),
                Water::UnsupportedDevice => "Water fog prefix unavailable on this device".into(),
                Water::NoWater => "Water fog prefix needs water in this view".into(),
                Water::IncompatiblePlanes => {
                    "Water fog prefix needs one shared horizontal plane".into()
                }
                Water::OtherTransparentMaterials => {
                    "Water fog prefix unavailable with other transparent materials in this view"
                        .into()
                }
                Water::Active(height) => format!("Water fog prefix · plane at {height} m"),
            });
            show_fog_emitters(ui, sun, local_light);
            return;
        }
    };
    ui.label(status);
}

fn show_fog_emitters(
    ui: &mut egui::Ui,
    sun: VolumetricSunLight,
    local_light: VolumetricLocalLight,
) {
    ui.label(match sun {
        VolumetricSunLight::UnsupportedDevice => "Sun shadows unavailable on this device",
        VolumetricSunLight::NoEligibleSun => "No eligible authored sun in this view",
        VolumetricSunLight::MultipleSuns => "Multiple eligible suns in this view",
        VolumetricSunLight::ShadowedSun => "Volumetric sun · 1 shadowed sun",
    });
    ui.label(match local_light {
        VolumetricLocalLight::Disabled => "Volumetric local spot off",
        VolumetricLocalLight::UnsupportedDevice => "Spotlight shadows unavailable on this device",
        VolumetricLocalLight::NoEligibleSpot => {
            "Volumetric local spot needs a visible authored shadowed spotlight"
        }
        VolumetricLocalLight::ShadowedSpot => {
            "Volumetric local spot · 1 eligible shadowed spotlight"
        }
    });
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
    use crate::config::lighting::{
        AppliedAmbientOcclusion, AppliedLighting, VolumetricFogCapabilities,
    };
    use mundus_vfs::{Mount, Vfs};
    use std::{ffi::OsString, fs};

    #[test]
    fn ao_capture_launch_uses_the_saved_profile_from_the_winning_mount() {
        let temp = tempfile::tempdir().unwrap();
        let loose = temp.path().join("saved");
        let packed = temp.path().join("packed");
        let override_dir = temp.path().join("override");
        let output = temp.path().join("visibility.ao");
        let empty = Vfs::new(vec![]);
        let (mut profile, _) = QualityProfile::open(&empty, None, None).unwrap();
        profile.base = Preset::Balanced;
        save_profile(&loose, &profile, profile.baseline(), None).unwrap();
        let saved = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
        mundus_vfs::publish(&saved, &packed).unwrap();
        profile.base = Preset::Low;
        save_profile(&override_dir, &profile, profile.baseline(), None).unwrap();

        let launch = |mounts: &[(&str, &Path)]| {
            let args = [
                OsString::from("--capture-spawn-ao"),
                output.clone().into_os_string(),
            ];
            let mounts = mounts
                .iter()
                .flat_map(|(flag, path)| [OsString::from(*flag), path.as_os_str().to_owned()]);
            crate::run(args.into_iter().chain(mounts).collect(), None).unwrap_err()
        };
        // Accepted settings reach the missing-world diagnostic before building
        // an app. Desktop startup forwards that diagnostic from its worker.
        for mounts in [
            &[("--loose", loose.as_path())][..],
            &[("--pack", packed.as_path())],
            &[
                ("--loose", override_dir.as_path()),
                ("--pack", packed.as_path()),
            ],
        ] {
            let error = launch(mounts);
            assert_eq!(error.to_string(), mundus_world::WORLD_INDEX_KEY);
        }
        let error = launch(&[("--pack", &packed), ("--loose", &override_dir)]);
        assert_eq!(
            error.to_string(),
            "--capture-spawn-ao requires lighting.ambient_occlusion.enabled"
        );
        assert!(!output.exists());
    }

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
        requested.raster_shadow_filter = Some(RasterShadowFilter::Hardware2x2);
        requested.ambient_occlusion.resolution = AmbientOcclusionResolution::Half;
        requested.contact_shadows.linear_steps = 21;
        requested.volumetric_fog = VolumetricFogSettings {
            enabled: true,
            resolution: VolumetricFogResolution::Half,
            transparent_water: true,
            local_light_budget: 1,
            steps: 20,
            distance_meters: 250.,
            ..default()
        };
        let observed = Observation {
            camera: AppliedLighting {
                raster_shadow_filter: requested.raster_shadow_filter,
                ambient_occlusion: AppliedAmbientOcclusion::UnsupportedDevice,
                contact_shadows: AppliedContactShadows::Enabled(requested.contact_shadows),
            },
            viewport_pixels: Some([1280, 720]),
            msaa_samples: 1,
            vbao_slice_samples: None,
            volumetric_fog: Some(VolumetricFogObservation {
                capabilities: VolumetricFogCapabilities {
                    full_resolution: true,
                    half_resolution: true,
                    transparent_water: false,
                    shadowed_sun: true,
                    shadowed_spot: true,
                },
                applied: AppliedVolumetricFog::Active {
                    settings: VolumetricFogSettings {
                        transparent_water: false,
                        local_light_budget: 0,
                        ..requested.volumetric_fog
                    },
                    march_pixels: Some([640, 360]),
                    water: VolumetricWaterPrefix::UnsupportedDevice,
                    sun: VolumetricSunLight::ShadowedSun,
                    local_light: VolumetricLocalLight::NoEligibleSpot,
                },
            }),
        };
        save_profile(&edit, &profile, requested, Some(observed)).unwrap();
        let saved = fs::read(edit.join(PROFILE_KEY)).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(json["base"], "balanced");
        assert_eq!(json["custom"]["raster_shadow_filter"], "hardware_2x2");
        assert_eq!(
            json["last_applied"]["camera"]["raster_shadow_filter"],
            "hardware_2x2"
        );
        let mut old_camera = json["last_applied"]["camera"].clone();
        old_camera
            .as_object_mut()
            .unwrap()
            .remove("raster_shadow_filter");
        let old_camera: AppliedLighting = serde_json::from_value(old_camera).unwrap();
        assert_eq!(old_camera.raster_shadow_filter, None);
        assert_eq!(json["custom"]["ambient_occlusion"]["resolution"], "half");
        assert_eq!(json["custom"]["contact_shadows"]["linear_steps"], 21);
        assert_eq!(json["custom"]["volumetric_fog"]["transparent_water"], true);
        let fog = &json["last_applied"]["volumetric_fog"]["applied"]["active"];
        assert_eq!(fog["settings"]["transparent_water"], false);
        assert_eq!(fog["settings"]["local_light_budget"], 0);
        assert_eq!(fog["water"], "unsupported_device");
        assert_eq!(fog["sun"], "shadowed_sun");
        assert_eq!(fog["local_light"], "no_eligible_spot");
        let mut earlier = json["last_applied"]["volumetric_fog"].clone();
        let capabilities = earlier["capabilities"].as_object_mut().unwrap();
        capabilities.remove("shadowed_sun");
        capabilities.remove("shadowed_spot");
        earlier["applied"]["active"]
            .as_object_mut()
            .unwrap()
            .remove("sun");
        let earlier: VolumetricFogObservation = serde_json::from_value(earlier).unwrap();
        assert_eq!(earlier.applied, observed.volumetric_fog.unwrap().applied);
        assert_eq!(
            json["last_applied"]["camera"]["ambient_occlusion"],
            "unsupported_device"
        );
        assert!(!edit.join(mundus_world::USER_LAYER_KEY).exists());
        let (reopened, loaded) = QualityProfile::open(&empty, Some(&edit), None).unwrap();
        assert_eq!(reopened.base, Preset::Balanced);
        assert_eq!(loaded, requested);
        assert!(loaded.ambient_occlusion.enabled);
        assert!(loaded.volumetric_fog.transparent_water);
        assert_eq!(loaded.volumetric_fog.local_light_budget, 1);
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
        for volumetric_fog in [
            VolumetricFogSettings {
                resolution: VolumetricFogResolution::Full,
                ..requested.volumetric_fog
            },
            VolumetricFogSettings {
                local_light_budget: 2,
                ..requested.volumetric_fog
            },
            VolumetricFogSettings {
                steps: 0,
                ..requested.volumetric_fog
            },
        ] {
            let invalid = LightingSettings {
                volumetric_fog,
                ..requested
            };
            assert!(save_profile(&edit, &profile, invalid, None).is_err());
            assert_eq!(fs::read(edit.join(PROFILE_KEY)).unwrap(), saved);
        }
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
        fs::write(
            dir.join("settings/lighting-presets.json"),
            r#"{
            "version":1, "low":{}, "balanced":{
                "contact_shadows":{"enabled":true,"linear_steps":37},
                "raster_shadow_filter":"hardware_2x2"
            }, "high":{}
        }"#,
        )
        .unwrap();
        fs::write(dir.join(PROFILE_KEY), r#"{"version":1,"base":"balanced"}"#).unwrap();
        let loose = Vfs::new(vec![Mount::loose(dir).unwrap()]);
        let (_, requested) = QualityProfile::open(&loose, None, None).unwrap();
        assert_eq!(requested.contact_shadows.linear_steps, 37);
        assert_eq!(
            requested.raster_shadow_filter,
            Some(RasterShadowFilter::Hardware2x2)
        );
        for bad in [
            r#"{"version":0,"base":"balanced"}"#,
            r#"{"version":2,"base":"balanced"}"#,
            r#"{"version":1,"base":"ultra"}"#,
            r#"{"version":1,"base":"high","custom":{"contact_shadows":{"length_meters":3.0}}}"#,
            r#"{"version":1,"base":"high","custom":[]}"#,
            r#"{"version":1,"base":"high","custom":{"raster_shadow_filter":"temporal"}}"#,
            r#"{"version":1,"base":"high","custom":{"raster_shadow_filter":null}}"#,
        ] {
            fs::write(dir.join(PROFILE_KEY), bad).unwrap();
            assert!(QualityProfile::open(&loose, None, None).is_err(), "{bad}");
        }
    }
}
