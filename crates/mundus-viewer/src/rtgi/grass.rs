//! Qualify a finite trace domain against this submission's actual blade producers.
//! The retained storage view reaches even a probe bind group prepared before
//! the render graph discovered that the local absence proof was lost.
use super::{
    Owner,
    retire::{self, AtlasFill},
    view::Published,
};
use crate::{
    Pilot,
    render::MainEye,
    stream::Stream,
    terrain::{TerrainStream, ray::TerrainRayKey},
};
use bevy::{
    camera::visibility::RenderLayers,
    core_pipeline::schedule::camera_driver,
    platform::time::Instant,
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderStartup, RenderSystems,
        render_asset::RenderAssets,
        render_resource::{TextureId, TextureViewId},
        renderer::{RenderContext, RenderDevice, RenderGraph},
        texture::GpuImage,
    },
};
use bevy_grass::{GrassDisjointness, GrassDisjointnessPlugin, GrassGeneration};
use mundus_world::{Bounds, PlacementPages};
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
pub(super) struct Request {
    pub generation: u64,
    // Keep a completed conservative zero-coverage result stable until a later
    // submission can refine it. Such a result has no spawned probe handle.
    pub atlas: Handle<Image>,
    pub owner: Owner,
    pub domain: Bounds,
    pub coord: [u32; 2],
    pub terrain: TerrainRayKey,
    pub source: Arc<PlacementPages>,
    pub grass_boxes: usize,
}

pub(super) fn install(app: &mut App, budget: Duration, owner_snapshot: bool) {
    app.add_plugins(GrassDisjointnessPlugin {
        owner_budget: budget,
        owner_snapshot,
    });
    app.sub_app_mut(RenderApp)
        .insert_resource(Gate {
            budget,
            current_owner: None,
            active: None,
        })
        .add_systems(RenderStartup, retire::init)
        .add_systems(
            Render,
            check_texture
                .before(super::albedo::suppress_stale_volume)
                .in_set(RenderSystems::PrepareMeshes),
        )
        .add_systems(
            RenderGraph,
            qualify
                .after(GrassGeneration)
                .before(super::gpu::update)
                .before(camera_driver),
        );
}

struct Atlas {
    generation: u64,
    image: AssetId<Image>,
    texture: TextureId,
    view: TextureViewId,
    clear: bool,
    group: wgpu::BindGroup,
    size: wgpu::Extent3d,
}

fn matches_allocation(texture: TextureId, view: TextureViewId, image: Option<&GpuImage>) -> bool {
    image.is_some_and(|i| i.texture.id() == texture && i.texture_view.id() == view)
}

#[derive(Resource)]
pub(super) struct Gate {
    budget: Duration,
    current_owner: Option<u64>,
    active: Option<Atlas>,
}

impl Gate {
    pub(super) fn clear_for(&self, id: u64) -> Option<bool> {
        self.active
            .as_ref()
            .filter(|a| a.generation == id && self.current_owner == Some(id))
            .map(|a| a.clear)
    }
}

type SunDraw<'a> = (
    &'a ChildOf,
    &'a Transform,
    &'a GlobalTransform,
    &'a DirectionalLight,
    &'a RenderLayers,
);

pub(super) fn install_owner_check(app: &mut App) {
    app.sub_app_mut(RenderApp).add_systems(
        ExtractSchedule,
        extract_owner.after(crate::terrain::observe_gpu),
    );
}

#[derive(bevy::ecs::system::SystemParam)]
struct SceneOwners<'w, 's> {
    terrain: Res<'w, TerrainStream>,
    stream: Res<'w, Stream>,
    pilot: Res<'w, Pilot>,
    eyes: Query<'w, 's, (&'static Camera, &'static RenderLayers), With<MainEye>>,
    suns: Query<'w, 's, SunDraw<'static>>,
    roots: Query<'w, 's, (&'static Transform, &'static GlobalTransform), Without<ChildOf>>,
}

