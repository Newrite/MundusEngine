//! Independently choose whole directional groups from the shared forest bank.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Instant,
};

use bevy::{
    camera::visibility::VisibilityRange,
    diagnostic::FrameCount,
    light::NotShadowCaster,
    math::Affine3A,
    mesh::{morph::MeshMorphWeights, skinning::SkinnedMesh},
    pbr::{
        ForestDirectionalCuts, ForestDirectionalGroup, ForestDirectionalOffer,
        ForestDirectionalReceipt, ForestShadowMember, OpaqueShadowSource, StaticMeshInstances,
        StaticMeshStockRoster,
    },
    prelude::*,
    render::{Extract, sync_world::RenderEntity},
};
use mundus_world::{
    Bounds,
    hlod::{HlodNode, selection::HlodDistanceBands},
};

use crate::{
    config::DirectionalForestHlod,
    forest_discovery::dispatch::{
        DirectionalForestPass, DirectionalForestView, DirectionalForestViews,
    },
    forest_tier_startup::{CurrentForestTiers, ForestTierStartup},
    geometry::MeshStream,
    stream::Stream,
    texture::TextureStream,
};

use super::{
    super::{
        frontier::{
            ForestFrontierDecision, ForestFrontierFootprints, ForestFrontierReady,
            ForestPreparation, ForestPreparationIntent,
        },
        upper::models::ModelAllocation,
    },
    ForestFrontier, ForestFrontierEntry, ForestFrontierKind, ForestFrontierScope,
    canonical::CanonicalSlabs,
    driver::{Driver, stable_root},
    models::Models,
    same_tiers,
    source::{SourceProofs, SourceRoster, SourceShape},
};

#[derive(Default)]
pub(super) struct Directional {
    cuts: BTreeMap<(DirectionalForestPass, HlodNode), Cut>,
    groups: BTreeMap<HlodNode, Arc<Group>>,
}

struct Cut {
    frontier: ForestFrontier<Member>,
    offers: Box<[(Arc<Group>, Arc<ForestDirectionalReceipt>)]>,
}

enum Member {
    Source,
    Proxy(Arc<Group>),
}

struct Group {
    node: HlodNode,
    bounds: Bounds,
    basis: Arc<CanonicalSlabs>,
    models: Box<[Arc<ModelAllocation>]>,
    source: SourceRoster,
    materials: BTreeSet<AssetId<StandardMaterial>>,
    stock: StaticMeshStockRoster,
}

#[derive(Default)]
pub(super) struct Demand {
    pub(super) models: Vec<(ForestPreparationIntent, HlodNode)>,
    pub(super) slabs: BTreeSet<HlodNode>,
}

pub(super) struct Inputs<'a> {
    pub(super) tiers: &'a CurrentForestTiers<'a>,
    pub(super) source: &'a SourceProofs,
    pub(super) models: &'a Models,
    pub(super) stream: &'a Stream,
    pub(super) geometry: &'a MeshStream,
    pub(super) textures: &'a TextureStream,
    pub(super) materials: &'a Assets<StandardMaterial>,
}

