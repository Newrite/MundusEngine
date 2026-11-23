//! Optional GPU admission for the two existing incremental lighting producers.

use crate::config::{LightingUpdateBudget, LightingUpdateMode};
use bevy::{
    app::SubApp, core_pipeline::schedule::camera_driver, diagnostic::FrameCount, prelude::*,
    render::renderer::RenderGraph,
};
use std::time::Duration;

mod tile_envelopes;
pub(crate) use tile_envelopes::{
    TILE_OWNER, TileEnvelopeCalibration, TileEnvelopeFloors, TilePass,
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, SystemSet)]
pub(crate) enum UpdateAdmission {
    Begin,
    PreviewTiles,
}

pub(crate) fn install(render: &mut SubApp, budget: LightingUpdateBudget) {
    if budget.tile_envelope_calibration {
        render.init_resource::<TileEnvelopeCalibration>();
    }
    render
        .insert_resource(SharedUpdates {
            budget,
            first_frame: None,
            frame: 0,
            allowance: Allowance::default(),
        })
        .configure_sets(
            RenderGraph,
            (UpdateAdmission::Begin, UpdateAdmission::PreviewTiles)
                .chain()
                .before(camera_driver),
        )
        .add_systems(RenderGraph, begin.in_set(UpdateAdmission::Begin))
        .add_systems(RenderGraph, finish.after(camera_driver));
    info!(?budget, "lighting update experiment configured");
}

#[derive(Resource)]
pub(crate) struct SharedUpdates {
    budget: LightingUpdateBudget,
    first_frame: Option<u32>,
    frame: u32,
    allowance: Allowance,
}

fn begin(frame: Res<FrameCount>, mut updates: ResMut<SharedUpdates>) {
    let elapsed = frame
        .0
        .wrapping_sub(*updates.first_frame.get_or_insert(frame.0));
    let bootstrap = elapsed < updates.budget.bootstrap_frames.get();
    let envelope = if bootstrap {
        updates.budget.bootstrap
    } else {
        updates.budget.steady
    };
    let available = envelope
        .envelope_us
        .get()
        .saturating_sub(envelope.mandatory_reserve_us.get());
    let prefer_tile = updates.allowance.next_prefers_tile();
    updates.frame = frame.0;
    updates.allowance = Allowance {
        available: Duration::from_micros(available),
        prefer_tile,
        ..Default::default()
    };
    let overload_us = envelope
        .mandatory_reserve_us
        .get()
        .saturating_sub(envelope.envelope_us.get());
    if overload_us > 0 {
        warn!(
            app_frame = frame.0,
            bootstrap, overload_us, "lighting update mandatory reserve overload"
        );
    }
    info!(app_frame = frame.0, mode = ?updates.budget.mode, bootstrap, envelope_us = envelope.envelope_us.get(),
        mandatory_reserve_us = envelope.mandatory_reserve_us.get(), allowance_us = available,
        "lighting update frame allowance");
}

fn finish(updates: Res<SharedUpdates>) {
    let allowance = &updates.allowance;
    info!(
        app_frame = updates.frame,
        trace_min_us = micros(allowance.trace_min),
        trace_encoded_us = micros(allowance.trace_encoded),
        tile_min_us = micros(allowance.tile_min),
        tile_encoded_us = micros(allowance.tile_encoded),
        prefer_tile = allowance.prefer_tile,
        "lighting update frame charges"
    );
}

impl SharedUpdates {
    pub(crate) fn frame(&self) -> u32 {
        self.frame
    }

    pub(crate) fn cold_probe_cost(&self) -> Duration {
        Duration::from_micros(self.budget.cold_probe_us.get())
    }

    pub(crate) fn offer_tile(&mut self, generation: u64, tile: [i32; 2], minimum: Duration) {
        self.allowance.tile_min = minimum;
        info!(
            app_frame = self.frame,
            generation,
            tile_x = tile[0],
            tile_y = tile[1],
            minimum_us = micros(minimum),
            "lighting tile ready"
        );
    }

    pub(crate) fn trace_grant(&mut self, generation: u64, minimum: Duration) -> Duration {
        let grant = self.allowance.trace_grant(self.budget.mode, minimum);
        info!(
            app_frame = self.frame,
            generation,
            minimum_us = micros(minimum),
            grant_us = micros(grant),
            "lighting trace ready"
        );
        grant
    }

