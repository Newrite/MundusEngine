//! The retained packet enables an exact CPU stock-visibility replay. Ordinary
//! visible IDs remain available to all extraction and same-frame stock consumers.
use super::*;
use bevy::light::{
    Cascades, DirectionalLightShadowMap, SimulationLightSystems, check_dir_light_mesh_visibility,
    directional_shadow_candidates::{
        DirectionalShadowCandidateOf, DirectionalShadowCandidateScopes, DirectionalShadowScope,
        DirectionalShadowScopeReader, DirectionalShadowView,
    },
};
use std::sync::Mutex;

#[derive(Clone)]
struct Notice {
    view: ShadowOverlayView,
    generation: Weak<()>,
    ids: Arc<[Entity]>,
    eye_pose: Affine3A,
    eye_projection: Mat4,
}

#[derive(Resource, Default, Clone)]
pub(super) struct Bridge(Arc<Mutex<Option<Notice>>>);
impl Bridge {
    pub(super) fn update(&self, trial: &Trial) {
        let notice = (|| {
            let held = trial.held.as_ref()?;
            if !held.qualified || !held.physical.as_ref()?.completed() {
                return None;
            }
            let (view, roster) = held.key.as_ref()?;
            let (eye_pose, eye_projection) = trial.frame.as_ref()?.eye_optics?;
            Some(Notice {
                view: view.clone(),
                ids: roster.covered_entities(),
                generation: trial.layout.as_ref()?.generation.clone(),
                eye_pose,
                eye_projection,
            })
        })();
        if let Ok(mut slot) = self.0.lock() {
            *slot = notice;
        }
    }
}

#[derive(Resource)]
struct Owner {
    limit: usize,
    installed: Option<(Entity, Arc<[Entity]>)>,
    scope: Option<DirectionalShadowScope>,
    current: Option<DirectionalShadowView>,
    submitted: bool,
}

pub(super) fn install(app: &mut App, limit: usize) {
    let bridge = Bridge::default();
    app.insert_resource(bridge.clone())
        .insert_resource(Owner {
            limit,
            installed: None,
            scope: None,
            current: None,
            submitted: false,
        })
        .init_resource::<DirectionalShadowCandidateScopes>()
        .add_systems(
            PostUpdate,
            (select, publish)
                .chain()
                .after(SimulationLightSystems::UpdateLightFrusta)
                .before(check_dir_light_mesh_visibility),
        )
        .add_systems(PostUpdate, observe.after(check_dir_light_mesh_visibility));
    app.sub_app_mut(RenderApp).insert_resource(bridge);
}

fn select(world: &mut World) {
    let notice = world
        .resource::<Bridge>()
        .0
        .try_lock()
        .ok()
        .and_then(|s| s.clone());
    let current = notice.and_then(|notice| {
        let frame = world.resource::<FrameCount>().0;
        // Last advances the app counter before extraction. With pipelining the
        // previously completed render may be one additional frame behind.
        if frame.wrapping_sub(notice.view.frame) > 1 {
            return None;
        }
        let eye = notice.view.retained.auxiliary_entity?.id();
        let light = notice.view.retained.main_entity.id();
        let node = world.resource::<ForestView>().node.as_ref()?;
        let partition = node.partition()?;
        if node.eye != eye
            || notice.generation.as_ptr() != Arc::as_ptr(partition.generation())
            || world.get::<GlobalTransform>(eye)?.affine() != notice.eye_pose
            || world.get::<Projection>(eye)?.get_clip_from_view() != notice.eye_projection
            || !world.get::<Camera>(eye)?.is_active
        {
            return None;
        }
        let stream = world.resource::<Stream>();
        world
            .resource::<ForestStartup>()
            .with_current_main_packet(stream, |input| {
                (Arc::ptr_eq(input.packet, &node.packet)
                    && partition.is_current(stream, input.request)
                    && world.resource::<Pilot>().space == input.space)
                    .then_some(())
            })??;
        let sun = world.get::<DirectionalLight>(light)?;
        let size = u32::try_from(world.get_resource::<DirectionalLightShadowMap>()?.size).ok()?;
        let clip = world
            .get::<Cascades>(light)?
            .cascades
            .get(&eye)?
            .get(3)?
            .clip_from_world;
        if !sun.shadow_maps_enabled
            || notice.view.retained.subview_index != 3
            || notice.view.size != [size; 2]
            || clip.to_cols_array().map(f32::to_bits) != notice.view.clip_from_world
            || sun.shadow_depth_bias.to_bits() != notice.view.depth_bias
            || (sun.shadow_normal_bias * std::f32::consts::SQRT_2).to_bits()
                != notice.view.normal_bias
        {
            return None;
        }
        Some((DirectionalShadowView { camera: eye, light }, notice.ids))
    });
    world.resource_scope(|world, mut owner: Mut<Owner>| {
        owner.submitted = false;
        let Some((view, ids)) = current else {
            owner.current = None;
            return;
        };
        if !owner
            .installed
            .as_ref()
            .is_some_and(|(_, old)| Arc::ptr_eq(old, &ids))
        {
            if let Some((root, _)) = owner.installed.take() {
                world.despawn(root);
            }
            owner.scope = None;
            owner.current = None;
            if ids.is_empty()
                || ids.len() > owner.limit
                || ids.iter().any(|&entity| {
                    world.get_entity(entity).is_err()
                        || world.get::<DirectionalShadowCandidateOf>(entity).is_some()
                })
            {
                return;
            }
            let root = world.spawn_empty().id();
            for &entity in ids.iter() {
                world
                    .entity_mut(entity)
                    .insert(DirectionalShadowCandidateOf(root));
            }
            owner.installed = Some((root, ids));
        }
        if owner.current != Some(view) {
            owner.scope = None;
        }
        owner.current = Some(view);
    });
}

fn publish(
    reader: DirectionalShadowScopeReader,
    mut selections: ResMut<DirectionalShadowCandidateScopes>,
    mut owner: ResMut<Owner>,
) {
    let Some(view) = owner.current else {
        return;
    };
    let Some((root, ids)) = owner.installed.as_ref() else {
        return;
    };
    if owner.scope.is_none() {
        owner.scope = reader.prepare_visible_replay(*root, view, 3, ids, owner.limit);
    }
    let Some(scope) = &owner.scope else {
        return;
    };
    owner.submitted = reader.publish(&mut selections, view, scope, None);
    if !owner.submitted {
        owner.scope = None;
    }
}

fn observe(
    frame: Res<FrameCount>,
    owner: Res<Owner>,
    selections: Res<DirectionalShadowCandidateScopes>,
    mut last: Local<Option<(usize, usize, usize)>>,
) {
    let stats = owner
        .current
        .filter(|_| owner.submitted)
        .and_then(|view| selections.stats(view));
    let values = stats.map(|s| {
        (
            s.replay_bounds_checks,
            s.replay_frustum_hits,
            s.replay_frustum_misses,
        )
    });
    debug!(target:"forest_shadow_visibility", app_frame=frame.0,
        extracted_frame=frame.0.wrapping_add(1), view=?owner.current,
        bounded_scope_shared_stock_visits=?stats.map(|s|s.original_visits),
        checks_hits_misses=?values, "forest C3 visibility work");
    if *last != values {
        info!(app_frame=frame.0, view=?owner.current, bounded_scope_shared_stock_visits=?stats.map(|s|s.original_visits),
            checks_hits_misses=?values, "forest C3 current stock visibility replay");
        *last = values;
    }
}
