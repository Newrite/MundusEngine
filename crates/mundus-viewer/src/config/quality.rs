//! Device-independent requested quality and the separately observed camera state.
use super::{
    lighting::{
        AppliedAmbientOcclusion, AppliedContactShadows, AppliedLighting, AppliedVolumetricFog,
        LightingSettings, VolumetricFogObservation,
    },
    object,
};
use bevy::prelude::Resource;
use mundus_vfs::{Mount, Vfs};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use std::{error::Error, io, path::Path};

pub(crate) const PROFILE_KEY: &str = "settings/lighting-quality.json";
const CATALOG_KEY: &str = "settings/lighting-presets.json";
const DEFAULT_CATALOG: &[u8] =
    include_bytes!("../../../../data/viewer-quality/settings/lighting-presets.json");

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Preset {
    Low,
    Balanced,
    High,
}

impl Preset {
    pub const ALL: [Self; 3] = [Self::Low, Self::Balanced, Self::High];
    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Balanced => "Balanced",
            Self::High => "High",
        }
    }
}

fn version_one<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<u32, D::Error> {
    let version = u32::deserialize(deserializer)?;
    if version != 1 {
        return Err(D::Error::custom(format!(
            "unsupported lighting record version {version}, expected 1"
        )));
    }
    Ok(version)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    #[serde(rename = "version", deserialize_with = "version_one")]
    _version: u32,
    #[serde(deserialize_with = "object")]
    low: LightingSettings,
    #[serde(deserialize_with = "object")]
    balanced: LightingSettings,
    #[serde(deserialize_with = "object")]
    high: LightingSettings,
}

impl Catalog {
    fn get(&self, preset: Preset) -> LightingSettings {
        match preset {
            Preset::Low => self.low,
            Preset::Balanced => self.balanced,
            Preset::High => self.high,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Observation {
    pub camera: AppliedLighting,
    pub viewport_pixels: Option<[u32; 2]>,
    pub msaa_samples: u32,
    /// Slice count and samples per side of the camera's VBAO component.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vbao_slice_samples: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volumetric_fog: Option<VolumetricFogObservation>,
}

impl Observation {
    fn validate(self) -> Result<()> {
        let mut applied = LightingSettings::default();
        if let AppliedAmbientOcclusion::Vbao(ao) = self.camera.ambient_occlusion {
            applied.ambient_occlusion = ao;
        }
        if let AppliedContactShadows::Enabled(contact) = self.camera.contact_shadows {
            applied.contact_shadows = contact;
        }
        if let Some(fog) = self.volumetric_fog
            && let AppliedVolumetricFog::Active { settings, .. } = fog.applied
        {
            applied.volumetric_fog = settings;
        }
        applied.validate()?;
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QualityRecord {
    #[serde(deserialize_with = "version_one")]
    version: u32,
    base: Preset,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::optional_object"
    )]
    custom: Option<LightingSettings>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::optional_object"
    )]
    last_applied: Option<Observation>,
}

impl QualityRecord {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let record: Self = parse(PROFILE_KEY, bytes)?;
        if let Some(settings) = record.custom {
            settings.validate()?;
        }
        if let Some(observation) = record.last_applied {
            observation.validate()?;
        }
        Ok(record)
    }
}

pub(super) fn parse<T: serde::de::DeserializeOwned>(key: &str, bytes: &[u8]) -> Result<T> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let record = object(&mut deserializer).map_err(|e| format!("invalid {key}: {e}"))?;
    deserializer
        .end()
        .map_err(|e| format!("invalid {key}: {e}"))?;
    Ok(record)
}

pub(super) fn optional(vfs: &Vfs, key: &str) -> io::Result<Option<Vec<u8>>> {
    match vfs.read(key) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// The only mutable requested settings are the existing LightingSettings resource.
/// The profile keeps the preset used for per-field reset and difference display.
#[derive(Resource)]
pub(crate) struct QualityProfile {
    catalog: Catalog,
    pub base: Preset,
    pub explicit_config: bool,
}

impl QualityProfile {
    pub fn open(
        vfs: &Vfs,
        editor: Option<&Path>,
        explicit: Option<LightingSettings>,
    ) -> Result<(Self, LightingSettings)> {
        let catalog = optional(vfs, CATALOG_KEY)?;
        let catalog: Catalog = parse(CATALOG_KEY, catalog.as_deref().unwrap_or(DEFAULT_CATALOG))?;
        for preset in Preset::ALL {
            catalog.get(preset).validate()?;
        }

        let user = editor
            .map(Mount::loose)
            .transpose()?
            .map(|mount| Vfs::new(vec![mount]));
        let user_record = user
            .as_ref()
            .map(|user| optional(user, PROFILE_KEY))
            .transpose()?
            .flatten();
        let record = match user_record {
            Some(record) => Some(record),
            None => optional(vfs, PROFILE_KEY)?,
        };
        let record = record.as_deref().map(QualityRecord::parse).transpose()?;
        let mut base = record.as_ref().map_or(Preset::Low, |r| r.base);
        let requested = if let Some(explicit) = explicit {
            explicit.validate()?;
            if let Some(exact) = Preset::ALL
                .into_iter()
                .find(|&p| catalog.get(p) == explicit)
            {
                base = exact;
            }
            explicit
        } else {
            record
                .and_then(|r| r.custom)
                .unwrap_or_else(|| catalog.get(base))
        };
        Ok((
            Self {
                catalog,
                base,
                explicit_config: explicit.is_some(),
            },
            requested,
        ))
    }

    pub fn baseline(&self) -> LightingSettings {
        self.settings_for(self.base)
    }

    pub fn settings_for(&self, preset: Preset) -> LightingSettings {
        self.catalog.get(preset)
    }

    pub fn record(
        &self,
        requested: LightingSettings,
        last_applied: Option<Observation>,
    ) -> Result<QualityRecord> {
        requested.validate()?;
        if let Some(observation) = last_applied {
            observation.validate()?;
        }
        Ok(QualityRecord {
            version: 1,
            base: self.base,
            custom: (requested != self.baseline()).then_some(requested),
            last_applied,
        })
    }
}