impl SceneOwners<'_, '_> {
    fn matches(
        &self,
        o: &Owner,
        source: &Arc<PlacementPages>,
        coord: [u32; 2],
        key: &TerrainRayKey,
    ) -> bool {
        let Some((root, mounted)) = self.stream.placement_page_source(&o.space) else {
            return false;
        };
        self.pilot.space == o.space
            && self.pilot.crossings == o.crossing
            && self.stream.room_revision(&o.space) == o.revision
            && root == key.root
            && Arc::ptr_eq(source, mounted)
            && self.roots.get(root).is_ok_and(|(local, global)| {
                *local == Transform::IDENTITY && *global == GlobalTransform::IDENTITY
            })
            && self
                .terrain
                .ray_page_at(&o.space, root, coord)
                .is_some_and(|p| &p.key == key)
            && self
                .eyes
                .get(o.eye)
                .is_ok_and(|(camera, eye)| camera.is_active && *eye == o.layers.clone().with(0))
            && self.stream.layers(&o.space) == o.layers
            && o.draws_current()
            && self
                .stream
                .exterior_sun(&o.space)
                .and_then(|sun| self.suns.get(sun).ok())
                .zip(source.sun())
                .is_some_and(|((parent, local, global, light, layers), sun)| {
                    parent.parent() == root
                        && layers == &o.layers
                        && super::exterior::sun_matches(sun, local, global, light)
                })
    }
}

fn extract_owner(
    published: Extract<Res<Published>>,
    rt: Extract<Res<super::Runtime>>,
    exterior: Extract<Res<super::exterior::Exterior>>,
    scene: Extract<SceneOwners>,
    gate: Option<ResMut<Gate>>,
) {
    let qualified = published.grass.as_ref().and_then(|r| {
        scene
            .matches(&r.owner, &r.source, r.coord, &r.terrain)
            .then_some(r.generation)
    });
    if let Some(mut gate) = gate {
        gate.current_owner = qualified;
    }
    // Render extraction can acknowledge a different terrain cut after main
    // scheduled this held generation. Suppress the exact volume before upload.
    if exterior.retaining && published.expected == Some(rt.serial) {
        let current = if published
            .grass
            .as_ref()
            .is_some_and(|r| r.generation == rt.serial)
        {
            qualified == Some(rt.serial)
        } else {
            rt.owner
                .as_ref()
                .zip(exterior.ready.as_ref())
                .is_some_and(|(o, i)| {
                    i.region
                        .coord
                        .zip(i.terrain.as_ref())
                        .is_some_and(|(c, (key, _))| {
                            o.exterior_revision == exterior.serial
                                && scene.matches(o, &i.source, c, key)
                        })
                })
        };
        if !current {
            published.reject(rt.serial);
        }
    }
}

// Replaced images are removed from probe slots before uniform/bind-group
// preparation. The late graph gate still retires the original allocation.
fn check_texture(published: Res<Published>, gate: Res<Gate>, images: Res<RenderAssets<GpuImage>>) {
    if let Some(a) = &gate.active
        && !matches_allocation(a.texture, a.view, images.get(a.image))
    {
        published.reject(a.generation);
    }
}

#[derive(PartialEq, Eq, Debug)]
enum Transition {
    Keep,
    Retire,
}

fn transition(previous_clear: bool, certified: bool, conservative_finished: bool) -> Transition {
    if (previous_clear && !certified) || (!previous_clear && certified && conservative_finished) {
        Transition::Retire
    } else {
        Transition::Keep
    }
}

// A replacement's witness cannot describe the old physical atlas. Read its
// diagnostic context only on a revocation of the still-matched clear atlas.
fn lost_witness<T>(same: bool, was_clear: bool, describe: impl FnOnce() -> Option<T>) -> Option<T> {
    if same && was_clear { describe() } else { None }
}

