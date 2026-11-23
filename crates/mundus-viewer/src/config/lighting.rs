use bevy::prelude::Resource;
use serde::{Deserialize, Serialize};

use super::object;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Resource)]
#[serde(default, deny_unknown_fields)]
pub struct LightingSettings {
    #[serde(
        default,
        deserialize_with = "super::specified",
        skip_serializing_if = "Option::is_none"
    )]
    pub raster_shadow_filter: Option<RasterShadowFilter>,
    #[serde(deserialize_with = "object")]
    pub ambient_occlusion: AmbientOcclusionSettings,
    #[serde(deserialize_with = "object")]
    pub contact_shadows: ContactShadowSettings,
    #[serde(deserialize_with = "object")]
    pub volumetric_fog: VolumetricFogSettings,
}

/// Raster shadow receiver filter for the main view.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum RasterShadowFilter {
    Gaussian,
    #[serde(rename = "hardware_2x2")]
    Hardware2x2,
}

impl RasterShadowFilter {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Gaussian => "Gaussian",
            Self::Hardware2x2 => "Hardware 2×2",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AmbientOcclusionSettings {
    pub enabled: bool,
    pub quality: AmbientOcclusionQuality,
    pub resolution: AmbientOcclusionResolution,
    pub radius_meters: f32,
    pub thickness_meters: f32,
}

impl Default for AmbientOcclusionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            quality: AmbientOcclusionQuality::Low,
            resolution: AmbientOcclusionResolution::Full,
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

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AmbientOcclusionResolution {
    Full,
    Half,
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

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct VolumetricFogSettings {
    pub enabled: bool,
    pub resolution: VolumetricFogResolution,
    pub transparent_water: bool,
    pub local_light_budget: u8,
    pub steps: u32,
    pub distance_meters: f32,
    pub extinction_per_meter: f32,
    pub scattering_albedo: f32,
    pub anisotropy: f32,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum VolumetricFogResolution {
    #[default]
    Full,
    Half,
    Quarter,
}

impl VolumetricFogResolution {
    pub(crate) const fn tile_width(self) -> u32 {
        match self {
            Self::Full => 1,
            Self::Half => 2,
            Self::Quarter => 4,
        }
    }
}

impl Default for VolumetricFogSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            resolution: VolumetricFogResolution::Full,
            transparent_water: false,
            local_light_budget: 0,
            steps: 12,
            distance_meters: 180.0,
            extinction_per_meter: 0.003,
            scattering_albedo: 0.8,
            anisotropy: 0.35,
        }
    }
}

impl VolumetricFogSettings {
    fn validate(self) -> Result<(), &'static str> {
        if self.transparent_water && self.resolution == VolumetricFogResolution::Full {
            return Err(
                "lighting.volumetric_fog.transparent_water requires half or quarter resolution",
            );
        }
        if self.local_light_budget > 1 {
            return Err("lighting.volumetric_fog.local_light_budget must be 0 or 1");
        }
        if !(1..=64).contains(&self.steps) {
            return Err("lighting.volumetric_fog.steps must be between 1 and 64");
        }
        if !finite_positive(self.distance_meters) {
            return Err("lighting.volumetric_fog.distance_meters must be finite and positive");
        }
        if !(0.0..=1.0).contains(&self.extinction_per_meter) {
            return Err("lighting.volumetric_fog.extinction_per_meter must be between 0 and 1");
        }
        if !(0.0..=1.0).contains(&self.scattering_albedo) {
            return Err("lighting.volumetric_fog.scattering_albedo must be between 0 and 1");
        }
        if !(-0.95..=0.95).contains(&self.anisotropy) {
            return Err("lighting.volumetric_fog.anisotropy must be between -0.95 and 0.95");
        }
        Ok(())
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
        self.volumetric_fog.validate()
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raster_shadow_filter: Option<RasterShadowFilter>,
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

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Resource)]
#[serde(deny_unknown_fields)]
pub(crate) struct VolumetricFogCapabilities {
    pub full_resolution: bool,
    pub half_resolution: bool,
    pub transparent_water: bool,
    #[serde(default)]
    pub shadowed_sun: bool,
    #[serde(default)]
    pub shadowed_spot: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Resource)]
#[serde(deny_unknown_fields)]
pub(crate) struct VolumetricFogObservation {
    pub capabilities: VolumetricFogCapabilities,
    pub applied: AppliedVolumetricFog,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum AppliedVolumetricFog {
    #[default]
    Disabled,
    ZeroExtinction,
    UnsupportedDevice,
    UnsupportedView(FogViewRequirement),
    MissingSun,
    MultipleSuns,
    NoEligibleLight {
        sun: VolumetricSunLight,
        local_light: VolumetricLocalLight,
    },
    Active {
        settings: VolumetricFogSettings,
        march_pixels: Option<[u32; 2]>,
        water: VolumetricWaterPrefix,
        #[serde(default)]
        sun: VolumetricSunLight,
        local_light: VolumetricLocalLight,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FogViewRequirement {
    MainCamera,
    Active,
    Hdr,
    SingleSample,
    Perspective,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VolumetricWaterPrefix {
    Disabled,
    UnsupportedDevice,
    NoWater,
    IncompatiblePlanes,
    OtherTransparentMaterials,
    Active(f32),
}

impl VolumetricWaterPrefix {
    pub(crate) fn plane_height(self) -> Option<f32> {
        match self {
            Self::Active(height) => Some(height),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VolumetricLocalLight {
    Disabled,
    UnsupportedDevice,
    NoEligibleSpot,
    ShadowedSpot,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VolumetricSunLight {
    UnsupportedDevice,
    NoEligibleSun,
    MultipleSuns,
    // Older active observations required an authored sun.
    #[default]
    ShadowedSun,
}
