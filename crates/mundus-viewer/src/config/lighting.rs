use bevy::prelude::Resource;
use serde::{Deserialize, Serialize};

use super::object;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Resource)]
#[serde(default, deny_unknown_fields)]
pub struct LightingSettings {
    #[serde(deserialize_with = "object")]
    pub ambient_occlusion: AmbientOcclusionSettings,
    #[serde(deserialize_with = "object")]
    pub contact_shadows: ContactShadowSettings,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AmbientOcclusionSettings {
    pub enabled: bool,
    pub quality: AmbientOcclusionQuality,
    pub radius_meters: f32,
    pub thickness_meters: f32,
}

impl Default for AmbientOcclusionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            quality: AmbientOcclusionQuality::Low,
            radius_meters: 0.7285,
            thickness_meters: 0.25,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AmbientOcclusionQuality {
    Low,
    Medium,
    High,
    Ultra,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ContactShadowSettings {
    pub enabled: bool,
    pub linear_steps: u32,
    pub length_meters: f32,
    pub thickness_meters: f32,
}

impl Default for ContactShadowSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            linear_steps: 16,
            length_meters: 0.3,
            thickness_meters: 0.1,
        }
    }
}

impl LightingSettings {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        let ao = self.ambient_occlusion;
        let contact = self.contact_shadows;
        if !finite_positive(ao.radius_meters) {
            return Err("lighting.ambient_occlusion.radius_meters must be finite and positive");
        }
        if !finite_positive(ao.thickness_meters) {
            return Err("lighting.ambient_occlusion.thickness_meters must be finite and positive");
        }
        if !(2..=64).contains(&contact.linear_steps) {
            return Err("lighting.contact_shadows.linear_steps must be between 2 and 64");
        }
        if !finite_positive(contact.length_meters) || contact.length_meters > 2.0 {
            return Err("lighting.contact_shadows.length_meters must be positive and at most 2");
        }
        if !finite_positive(contact.thickness_meters) {
            return Err("lighting.contact_shadows.thickness_meters must be finite and positive");
        }
        Ok(())
    }
}

fn finite_positive(value: f32) -> bool {
    value.is_finite() && value > 0.0
}

/// Camera-side configuration after capability checks. A saved observation is
/// informational; the renderer resolves the requested values again on each device.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppliedLighting {
    pub ambient_occlusion: AppliedAmbientOcclusion,
    pub contact_shadows: AppliedContactShadows,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AppliedAmbientOcclusion {
    #[default]
    Disabled,
    UnsupportedDevice,
    Multisampled,
    Vbao(AmbientOcclusionSettings),
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AppliedContactShadows {
    #[default]
    Disabled,
    UnsupportedDevice,
    Enabled(ContactShadowSettings),
}
