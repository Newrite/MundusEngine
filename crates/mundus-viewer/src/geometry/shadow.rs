//! Low-priority geometry for the main exterior's last directional cascade.
//! No shadow-owned handle is visible to camera or portal LOD selection.
use super::*;
use crate::{
    Pilot,
    config::StaticShadowLod,
    render::{Surface, shadow_lod::within_error},
};
use bevy::{
    light::CascadeShadowConfig,
    light::Cascades,
    render::{occlusion_culling::OcclusionCulling, view::NoIndirectDrawing},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    Visible,
    Shadow,
}
impl Owner {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Shadow => "shadow",
        }
    }
}

#[derive(Default)]
pub(super) struct Prefetch {
    pub(super) budget: u64,
    error_texels: f32,
    slots: Vec<usize>,
    pub(super) wanted: BTreeMap<usize, usize>,
    pub(super) loaded: BTreeMap<usize, Loaded>,
    pub(super) loaded_bytes: u64,
    pub(super) failed: BTreeMap<usize, usize>,
    pub(super) admit: bool,
}

pub(crate) fn install(app: &mut App, policy: &StaticShadowLod) {
    if policy.prefetch_gpu_bytes == 0 {
        return;
    }
    let mut meshes = app.world_mut().resource_mut::<MeshStream>();
    meshes.shadow.slots = policy
        .mesh_ids
        .iter()
        .filter_map(|id| meshes.slots.get(id).copied())
        .filter(|&s| meshes.index.meshes[s].skin.is_none())
        .collect();
    meshes.shadow.budget = policy.prefetch_gpu_bytes;
    if meshes.shadow.slots.is_empty() {
        return;
    }
    meshes.shadow.error_texels = policy.max_error_texels;
    app.add_systems(
        Update,
        update_view
            .after(crate::stream::update_placement_demand)
            .before(super::update),
    );
}

type DirectView = (With<NoIndirectDrawing>, Without<OcclusionCulling>);

fn update_view(
    mut meshes: ResMut<MeshStream>,
    stream: Res<Stream>,
    demand: Res<PlacementDemand>,
    surface: Res<Surface>,
    pilot: Res<Pilot>,
    cameras: Query<&Camera, DirectView>,
    lights: Query<(&DirectionalLight, &CascadeShadowConfig, &Cascades)>,
) {
    let main = surface.main_camera;
    let texel = stream.exterior_sun(&pilot.space).and_then(|sun| {
        let (light, config, cascades) = lights.get(sun).ok()?;
        // Cascades are from the last completed PostUpdate; Bevy retains old
        // entries when a light is disabled. The render path checks again using
        // this frame's extracted cascade before performing any replacement.
        if !light.shadow_maps_enabled
            || config.bounds.len() <= 3
            || !cameras.get(main).ok()?.is_active
        {
            return None;
        }
        Some(cascades.cascades.get(&main)?.get(3)?.texel_size)
    });
    let meshes = &mut *meshes;
    let s = &mut meshes.shadow;
    s.admit = texel.is_some()
        && stream.loading().is_none()
        && stream.ready(&pilot.space)
        && surface
            .terrain_eye
            .as_ref()
            .is_none_or(|(space, _)| stream.ready(space));
    for &slot in &s.slots {
        let target = texel.and_then(|texel| {
            let pixels = demand.meshes.get(&slot)?.main?;
            if pixels == 0 || !stream.has_static_mesh_draw(&pilot.space, slot) {
                return None;
            }
            let asset = &meshes.index.meshes[slot];
            let source = projected_level(asset, pixels);
            let coarsest = asset.lods.len() - 1;
            let target = (source + 1..=coarsest).rev().find(|&level| {
                within_error(
                    asset.lods[source].error,
                    asset.lods[level].error,
                    texel,
                    s.error_texels,
                )
            });
            target.filter(|&t| t != coarsest)
        });
        if let Some(level) = target {
            s.wanted.insert(slot, level);
        } else {
            s.wanted.remove(&slot);
        }
    }
    s.failed
        .retain(|slot, level| s.wanted.get(slot) == Some(level));
}

impl MeshStream {
    pub(super) fn reject_shadow_upload(&mut self) {
        let job = self.job.as_ref().expect("pending upload");
        let r = job.allocation;
        let Stage::Uploading { mesh, .. } = &job.stage else {
            unreachable!("observed GPU mesh")
        };
        let id = mesh.id();
        warn!(
            "optional shadow LOD {} of {} failed GPU validation",
            r.tier.level, self.index.meshes[r.tier.slot].id
        );
        self.shadow.failed.insert(r.tier.slot, r.tier.level);
        self.note("shadow_error", r.tier, Some(r), Some(id), 0, None);
        let job = self.job.take().unwrap();
        let Stage::Uploading { mesh, skin, .. } = job.stage else {
            unreachable!()
        };
        self.retire(
            Loaded {
                allocation: r,
                mesh,
                skin,
            },
            "shadow_retire",
        );
    }

