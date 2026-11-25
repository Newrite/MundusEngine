//! Authored coarse directional caster qualification.

use std::{io, num::NonZeroUsize};

use mundus_vfs::{ResourceFingerprint, Vfs};
use serde::{Deserialize, Serialize};

use crate::{Record, WorldError, decode, invalid, resource_io};

const KEY: &str = "settings/opaque-coarse-shadow.json";
const RECORD_BYTES: u64 = 4096;

#[derive(Clone, Copy)]
pub struct CoarseOpaqueShadow {
    pub(super) policy: CoarseOpaqueShadowPolicy,
    pub(super) fingerprint: ResourceFingerprint,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CoarseOpaqueShadowPolicy {
    version: u32,
    pub min_texel_meters: f32,
    pub proposal_error_meters: f32,
    pub min_triangle_saving: f64,
    pub max_missing_coverage: f64,
    pub max_added_coverage: f64,
    pub max_depth_error_meters: f64,
    pub max_probe_pixels: NonZeroUsize,
    pub max_probe_work: NonZeroUsize,
}

impl Record for CoarseOpaqueShadowPolicy {
    const CURRENT_VERSION: u32 = 1;
    const NAME: &'static str = "coarse opaque shadow policy";

    fn version(&self) -> u32 {
        self.version
    }
}

impl CoarseOpaqueShadow {
    pub fn read_optional(vfs: &Vfs) -> Result<Option<Self>, WorldError> {
        let body = match vfs.resource_fingerprint(KEY, 0) {
            Ok(read) => read.fingerprint,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(resource_io(KEY, error)),
        };
        if body.len > RECORD_BYTES {
            return Err(WorldError::ReadGrant {
                key: KEY.into(),
                required_bytes: body.len,
                available_bytes: RECORD_BYTES,
            });
        }
        let bytes = super::read_range(vfs, KEY, body.len, 0..body.len, RECORD_BYTES)?;
        let policy: CoarseOpaqueShadowPolicy = decode(&bytes)?;
        let finite_positive = |value: f64| value.is_finite() && value > 0.0;
        if !finite_positive(f64::from(policy.min_texel_meters))
            || !finite_positive(f64::from(policy.proposal_error_meters))
            || f64::from(policy.proposal_error_meters) > f64::from(policy.min_texel_meters)
            || policy.min_triangle_saving <= 0.0
            || !(0.0..1.0).contains(&policy.min_triangle_saving)
            || !(0.0..1.0).contains(&policy.max_missing_coverage)
            || !(0.0..1.0).contains(&policy.max_added_coverage)
            || !finite_positive(policy.max_depth_error_meters)
            || policy.max_probe_work < policy.max_probe_pixels
        {
            return Err(invalid("invalid coarse opaque shadow qualification policy"));
        }
        Ok(Some(Self {
            policy,
            fingerprint: body,
        }))
    }
}
