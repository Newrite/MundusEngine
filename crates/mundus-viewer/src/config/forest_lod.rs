//! Main-eye regional canopy distances resolved independently of spatial LOD.
use bevy::prelude::Resource;
use mundus_world::{
    WorldError,
    hlod::{
        HlodLevel,
        selection::{HlodDistanceBand, HlodDistanceBands},
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Default, Deserialize, Resource)]
#[serde(try_from = "Overrides")]
pub(crate) struct RegionalLodOverrides([Option<HlodDistanceBand>; 3]);

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Overrides {
    #[serde(deserialize_with = "super::optional_object")]
    cell_256: Option<Band>,
    #[serde(deserialize_with = "super::optional_object")]
    cell_512: Option<Band>,
    #[serde(deserialize_with = "super::optional_object")]
    cell_1024: Option<Band>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Band {
    enter_meters: f64,
    exit_meters: f64,
}

impl TryFrom<Overrides> for RegionalLodOverrides {
    type Error = WorldError;

    fn try_from(value: Overrides) -> Result<Self, Self::Error> {
        let band = |band: Option<Band>| {
            band.map(|b| {
                HlodDistanceBand::new(b.enter_meters, b.exit_meters, b.enter_meters, b.exit_meters)
            })
            .transpose()
        };
        Ok(Self([
            band(value.cell_256)?,
            band(value.cell_512)?,
            band(value.cell_1024)?,
        ]))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RegionalLodBands([HlodDistanceBand; 3]);

impl RegionalLodOverrides {
    pub(crate) fn resolve(self, spatial: HlodDistanceBands) -> RegionalLodBands {
        RegionalLodBands(std::array::from_fn(|i| {
            self.0[i].unwrap_or_else(|| spatial.band(HlodLevel::ALL[i + 1]))
        }))
    }
}

impl RegionalLodBands {
    pub(crate) fn band(self, level: HlodLevel) -> Option<HlodDistanceBand> {
        match level {
            HlodLevel::Cell128 => None,
            HlodLevel::Cell256 => Some(self.0[0]),
            HlodLevel::Cell512 => Some(self.0[1]),
            HlodLevel::Cell1024 => Some(self.0[2]),
        }
    }

    pub(crate) fn coarse(self) -> HlodDistanceBand {
        self.0[2]
    }

    pub(crate) fn metadata(self, spatial: HlodDistanceBands) -> Value {
        let regional = |level| {
            let band = self.band(level).expect("regional level");
            json!({ "enter_meters": band.enter_meters(), "exit_meters": band.exit_meters() })
        };
        json!({
            "spatial": {
                "cell_128": spatial.band(HlodLevel::Cell128),
                "cell_256": spatial.band(HlodLevel::Cell256),
                "cell_512": spatial.band(HlodLevel::Cell512),
                "cell_1024": spatial.band(HlodLevel::Cell1024),
            },
            "regional": {
                "cell_256": regional(HlodLevel::Cell256),
                "cell_512": regional(HlodLevel::Cell512),
                "cell_1024": regional(HlodLevel::Cell1024),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Overrides as ViewerOverrides;
    use mundus_world::hlod::selection::HlodDistance;

    #[test]
    fn forest_regional_lod_overrides_one_band_and_preserves_other_bands() {
        let spatial = HlodDistanceBands::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-spatial-bands.json"
        ))
        .unwrap();
        let settings = ViewerOverrides::from_json(
            br#"{"main_forest_regional_lod":{"cell_256":{"enter_meters":500,"exit_meters":475}}}"#,
        )
        .unwrap()
        .resolve(None, false, false)
        .unwrap();
        let regional = settings.main_forest_regional_lod.resolve(spatial);
        let distance = HlodDistance::from_meters(500.).unwrap();
        assert!(
            regional
                .band(HlodLevel::Cell256)
                .unwrap()
                .wants_proxy(distance, false)
        );
        assert!(
            !spatial
                .band(HlodLevel::Cell256)
                .wants_proxy(distance, false)
        );
        assert_eq!(
            regional.band(HlodLevel::Cell512),
            Some(spatial.band(HlodLevel::Cell512))
        );
        assert_eq!(regional.coarse(), spatial.band(HlodLevel::Cell1024));
        let metadata = regional.metadata(spatial);
        assert_eq!(
            metadata["regional"]["cell_256"]["enter_meters"].as_f64(),
            Some(500.0)
        );
        assert_eq!(
            metadata["spatial"]["cell_256"]["enter_meters"].as_f64(),
            Some(600.0)
        );
    }

    #[test]
    fn forest_regional_lod_rejects_incomplete_invalid_and_unknown_bands() {
        for value in [
            r#"{"cell_256":{"enter_meters":550}}"#,
            r#"{"cell_256":{"enter_meters":550,"exit_meters":550}}"#,
            r#"{"cell_512":{"enter_meters":1,"exit_meters":-1}}"#,
            r#"{"cell_1024":{"enter_meters":1e309,"exit_meters":0}}"#,
            r#"{"cell_256":null}"#,
            r#"{"cell_128":{"enter_meters":250,"exit_meters":225}}"#,
        ] {
            assert!(
                serde_json::from_str::<RegionalLodOverrides>(value).is_err(),
                "{value}"
            );
        }
    }
}