    pub(super) fn shadow_reserved(&self) -> u64 {
        if self.shadow.budget == 0 {
            return 0;
        }
        self.shadow.loaded_bytes
            + self
                .job
                .iter()
                .map(|j| j.allocation)
                .chain(self.retired.iter().map(|(r, _)| *r))
                .filter(|r| r.owner == Owner::Shadow)
                .map(|r| r.bytes)
                .sum::<u64>()
    }

    pub(super) fn demote_or_retire(&mut self, loaded: Loaded, event: &str) {
        let tier = loaded.allocation.tier;
        if self.shadow.wanted.get(&tier.slot) == Some(&tier.level)
            && !self.shadow.loaded.contains_key(&tier.slot)
            && loaded.allocation.bytes <= self.shadow.budget.saturating_sub(self.shadow_reserved())
        {
            self.publish_shadow(loaded, "shadow_demote");
        } else {
            self.retire(loaded, event);
        }
    }

    pub(super) fn publish_shadow(&mut self, mut loaded: Loaded, event: &str) {
        loaded.allocation.owner = Owner::Shadow;
        let (r, id) = (loaded.allocation, loaded.mesh.id());
        let previous = self.shadow.loaded.insert(r.tier.slot, loaded);
        debug_assert!(previous.is_none());
        self.shadow.loaded_bytes += r.bytes;
        self.note(event, r.tier, Some(r), Some(id), 0, None);
    }

    pub(super) fn promote_shadow(&mut self, slot: usize) {
        let mut next = self.shadow.loaded.remove(&slot).expect("shadow allocation");
        self.shadow.loaded_bytes -= next.allocation.bytes;
        next.allocation.owner = Owner::Visible;
        // The ownership event is written after insertion so total reservation
        // includes this same physical buffer throughout the exchange.
        self.publish_confirmed(next, Some("shadow_promote"));
        self.held.remove(&slot);
    }

    pub(super) fn reconcile_shadow(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        if self.shadow.loaded.is_empty() {
            return;
        }
        let mut promote = Vec::new();
        let mut retire = Vec::new();
        for (&slot, l) in &self.shadow.loaded {
            let level = l.allocation.tier.level;
            if self.demand.get(&slot).is_some_and(|d| d.level() == level) {
                promote.push(slot);
            } else if self.shadow.wanted.get(&slot) != Some(&level) {
                retire.push(slot);
            }
        }
        for slot in promote {
            self.transfer_ready(slot, Self::promote_shadow, budget);
        }
        for slot in retire {
            let loaded = self.shadow.loaded.remove(&slot).unwrap();
            self.shadow.loaded_bytes -= loaded.allocation.bytes;
            self.retire(loaded, "shadow_retire");
        }
    }

    pub(super) fn release_shadow_bytes(&mut self, mut bytes: u64) {
        while bytes > 0 {
            let Some((_, l)) = self.shadow.loaded.pop_last() else {
                break;
            };
            bytes = bytes.saturating_sub(l.allocation.bytes);
            self.shadow.loaded_bytes -= l.allocation.bytes;
            self.retire(l, "shadow_retire");
        }
    }

    pub(super) fn schedule_shadow(&mut self, free: u64) {
        if !self.shadow.admit
            || self.shadow.wanted.is_empty()
            || self.demand.iter().any(|(&slot, d)| {
                self.active(slot)
                    .is_none_or(|l| l.allocation.tier.level != d.level())
            })
        {
            return;
        }
        let room = free.min(self.shadow.budget.saturating_sub(self.shadow_reserved()));
        for (&slot, &level) in &self.shadow.wanted {
            let tier = Tier { slot, level };
            if self.confirmed(tier).is_some()
                || self.demand.get(&slot).is_none_or(|d| d.main.is_none())
                || self.shadow.loaded.contains_key(&slot)
                || self.shadow.failed.get(&slot) == Some(&level)
            {
                continue;
            }
            let (_, bytes, read) = self.range_size(tier);
            if bytes <= room && read <= self.budgets.read_bytes && self.device_fits(tier) {
                self.start(tier, level, Owner::Shadow);
                return;
            }
        }
    }
}
