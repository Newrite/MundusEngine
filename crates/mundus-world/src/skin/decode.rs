use std::{fmt, marker::PhantomData};

use serde::{
    Deserialize, Deserializer,
    de::{DeserializeSeed, Error, MapAccess, SeqAccess, Visitor},
};

use super::{SkinPlayback, SkinRig, WorldError, invalid};

const MAX_PALETTE_JOINTS: usize = u16::MAX as usize + 1;

impl SkinRig {
    pub(crate) fn decode_mesh(bytes: &[u8], joint_count: u32) -> Result<Self, WorldError> {
        let joint_count = usize::try_from(joint_count)
            .ok()
            .filter(|count| (1..=MAX_PALETTE_JOINTS).contains(count))
            .ok_or_else(|| invalid("skin joint count outside the u16 palette"))?;
        let mut json = serde_json::Deserializer::from_slice(bytes);
        let rig = RigSeed(joint_count)
            .deserialize(&mut json)
            .and_then(|rig| {
                json.end()?;
                Ok(rig)
            })
            .map_err(|source| WorldError::Json {
                record: "mesh rig",
                source,
            })?;
        if rig.joints.len() != joint_count {
            return Err(invalid("mesh rig joint count differs from descriptor"));
        }
        Ok(rig)
    }
}

impl<'de> Deserialize<'de> for SkinRig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        RigSeed(MAX_PALETTE_JOINTS).deserialize(deserializer)
    }
}

struct RigSeed(usize);

impl RigSeed {
    fn joints(&self) -> PaletteSequence<super::SkinJoint> {
        PaletteSequence::new(self.0, "mesh rig joint count exceeds palette limit")
    }