fn qualify(
    published: Res<Published>,
    provider: GrassDisjointness,
    images: Res<RenderAssets<GpuImage>>,
    device: Res<RenderDevice>,
    pipe: Res<AtlasFill>,
    mut ctx: RenderContext,
    mut gate: ResMut<Gate>,
    mut observation: Option<ResMut<super::timing::Frame>>,
) {
    if let Some(frame) = observation.as_deref_mut() {
        frame.retire_seen = true;
    }
    let wanted = published.grass.as_ref().filter(|r| {
        if !r.owner.draws_current() || gate.current_owner != Some(r.generation) {
            published.reject(r.generation);
        }
        !published.rejected(r.generation)
    });
    let witness = wanted.map(|r| {
        let lo = Vec3::from_array(r.domain.min);
        let hi = Vec3::from_array(r.domain.max);
        provider.current_disjoint(lo, hi, Instant::now() + gate.budget)
    });
    let certified = witness.as_ref().is_some_and(Result::is_ok);
    if let Some(previous) = &gate.active {
        let same = wanted
            .is_some_and(|r| r.generation == previous.generation && r.atlas.id() == previous.image)
            && matches_allocation(previous.texture, previous.view, images.get(previous.image));
        if same
            && transition(previous.clear, certified, published.capture_ready()) == Transition::Keep
        {
            return;
        }
        let recorder = observation.as_ref().and_then(|_| ctx.diagnostic_recorder());
        let mut recording =
            super::timing::Recording::new(observation.as_deref_mut(), recorder.as_deref());
        let encoder = ctx.command_encoder();
        let retire = recording.begin(encoder, super::timing::Stage::Retire, previous.generation);
        pipe.encode(encoder, &previous.group, previous.size);
        if let Some(span) = retire {
            span.end(encoder);
        }
        published.reject(previous.generation);
        info!(
            "ray_irradiance grass_retire generation={} texture={:?} was_clear={} current_clear={certified} same_owner={same} stored_alpha=-1 view={:?} witness={:?}",
            previous.generation,
            previous.texture,
            previous.clear,
            previous.view,
            lost_witness(same, previous.clear, || witness
                .and_then(Result::err)
                .map(|reason| provider.failure(reason)))
        );
        gate.active = None;
    }
    let Some(r) = wanted.filter(|r| !published.rejected(r.generation)) else {
        return;
    };
    let Some(image) = images.get(&r.atlas) else {
        return;
    };
    let group = pipe.bind(&device, &image.texture_view);
    let size = image.texture.size();
    info!(
        "ray_irradiance grass_gate space={} generation={} room_revision={} crossing={} eye={:?} root={:?} coord={:?} terrain_generation={} terrain_tile={:?} domain_min={:?} domain_max={:?} grass_boxes={} disjoint={certified} atlas={:?} texture={:?}",
        r.owner.space,
        r.generation,
        r.owner.revision,
        r.owner.crossing,
        r.owner.eye,
        r.terrain.root,
        r.coord,
        r.terrain.generation,
        r.terrain.tile,
        r.domain.min,
        r.domain.max,
        r.grass_boxes,
        r.atlas.id(),
        image.texture.id()
    );
    gate.active = Some(Atlas {
        generation: r.generation,
        image: r.atlas.id(),
        texture: image.texture.id(),
        view: image.texture_view.id(),
        clear: certified,
        size,
        group,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_or_conservative_completion_cannot_request_old_atlas_provenance() {
        let same = matches_allocation(TextureId::new(), TextureViewId::new(), None);
        assert_eq!(
            lost_witness::<u8>(same, true, || panic!("allocation is gone")),
            None
        );
        for (same, clear) in [(false, true), (false, false), (true, false)] {
            assert_eq!(
                lost_witness::<u8>(same, clear, || panic!("unmatched diagnostic")),
                None
            );
        }
        assert_eq!(lost_witness(true, true, || Some(7)), Some(7));
    }

    #[test]
    fn loss_retires_partial_or_published_work_and_late_receipts_cannot_restore_it() {
        let mut p = Published::default();
        p.expected.replace(7);
        assert_eq!(transition(false, true, p.capture_ready()), Transition::Keep);
        p.acknowledge(7);
        assert_eq!(
            transition(false, true, p.capture_ready()),
            Transition::Retire
        );
        p.reject(7);
        p.expected = Some(8);
        // A late conservative receipt cannot promote a new partial dispatch.
        p.acknowledge(7);
        assert_eq!(transition(false, true, p.capture_ready()), Transition::Keep);
        // A single overlapping or unverified submission withdraws a positive
        // atlas even while it is still being traced.
        assert_eq!(
            transition(true, false, p.capture_ready()),
            Transition::Retire
        );
        p.acknowledge(8);
        assert_eq!(transition(true, true, p.capture_ready()), Transition::Keep);
        assert_eq!(
            transition(true, false, p.capture_ready()),
            Transition::Retire
        );
        p.reject(8);
        p.acknowledge(8);
        assert!(!p.capture_ready());
        p.expected = Some(9);
        p.acknowledge(9);
        assert_eq!(
            transition(false, false, p.capture_ready()),
            Transition::Keep
        );
    }
}