impl Directional {
    pub(super) fn select<'a>(
        &mut self,
        views: impl IntoIterator<Item = DirectionalForestView>,
        roots: impl Iterator<Item = (&'a ForestFrontierFootprints, &'a Arc<CanonicalSlabs>)> + Clone,
        bands: HlodDistanceBands,
        frame: u32,
        policy: DirectionalForestHlod,
        input: &Inputs<'_>,
    ) -> Demand {
        let mut demand = Demand::default();
        let mut cuts = BTreeMap::new();
        let mut asked = BTreeSet::new();
        for view in views {
            let started = Instant::now();
            let mut visited = 0;
            let mut offered = 0;
            for (footprint, basis) in roots.clone() {
                let scope = footprint.scope();
                if !same_tiers(scope, input.tiers) {
                    continue;
                }
                visited += 1;
                let address = (view.pass, scope.root);
                let last = self.cuts.remove(&address);
                let applied = last.as_ref().filter(|cut| cut.submitted(frame));
                let selection = footprint.select_directional(
                    view.pass.eye,
                    view.position,
                    bands,
                    applied.map(|cut| &cut.frontier),
                    |ready| match &*ready.token {
                        Member::Source => true,
                        Member::Proxy(group) => {
                            view.intersects(group.bounds) && group.current(basis, input)
                        }
                    },
                    |scope, member| {
                        let token = match member.kind {
                            ForestFrontierKind::Source => Member::Source,
                            ForestFrontierKind::Proxy => {
                                asked.insert(member.node);
                                let group = self.group(
                                    scope,
                                    member.node,
                                    footprint.bounds(member.node)?,
                                    basis,
                                    input,
                                )?;
                                if group.stock.draw_count() > policy.max_source_draws.get() as usize
                                {
                                    // Retain stock at this width and let the
                                    // same solver evaluate complete children.
                                    return None;
                                }
                                Member::Proxy(group)
                            }
                        };
                        Some(ForestFrontierReady {
                            scope,
                            member,
                            token: Arc::new(token),
                        })
                    },
                    |bounds| view.intersects(bounds),
                );
                let Ok(selection) = selection else { continue };
                for item in selection.demand {
                    if item.preparation != ForestPreparation::Proxy
                        || item.bounds.is_none_or(|bounds| !view.intersects(bounds))
                    {
                        continue;
                    }
                    demand.models.push((item.intent, item.node));
                    if item.intent == ForestPreparationIntent::Current
                        && let Some(shape) =
                            SourceShape::proxies(scope.root, [item.node], input.tiers)
                    {
                        demand.slabs.extend(shape.requests());
                    }
                }
                let cut = match selection.decision {
                    ForestFrontierDecision::Retain => last,
                    ForestFrontierDecision::Apply(frontier) => {
                        if last.as_ref().is_some_and(|old| old.same_groups(&frontier)) {
                            last
                        } else {
                            Cut::new(frontier)
                        }
                    }
                    ForestFrontierDecision::Unavailable => None,
                };
                if let Some(cut) = cut {
                    offered += cut.offers.len();
                    asked.extend(cut.offers.iter().map(|(group, _)| group.node));
                    cuts.insert(address, cut);
                }
            }
            debug!(?view.pass, roots_visited = visited, groups_offered = offered,
                selection_us = started.elapsed().as_micros() as u64,
                "directional forest selection");
        }
        self.cuts = cuts;
        self.groups.retain(|node, _| asked.contains(node));
        demand.models.sort_unstable();
        demand.models.dedup();
        demand
    }

    fn group(
        &mut self,
        scope: ForestFrontierScope,
        node: HlodNode,
        bounds: Bounds,
        basis: &Arc<CanonicalSlabs>,
        input: &Inputs<'_>,
    ) -> Option<Arc<Group>> {
        if let Some(group) = self.groups.get(&node)
            && group.current(basis, input)
        {
            return Some(group.clone());
        }
        self.groups.remove(&node);
        let models = input.models.directional_ready(node, basis)?;
        let shape = SourceShape::proxies(scope.root, [node], input.tiers)?;
        let source = input
            .source
            .roster(&shape, basis, input.stream, scope.tier.request)?;
        let materials: BTreeSet<_> = models
            .iter()
            .filter_map(|model| model.opaque_material())
            .collect();
        let stock = source.canonical_stock_where(|material| materials.contains(&material))?;
        if stock.draw_count() <= models.len() {
            return None;
        }
        let group = Arc::new(Group {
            node,
            bounds,
            basis: basis.clone(),
            models,
            source,
            materials,
            stock,
        });
        if !group.current(basis, input) {
            return None;
        }
        self.groups.insert(node, group.clone());
        Some(group)
    }

    pub(super) fn retained_nodes(&self) -> impl Iterator<Item = HlodNode> + '_ {
        self.cuts
            .values()
            .flat_map(|cut| cut.offers.iter().map(|(group, _)| group.node))
    }
}

impl Cut {
    fn new(frontier: ForestFrontier<Member>) -> Option<Self> {
        let offers: Box<[_]> = Self::groups(&frontier)
            .map(|group| (group.clone(), Arc::new(ForestDirectionalReceipt::default())))
            .collect();
        (!offers.is_empty()).then_some(Self { frontier, offers })
    }

    fn groups(frontier: &ForestFrontier<Member>) -> impl Iterator<Item = &Arc<Group>> {
        frontier.entries().iter().filter_map(|entry| {
            let ForestFrontierEntry::Drawable(draw) = entry else {
                return None;
            };
            let Member::Proxy(group) = &*draw.token else {
                return None;
            };
            Some(group)
        })
    }

    fn same_groups(&self, next: &ForestFrontier<Member>) -> bool {
        self.frontier.same_members(next)
            && Self::groups(next)
                .zip(&self.offers)
                .all(|(group, (old, _))| Arc::ptr_eq(group, old))
    }