    fn tracks(&self) -> PaletteSequence<super::RotationTrack> {
        PaletteSequence::new(self.0, "mesh rig track count exceeds palette limit")
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum RigField {
    Joints,
    Duration,
    Tracks,
    Playback,
}

impl<'de> DeserializeSeed<'de> for RigSeed {
    type Value = SkinRig;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<SkinRig, D::Error> {
        deserializer.deserialize_struct(
            "SkinRig",
            &["joints", "duration", "tracks", "playback"],
            self,
        )
    }
}

impl<'de> Visitor<'de> for RigSeed {
    type Value = SkinRig;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a skin rig")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<SkinRig, M::Error> {
        let (mut joints, mut duration, mut tracks, mut playback) = (None, None, None, None);
        while let Some(field) = map.next_key()? {
            match field {
                RigField::Joints if joints.is_none() => {
                    joints = Some(map.next_value_seed(self.joints())?)
                }
                RigField::Duration if duration.is_none() => duration = Some(map.next_value()?),
                RigField::Tracks if tracks.is_none() => {
                    tracks = Some(map.next_value_seed(self.tracks())?)
                }
                RigField::Playback if playback.is_none() => playback = Some(map.next_value()?),
                RigField::Joints => return Err(M::Error::duplicate_field("joints")),
                RigField::Duration => return Err(M::Error::duplicate_field("duration")),
                RigField::Tracks => return Err(M::Error::duplicate_field("tracks")),
                RigField::Playback => return Err(M::Error::duplicate_field("playback")),
            }
        }
        Ok(SkinRig {
            joints: joints.ok_or_else(|| M::Error::missing_field("joints"))?,
            duration: duration.ok_or_else(|| M::Error::missing_field("duration"))?,
            tracks: tracks.ok_or_else(|| M::Error::missing_field("tracks"))?,
            playback: playback.unwrap_or_default(),
        })
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<SkinRig, S::Error> {
        Ok(SkinRig {
            joints: seq
                .next_element_seed(self.joints())?
                .ok_or_else(|| S::Error::invalid_length(0, &self))?,
            duration: seq
                .next_element()?
                .ok_or_else(|| S::Error::invalid_length(1, &self))?,
            tracks: seq
                .next_element_seed(self.tracks())?
                .ok_or_else(|| S::Error::invalid_length(2, &self))?,
            playback: seq.next_element()?.unwrap_or_default(),
        })
    }
}

struct PaletteSequence<T> {
    limit: usize,
    excess: &'static str,
    item: PhantomData<T>,
}

impl<T> PaletteSequence<T> {
    fn new(limit: usize, excess: &'static str) -> Self {
        Self {
            limit,
            excess,
            item: PhantomData,
        }
    }
}

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for PaletteSequence<T> {
    type Value = Vec<T>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Vec<T>, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for PaletteSequence<T> {
    type Value = Vec<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "an array with at most {} palette entries", self.limit)
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Vec<T>, S::Error> {
        let mut entries = Vec::new();
        while entries.len() < self.limit {
            let Some(entry) = seq.next_element()? else {
                return Ok(entries);
            };
            entries.try_reserve(1).map_err(S::Error::custom)?;
            entries.push(entry);
        }
        // Detect another element without decoding it or reserving its storage.
        seq.next_element_seed(RejectExcess(self.excess))?;
        Ok(entries)
    }
}

struct RejectExcess(&'static str);

impl<'de> DeserializeSeed<'de> for RejectExcess {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, _: D) -> Result<(), D::Error> {
        Err(D::Error::custom(self.0))
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum PlaybackMode {
    Synchronized,
    Spread,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaybackFields {
    mode: PlaybackMode,
    #[serde(default, deserialize_with = "deserialize_seed_value")]
    seed: Option<u64>,
}

fn deserialize_seed_value<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    u64::deserialize(deserializer).map(Some)
}

impl<'de> Deserialize<'de> for SkinPlayback {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Fixed, typed fields keep the tag order independent without buffering content.
        let PlaybackFields { mode, seed } = PlaybackFields::deserialize(deserializer)?;
        match (mode, seed) {
            (PlaybackMode::Synchronized, None) => Ok(Self::Synchronized),
            (PlaybackMode::Spread, Some(seed)) => Ok(Self::Spread { seed }),
            (PlaybackMode::Synchronized, Some(_)) => {
                Err(D::Error::unknown_field("seed", &["mode"]))
            }
            (PlaybackMode::Spread, None) => Err(D::Error::missing_field("seed")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOINT: &str = "[null,[[0,0,0],[0,0,0,1]]]";
    const TRACK: &str = "[0,[[0,[0,0,0,1]],[1,[0,0,0,1]]]]";

    #[test]
    fn mesh_rig_stops_before_decoding_an_extra_joint_or_track() {
        for (name, item, error) in [
            ("joints", JOINT, "joint count exceeds palette limit"),
            ("tracks", TRACK, "track count exceeds palette limit"),
        ] {
            let repeated = format!(
                r#"{{"{name}":[{item},{}]}}"#,
                "[0,[]],".repeat(4096) + "[0,[]]"
            );
            let truncated = format!(r#"{{"{name}":[{item},{{"#);
            for json in [repeated, truncated] {
                let failure = SkinRig::decode_mesh(json.as_bytes(), 1).unwrap_err();
                assert!(failure.to_string().contains(error), "{failure}");
            }
        }
        let incomplete = br#"{"joints":[],"duration":1,"tracks":[]}"#;
        let failure = SkinRig::decode_mesh(incomplete, 1).unwrap_err();
        assert!(
            failure
                .to_string()
                .contains("joint count differs from descriptor")
        );
    }

    #[test]
    fn named_and_positional_rigs_keep_playback_forms_and_defaults() {
        let sources = [
            (
                format!(r#"{{"tracks":[{TRACK}],"duration":1,"joints":[{JOINT}]}}"#),
                SkinPlayback::Synchronized,
            ),
            (
                format!(r#"[[{JOINT}],1,[{TRACK}],["synchronized"]]"#),
                SkinPlayback::Synchronized,
            ),
            (
                format!(
                    r#"{{"playback":{{"seed":23,"mode":"spread"}},"joints":[{JOINT}],"duration":1,"tracks":[{TRACK}]}}"#
                ),
                SkinPlayback::Spread { seed: 23 },
            ),
            (
                format!(r#"[[{JOINT}],1,[{TRACK}],["spread",23]]"#),
                SkinPlayback::Spread { seed: 23 },
            ),
        ];
        for (json, playback) in sources {
            let rig = SkinRig::decode_mesh(json.as_bytes(), 1).unwrap();
            assert_eq!(rig.playback, playback);
            rig.inverse_bindposes().unwrap();
            let serialized = serde_json::to_vec(&rig).unwrap();
            assert_eq!(serde_json::from_slice::<SkinRig>(&serialized).unwrap(), rig);
            assert_eq!(SkinRig::decode_mesh(&serialized, 1).unwrap(), rig);
        }
    }

    #[test]
    fn playback_denies_unknown_fields_before_decoding_their_values() {
        for mode in ["synchronized", "spread"] {
            let playback = format!(r#"{{"mode":"{mode}","extra":[[["#);
            let error = serde_json::from_str::<SkinPlayback>(&playback).unwrap_err();
            assert!(
                error.to_string().contains("unknown field `extra`"),
                "{error}"
            );
        }
        for malformed in [
            r#"{"seed":null,"mode":"spread"}"#,
            r#"{"mode":"spread"}"#,
            r#"{"mode":"synchronized","seed":0}"#,
            r#"{"mode":"spread","seed":0,"seed":1}"#,
            r#"["synchronized",1]"#,
        ] {
            assert!(
                serde_json::from_str::<SkinPlayback>(malformed).is_err(),
                "{malformed}"
            );
        }
    }
}
