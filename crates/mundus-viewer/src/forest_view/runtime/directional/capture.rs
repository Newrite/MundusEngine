//! The source roster and model allocations own the immutable row proof. Mutable
//! ECS eligibility and physical material/texture bindings are live at extraction.
use std::{
    cell::Cell,
    sync::{Mutex, Weak},
};

use super::*;
use bevy::pbr::{ForestDirectionalModel, StaticShadowCasterPageRevisions};
use mundus_world::hlod::HlodRequest;

pub(super) type Storage<'w, 's> =
    Query<'w, 's, (&'static StaticMeshInstances, &'static GlobalTransform), With<NotShadowCaster>>;

pub(super) struct Live<'a, 'w, 's> {
    pub stream: &'a Stream,
    pub request: HlodRequest,
    pub stock: &'a Stock<'w, 's>,
    pub storage: &'a Storage<'w, 's>,
    pub source_pages: Option<&'a StaticShadowCasterPageRevisions>,
    pub reused_source_rows: Cell<usize>,
    pub geometry: &'a MeshStream,
    pub textures: &'a TextureStream,
    pub white_placeholder_current: bool,
    pub materials: &'a Assets<StandardMaterial>,
}

#[derive(Default)]
pub(super) struct Capture(Mutex<Option<Certified>>);

struct Certified {
    group: Arc<ForestDirectionalGroup>,
    pages: SourcePages,
    mesh_slots: Vec<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rejection {
    SourcePageBindings,
    CanonicalDrawBindings,
    StockPoseMissing(Entity),
    StockMeshSlotMissing(Entity),
    StockMeshMissing(Entity),
    StockQuery(Entity),
    StockHidden(Entity),
    StockTransform(Entity),
    StockRowsChanged(Entity),
    StockMeshChanged(Entity),
    StockMaterialChanged(Entity),
    StockLayersChanged(Entity),
    StockMeshTainted(usize),
    ModelStorage(Entity),
    ModelTransform(Entity),
    ModelMeshBinding(Entity),
    ModelMaterialBinding(Entity),
    ModelRows(Entity),
    RosterMismatch,
}

impl Capture {
    pub(super) fn resolve(
        &self,
        group: &Group,
        part: &MaterialGroup,
        live: &Live,
    ) -> Result<(Arc<ForestDirectionalGroup>, bool), Rejection> {
        let mut cached = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(proof) = cached.as_ref()
            && proof.current(group, part, live)
        {
            return Ok((proof.group.clone(), true));
        }
        *cached = None;
        let proof = certify(group, part, live)?;
        let resolved = proof.group.clone();
        *cached = Some(proof);
        Ok((resolved, false))
    }
}

impl Certified {
    fn current(&self, group: &Group, part: &MaterialGroup, live: &Live) -> bool {
        let Some(page_certified) = self.pages.current(&group.source, live) else {
            return false;
        };
        let sources = self.group.sources();
        let current = self
            .mesh_slots
            .iter()
            .all(|&slot| !live.geometry.shadow_mesh_bytes_tainted(slot))
            && (page_certified
                || sources.iter().all(|member| {
                    member.poses.as_ref().is_some_and(|poses| {
                        stock_render(live.stock, member.main.id(), poses, member.source, None)
                            .is_ok_and(|current| current.render == member.render)
                    })
                }))
            && part
                .models
                .iter()
                .zip(self.group.models())
                .all(|(owner, expected)| {
                    model_binding(owner, live).is_ok_and(|actual| actual.alpha == expected.alpha)
                });
        if current && page_certified {
            live.reused_source_rows
                .set(live.reused_source_rows.get() + sources.len());
        }
        current
    }
}

pub(super) struct SourcePage {
    root: Entity,
    binding: u64,
    raster: Option<u64>,
}

/// Page generations cover mutable raster inputs only after every member has
/// been checked against the same placement roots during exact capture.
pub(super) struct SourcePages {
    pages: Box<[SourcePage]>,
    complete: bool,
}

impl SourcePages {
    pub(super) fn capture(source: &SourceRoster, live: &Live) -> Option<Self> {
        let mut pages = Vec::new();
        if !source.visit_binding_revisions(live.stream, live.request, |root, binding| {
            pages.push(SourcePage {
                root,
                binding,
                raster: live.source_pages.and_then(|pages| pages.get(root)),
            });
            true
        }) {
            return None;
        }
        Some(Self {
            complete: !pages.is_empty() && pages.iter().all(|page| page.raster.is_some()),
            pages: pages.into_boxed_slice(),
        })
    }