    fn submitted(&self, frame: u32) -> bool {
        // The render subapp may complete one additional frame behind Update.
        self.offers.iter().all(|(_, receipt)| {
            receipt
                .frame()
                .is_some_and(|issued| frame.wrapping_sub(issued) <= 1)
        })
    }
}

impl Group {
    fn current(&self, basis: &CanonicalSlabs, input: &Inputs<'_>) -> bool {
        self.basis.same_basis(basis)
            && self.source.current(input.stream, input.tiers.request)
            && self.models.iter().all(|model| {
                model
                    .confirmed_image(input.geometry, input.textures, input.materials)
                    .is_some()
            })
    }
}

type Stock<'w, 's> = Query<
    'w,
    's,
    (
        &'static RenderEntity,
        &'static StaticMeshInstances,
        &'static GlobalTransform,
        &'static InheritedVisibility,
        &'static Mesh3d,
        &'static MeshMaterial3d<StandardMaterial>,
    ),
    (
        Without<NotShadowCaster>,
        Without<VisibilityRange>,
        Without<SkinnedMesh>,
        Without<MeshMorphWeights>,
    ),
>;

pub(super) fn extract(
    driver: Extract<Res<Driver>>,
    startup: Extract<Res<ForestTierStartup>>,
    stream: Extract<Res<Stream>>,
    views: Extract<Res<DirectionalForestViews>>,
    stock: Extract<Stock>,
    storage: Extract<Query<(&StaticMeshInstances, &GlobalTransform), With<NotShadowCaster>>>,
    mut cuts: ResMut<ForestDirectionalCuts>,
) {
    let Some(policy) = driver.directional_policy() else {
        return;
    };
    let limit = policy.max_source_draws.get() as usize;
    let mut offers = Vec::new();
    if let Some(scope) = startup.request_scope(&stream) {
        let mut groups = BTreeMap::new();
        for view in views.current(&scope) {
            let mut remaining = limit;
            for ((pass, _), cut) in &driver.directional().cuts {
                if *pass != view.pass {
                    continue;
                }
                for (group, receipt) in &*cut.offers {
                    let count = group.stock.draw_count();
                    if count > remaining || !view.intersects(group.bounds) {
                        continue;
                    }
                    remaining -= count;
                    let payload = groups.entry(group.node).or_insert_with(|| {
                        capture(group, &stream, scope.request, &stock, &storage)
                    });
                    if let Some(payload) = payload {
                        offers.push(ForestDirectionalOffer {
                            eye: pass.eye.into(),
                            sun: pass.sun.into(),
                            cascade: pass.cascade,
                            clip_from_world: view.clip_from_world,
                            group: payload.clone(),
                            receipt: receipt.clone(),
                        });
                    }
                }
            }
            debug!(?view.pass, bounded_source_checks = limit - remaining, "directional forest extraction");
        }
    }
    cuts.replace(limit, offers);
}

fn capture(
    group: &Group,
    stream: &Stream,
    request: mundus_world::hlod::HlodRequest,
    stock: &Stock<'_, '_>,
    storage: &Query<(&StaticMeshInstances, &GlobalTransform), With<NotShadowCaster>>,
) -> Option<Arc<ForestDirectionalGroup>> {
    let sources = group
        .source
        .source_inputs_where(stream, request, |material| {
            group.materials.contains(&material)
        })?
        .into_iter()
        .map(|draw| {
            let (render, rows, pose, visible, mesh, material) = stock.get(draw.entity).ok()?;
            if !visible.get()
                || pose.affine() != Affine3A::IDENTITY
                || mesh.id() != draw.mesh?
                || material.id() != draw.material
            {
                return None;
            }
            Some(ForestShadowMember {
                main: draw.entity.into(),
                render: render.id(),
                source: OpaqueShadowSource {
                    mesh: mesh.id(),
                    material: draw.material,
                    members: draw.instances,
                },
                poses: Some(rows.pose_lifetime()),
            })
        })
        .collect::<Option<Box<[_]>>>()?;
    let models = group
        .models
        .iter()
        .map(|model| {
            let (rows, pose) = storage.get(model.storage()).ok()?;
            (pose.affine() == Affine3A::IDENTITY)
                .then(|| model.directional_model(rows))
                .flatten()
        })
        .collect::<Option<Box<[_]>>>()?;
    Some(Arc::new(ForestDirectionalGroup {
        sources,
        roster: group.stock.clone(),
        models,
    }))
}