    pub(crate) fn charge_trace(&mut self, predicted: Duration) {
        self.allowance.trace_encoded = predicted;
    }

    pub(crate) fn tile_grant(&self) -> Duration {
        self.allowance.tile_grant(self.budget.mode)
    }

    pub(crate) fn charge_tiles(&mut self, predicted: Duration) {
        self.allowance.tile_encoded += predicted;
    }
}

#[derive(Default)]
struct Allowance {
    available: Duration,
    trace_min: Duration,
    trace_encoded: Duration,
    tile_min: Duration,
    tile_encoded: Duration,
    prefer_tile: bool,
    exclusive: bool,
}

impl Allowance {
    fn trace_grant(&mut self, mode: LightingUpdateMode, minimum: Duration) -> Duration {
        self.trace_min = minimum;
        if mode == LightingUpdateMode::Split {
            return self.available / 2;
        }
        if self.tile_min.is_zero() || self.tile_min > self.available || minimum > self.available {
            return self.available;
        }
        let after_tile = self.available - self.tile_min;
        self.exclusive = minimum > after_tile;
        if self.exclusive && !self.prefer_tile {
            return self.available;
        }
        after_tile
    }

    fn tile_grant(&self, mode: LightingUpdateMode) -> Duration {
        let limit = if mode == LightingUpdateMode::Split {
            self.available - self.available / 2
        } else {
            self.available - self.trace_encoded
        };
        limit - self.tile_encoded
    }

    fn next_prefers_tile(&self) -> bool {
        if self.exclusive && self.trace_encoded.is_zero() != self.tile_encoded.is_zero() {
            return !self.trace_encoded.is_zero();
        }
        self.prefer_tile
    }
}

pub(crate) fn micros(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowance(available: u64, tile: u64, prefer_tile: bool) -> Allowance {
        Allowance {
            available: Duration::from_micros(available),
            tile_min: Duration::from_micros(tile),
            prefer_tile,
            ..Default::default()
        }
    }

    #[test]
    fn pooled_lends_the_idle_share_and_split_preserves_it() {
        let us = Duration::from_micros;
        let mut trace_only = allowance(100, 0, false);
        assert_eq!(
            trace_only.trace_grant(LightingUpdateMode::Split, us(20)),
            us(50)
        );
        assert_eq!(
            trace_only.trace_grant(LightingUpdateMode::Pooled, us(20)),
            us(100)
        );
        let tiles_only = allowance(100, 20, true);
        assert_eq!(tiles_only.tile_grant(LightingUpdateMode::Split), us(50));
        assert_eq!(tiles_only.tile_grant(LightingUpdateMode::Pooled), us(100));
    }

    #[test]
    fn pooled_reserves_both_minima_when_possible_and_rotates_service_under_contention() {
        let us = Duration::from_micros;
        let pooled = LightingUpdateMode::Pooled;
        let mut both = allowance(100, 30, false);
        assert_eq!(both.trace_grant(pooled, us(40)), us(70));
        both.trace_encoded = us(60);
        assert_eq!(both.tile_grant(pooled), us(40));

        let mut contested = allowance(100, 70, false);
        assert_eq!(contested.trace_grant(pooled, us(70)), us(100));
        contested.trace_encoded = us(70);
        assert_eq!(contested.tile_grant(pooled), us(30));
        assert!(contested.next_prefers_tile());
        let mut next = allowance(100, 70, contested.next_prefers_tile());
        assert_eq!(next.trace_grant(pooled, us(70)), us(30));
        assert_eq!(next.tile_grant(pooled), us(100));
        next.tile_encoded = us(90);
        assert!(!next.next_prefers_tile());
    }

    #[test]
    fn an_infeasible_request_and_zero_headroom_hold_no_share() {
        let us = Duration::from_micros;
        let pooled = LightingUpdateMode::Pooled;
        let mut headroom = allowance(50, 51, true);
        assert_eq!(headroom.trace_grant(pooled, us(50)), us(50));
        let mut none = allowance(0, 10, true);
        assert_eq!(none.trace_grant(pooled, us(10)), Duration::ZERO);
        assert_eq!(none.tile_grant(pooled), Duration::ZERO);
    }
}