    pub(super) fn observe(&mut self, page: Option<Entity>) {
        self.complete &= page.is_some_and(|root| self.pages.iter().any(|page| page.root == root));
    }

    pub(super) fn len(&self) -> usize {
        self.pages.len()
    }

    /// A mismatched generation requires exact capture again. A source with no
    /// complete page proof keeps its existing per-member validation.
    pub(super) fn current(&self, source: &SourceRoster, live: &Live) -> Option<bool> {
        let mut pages = self.pages.iter();
        let current = source.visit_binding_revisions(live.stream, live.request, |root, binding| {
            pages.next().is_some_and(|page| {
                page.root == root
                    && page.binding == binding
                    && (!self.complete
                        || live.source_pages.and_then(|pages| pages.get(root)) == page.raster)
            })
        });
        (current && pages.next().is_none()).then_some(self.complete)
    }
}

pub(super) struct StockRender {
    pub(super) render: Entity,
    pub(super) page: Option<Entity>,
}

pub(super) fn stock_render(
    stock: &Stock,
    entity: Entity,
    poses: &Weak<[Affine3A]>,
    source: OpaqueShadowSource,
    layers: Option<&RenderLayers>,
) -> Result<StockRender, Rejection> {
    let (render, rows, pose, visible, mesh, material, actual_layers, page) = stock
        .get(entity)
        .map_err(|_| Rejection::StockQuery(entity))?;
    if !visible.get() {
        return Err(Rejection::StockHidden(entity));
    }
    if pose.affine() != Affine3A::IDENTITY {
        return Err(Rejection::StockTransform(entity));
    }
    if !poses.ptr_eq(&rows.pose_lifetime()) {
        return Err(Rejection::StockRowsChanged(entity));
    }
    if mesh.id() != source.mesh {
        return Err(Rejection::StockMeshChanged(entity));
    }
    if material.id() != source.material {
        return Err(Rejection::StockMaterialChanged(entity));
    }
    if layers.is_some_and(|layers| actual_layers.unwrap_or_default() != layers) {
        return Err(Rejection::StockLayersChanged(entity));
    }
    // Unsynced mesh instances use this same render ID in Bevy's cascade list.
    Ok(StockRender {
        render: render.map_or(Entity::PLACEHOLDER, |render| render.id()),
        page: page.map(|page| page.0),
    })
}

fn model_binding(
    model: &ModelAllocation,
    live: &Live,
) -> Result<ForestDirectionalModel, Rejection> {
    let entity = model.storage();
    let (rows, pose) = live
        .storage
        .get(entity)
        .map_err(|_| Rejection::ModelStorage(entity))?;
    if pose.affine() != Affine3A::IDENTITY {
        return Err(Rejection::ModelTransform(entity));
    }
    let image = model
        .confirmed_image(live.geometry, live.textures, live.materials)
        .ok_or_else(|| {
            if model.mesh_current(live.geometry) {
                Rejection::ModelMaterialBinding(entity)
            } else {
                Rejection::ModelMeshBinding(entity)
            }
        })?;
    model
        .directional_model(rows, image)
        .ok_or(Rejection::ModelRows(entity))
}

fn certify(group: &Group, part: &MaterialGroup, live: &Live) -> Result<Certified, Rejection> {
    let mut pages =
        SourcePages::capture(&group.source, live).ok_or(Rejection::SourcePageBindings)?;
    let mut mesh_slots = Vec::new();
    let sources = group
        .source
        .source_inputs_where(live.stream, live.request, |material| {
            part.material == material
        })
        .ok_or(Rejection::CanonicalDrawBindings)?
        .into_iter()
        .map(|draw| {
            let poses = draw.poses.ok_or(Rejection::StockPoseMissing(draw.entity))?;
            mesh_slots.push(
                draw.mesh_slot
                    .ok_or(Rejection::StockMeshSlotMissing(draw.entity))?,
            );
            let source = OpaqueShadowSource {
                mesh: draw.mesh.ok_or(Rejection::StockMeshMissing(draw.entity))?,
                material: draw.material,
                members: draw.instances,
            };
            let current = stock_render(live.stock, draw.entity, &poses, source, None)?;
            pages.observe(current.page);
            Ok(ForestShadowMember {
                main: draw.entity.into(),
                render: current.render,
                source,
                poses: Some(poses),
            })
        })
        .collect::<Result<Box<[_]>, Rejection>>()?;
    mesh_slots.sort_unstable();
    mesh_slots.dedup();
    if let Some(&slot) = mesh_slots
        .iter()
        .find(|&&slot| live.geometry.shadow_mesh_bytes_tainted(slot))
    {
        return Err(Rejection::StockMeshTainted(slot));
    }
    let models = part
        .models
        .iter()
        .map(|model| model_binding(model, live))
        .collect::<Result<Box<[_]>, Rejection>>()?;
    let group = ForestDirectionalGroup::new(sources, &part.stock, models)
        .ok_or(Rejection::RosterMismatch)?;
    Ok(Certified {
        group: Arc::new(group),
        pages,
        mesh_slots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::system::SystemState;

    #[test]
    fn page_proof_requires_every_captured_stock_member_to_be_owned() {
        let mut world = World::new();
        let root = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let tracked = || SourcePages {
            pages: Box::new([SourcePage {
                root,
                binding: 2,
                raster: Some(3),
            }]),
            complete: true,
        };
        let mut proof = tracked();
        proof.observe(Some(root));
        assert!(proof.complete);
        proof.observe(Some(other));
        proof.observe(Some(root));
        assert!(!proof.complete);

        let mut proof = tracked();
        proof.observe(None);
        assert!(!proof.complete);
    }

    #[test]
    fn retained_stock_binding_rechecks_raster_eligibility_and_exact_poses() {
        let mut world = World::new();
        let render = world.spawn_empty().id();
        let mesh = Mesh3d::default();
        let material = MeshMaterial3d::<StandardMaterial>::default();
        let rows = || StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).unwrap();
        let original = rows();
        let poses = original.pose_lifetime();
        let source = OpaqueShadowSource {
            mesh: mesh.id(),
            material: material.id(),
            members: 1,
        };
        let main = world
            .spawn((
                mesh,
                material,
                original,
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let mut state = SystemState::<Stock>::new(&mut world);
        let mut check = |world: &mut World| {
            stock_render(&state.get(world).unwrap(), main, &poses, source, None)
                .map(|current| current.render)
        };
        assert_eq!(check(&mut world), Ok(Entity::PLACEHOLDER));
        world.entity_mut(main).insert(RenderEntity::from(render));
        assert_eq!(check(&mut world), Ok(render));
        world.entity_mut(main).insert(NotShadowCaster);
        assert_eq!(check(&mut world), Err(Rejection::StockQuery(main)));
        world
            .entity_mut(main)
            .remove::<NotShadowCaster>()
            .insert(InheritedVisibility::HIDDEN);
        assert_eq!(check(&mut world), Err(Rejection::StockHidden(main)));
        world.entity_mut(main).insert(InheritedVisibility::VISIBLE);
        assert_eq!(check(&mut world), Ok(render));
        world.entity_mut(main).insert(rows());
        assert_eq!(check(&mut world), Err(Rejection::StockRowsChanged(main)));
    }
}
