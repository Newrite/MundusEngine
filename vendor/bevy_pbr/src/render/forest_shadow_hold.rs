//! Retain both choices of a fixed opaque C3 packet. Authorizing an earlier cull
//! additionally requires restoring current visibility before mesh/light extraction.
use super::*;
use bevy_render::render_resource::RenderPipeline;

struct Original {
    warm: WarmOpaqueShadowDraw,
    pipeline: RenderPipeline,
    model: BindGroup,
    material: Option<BindGroup>,
    vertex: Buffer,
    index: Buffer,
}

/// Complete stock fallback for the same packed roster, captured with the
/// ordinary phase intact. Suballocated rows are reusable only after validating
/// their current owners. Owning a buffer handle alone does not pin its contents.
pub struct ForestShadowStandby {
    roster: Arc<ForestShadowRoster>,
    originals: Vec<Original>,
    meshes: Vec<AssetId<Mesh>>,
}

impl ForestShadowStandby {
    /// Call after stock phase preparation. A batched singleton cannot be issued
    /// independently with the static model ABI, so it denies the whole standby.
    pub fn capture(
        world: &World,
        view: &ShadowOverlayView,
        roster: &Arc<ForestShadowRoster>,
        gate: &mut (&'static str, Option<MainEntity>),
    ) -> Option<Self> {
        *gate = ("stock direct C3 view bindings pending", None);
        let stock = ShadowDepthSeedDraws::new(world, view)?;
        let mut originals = Vec::with_capacity(roster.members.len());
        for member in &roster.members {
            *gate = (
                "stock singleton has no independent static model",
                Some(member.main),
            );
            let poses = member.poses.as_ref()?;
            *gate = (
                "original prepared rigid stock item unavailable",
                Some(member.main),
            );
            let warm = WarmOpaqueShadowDraw::capture_entity(
                world,
                view,
                member.main,
                member.render,
                poses.clone(),
            )?;
            *gate = (
                "original independent stock GPU bindings unavailable",
                Some(member.main),
            );
            let draw = warm.observed_draw();
            let pipeline = stock
                .opaque
                .pipelines?
                .get_render_pipeline(draw.cached_pipeline)?
                .clone();
            let (model, instances) =
                stock
                    .models
                    .opaque_packet_rows(member.main, poses, member.source)?;
            let geom = ShadowDrawGeometry::get(
                draw.effective_mesh,
                stock.opaque.meshes?,
                stock.opaque.allocator?,
            )?;
            let (_, vertex, index) = geom.stock_indexed()?;
            let material = if let Some(id) = draw.material_binding {
                let prepared = stock
                    .opaque
                    .prepared_materials?
                    .get(member.source.material.untyped())?;
                let group = stock
                    .opaque
                    .standard_materials?
                    .get(prepared.binding.group)?
                    .bind_group()?;
                if group.id() != id {
                    return None;
                }
                Some(group.clone())
            } else {
                None
            };
            if draw.pipeline != pipeline.id()
                || draw.model_binding != model.id()
                || draw.instances != instances
                || draw.vertex_buffer != vertex.buffer.id()
                || draw.index_buffer != index.buffer.id()
            {
                return None;
            }
            originals.push(Original {
                warm,
                pipeline,
                model,
                material,
                vertex: vertex.buffer.clone(),
                index: index.buffer.clone(),
            });
        }
        let mut meshes: Vec<_> = roster.members.iter().map(|m| m.source.mesh).collect();
        meshes.sort_unstable();
        meshes.dedup();
        *gate = ("complete original stock bins captured", None);
        Some(Self {
            roster: roster.clone(),
            originals,
            meshes,
        })
    }

    /// Revalidate every original against this frame's ordinary C3 visibility,
    /// specialization, effective LOD, model/geometry allocations and material.
    /// This consumes current stock visibility; callers cannot use it to remove
    /// those inputs earlier in the same frame.
    pub fn restore<'w>(
        &'w self,
        world: &'w World,
        view: &ShadowOverlayView,
        roster: &Arc<ForestShadowRoster>,
    ) -> Option<ForestShadowRestore<'w>> {
        if !Arc::ptr_eq(&self.roster, roster) {
            return None;
        }
        for (original, member) in self.originals.iter().zip(&roster.members) {
            if original.warm.current(world, view)? != member.source {
                return None;
            }
        }
        let binds = RigidShadowReplay::new(world, view.view)?;
        Some(ForestShadowRestore {
            view: view.clone(),
            binds,
            originals: &self.originals,
            meshes: &self.meshes,
            covered: &self.roster.others,
        })
    }
}

/// A complete current direct stock restore, borrowing the render world through
/// encoding. The pass owner must exclusively select this or ordinary stock.
pub struct ForestShadowRestore<'w> {
    view: ShadowOverlayView,
    binds: RigidShadowReplay<'w>,
    originals: &'w [Original],
    meshes: &'w [AssetId<Mesh>],
    covered: &'w Arc<CoveredShadowCasters>,
}

impl<'w> ForestShadowRestore<'w> {
    /// Issue only inside the stock pass for this exact frame/attachment.
    pub fn record(self, view: &ShadowOverlayView, pass: &mut TrackedRenderPass<'w>) -> bool {
        if self.view != *view {
            return false;
        }
        let binds = self.binds;
        for original in self.originals {
            let draw = original.warm.observed_draw();
            pass.set_item_pipeline(draw.cached_pipeline, &original.pipeline);
            pass.set_bind_group(0, binds.view_group, &binds.view_offsets);
            pass.set_bind_group(1, binds.empty_group, &[]);
            pass.set_bind_group(2, &original.model, &[]);
            pass.set_bind_group(
                3,
                original.material.as_ref().unwrap_or(binds.empty_group),
                &[],
            );
            pass.set_vertex_buffer(0, original.vertex.slice(draw.vertex_offset..));
            pass.set_index_buffer(original.index.slice(..), draw.index_format);
            pass.draw_indexed(draw.indices.clone(), 0, draw.instances.clone());
        }
        true
    }
}

/// Physical packet and storage owner observed after all its indexed draws issued.
pub struct ForestShadowHeld {
    issued: Arc<Draw>,
    inputs: Inputs,
    completed: Arc<AtomicBool>,
}

#[derive(Clone)]
pub(super) struct Inputs {
    model_generation: Arc<()>,
    mesh_generation: u64,
    pipeline: RenderPipeline,
}
impl Inputs {
    fn read(world: &World, draw: &Draw) -> Option<Self> {
        Some(Self {
            model_generation: world
                .get_resource::<StaticMeshInstanceBuffers>()?
                .depth_generation(draw.storage)?,
            mesh_generation: world
                .get_resource::<MeshAllocator>()?
                .content_generation()?,
            pipeline: world
                .get_resource::<PipelineCache>()?
                .get_render_pipeline(draw.cached)?
                .clone(),
        })
    }
    fn matches(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.model_generation, &other.model_generation)
            && self.mesh_generation == other.mesh_generation
            && self.pipeline.id() == other.pipeline.id()
    }
}

fn complete_issue(committed: bool, expected: usize, issued: u32) -> bool {
    committed && issued != 0 && usize::try_from(issued) == Ok(expected)
}

impl ForestShadowHeld {
    /// Capture after submission of this frame's successful full D32 pass. The
    /// completion callback is shared for the lifetime of the held generation.
    pub fn capture(world: &World, packet: &ForestShadowPacket) -> Option<Self> {
        let draw = packet.draw.as_ref()?;
        if !packet.current_held_pass(world) {
            return None;
        }
        let held = Self {
            issued: draw.clone(),
            inputs: packet.held_inputs.clone()?,
            completed: Default::default(),
        };
        let completed = held.completed.clone();
        world
            .get_resource::<bevy_render::renderer::RenderQueue>()?
            .on_submitted_work_done(move || completed.store(true, Ordering::Release));
        Some(held)
    }

    /// The prior packet completed on the actual render queue.
    pub fn completed(&self) -> bool {
        self.completed.load(Ordering::Acquire)
    }

    /// Reuse a physically completed packet after an independent restore has
    /// checked every original. Resolve the single target afresh; repeating
    /// stock specialization/classification for the same originals is unnecessary.
    pub fn prepare_from_restore(
        &self,
        world: &World,
        restore: &ForestShadowRestore<'_>,
        storage: MainEntity,
        target: OpaqueShadowSource,
        poses: &Weak<[Affine3A]>,
        relative_ranges: &[Range<u32>],
    ) -> Option<ForestShadowPacket> {
        let old = &self.issued;
        let view = &restore.view;
        if !self.completed()
            || !(1..=i32::MAX as u32).contains(&view.frame.wrapping_sub(old.view.frame))
            || !old.view.same_layout(view)
            || old.storage != storage
            || old.target != target
            || !Arc::ptr_eq(&old.covered, restore.covered)
            || world
                .get_resource::<crate::ShadowMaskBypass>()
                .is_some_and(|b| b.view == Some(view.retained))
        {
            return None;
        }
        let carrier = restore.originals.first()?.warm.observed_draw();
        if carrier.entity != old.carrier
            || carrier.cached_pipeline != old.cached
            || carrier.pipeline != self.inputs.pipeline.id()
        {
            return None;
        }
        let inputs = Inputs::read(world, old)?;
        if !inputs.matches(&self.inputs) {
            return None;
        }
        let models = world.get_resource::<StaticMeshInstanceBuffers>()?;
        let (model, owner) = models.opaque_packet_rows(storage, poses, target)?;
        let ranges = packet_ranges(owner, relative_ranges)?;
        if model.id() != old.model.id() || ranges != old.ranges {
            return None;
        }
        if carrier.material_binding.is_some() {
            let material = world
                .get_resource::<ErasedRenderAssets<PreparedMaterial>>()?
                .get(target.material.untyped())?;
            if target.material != carrier.material
                || models.bound_material_slot(storage) != Some(material.binding.slot)
            {
                return None;
            }
        }
        let meshes = world.get_resource::<RenderAssets<RenderMesh>>()?;
        let geometry = ShadowDrawGeometry::get(target.mesh, meshes, world.get_resource()?)?;
        let (mesh, vertex, index) = geometry.stock_indexed()?;
        if !restore.meshes.iter().all(|id| {
            meshes
                .get(*id)
                .is_some_and(|source| crate::render::mesh::compatible_static_layout(source, mesh))
        }) {
            return None;
        }
        let RenderMeshBufferInfo::Indexed {
            count,
            index_format,
        } = mesh.buffer_info
        else {
            return None;
        };
        let end = index.range.start.checked_add(count)?;
        let offset =
            u64::from(vertex.range.start).checked_mul(mesh.layout.0.layout().array_stride)?;
        let pipeline = world
            .get_resource::<PipelineCache>()?
            .get_render_pipeline_descriptor(old.cached);
        if end > index.range.end
            || (index.range.start..end) != old.indices
            || index_format != old.format
            || vertex.buffer.id() != old.vertex.id()
            || index.buffer.id() != old.index.id()
            || offset != old.offset
            || !uses_cooked_positions(pipeline, &mesh.layout.0)
        {
            return None;
        }
        Some(ForestShadowPacket {
            draw: Some(Arc::new(Draw {
                view: view.clone(),
                storage,
                target,
                carrier: old.carrier,
                cached: old.cached,
                covered: old.covered.clone(),
                model,
                vertex: vertex.buffer.clone(),
                offset,
                index: index.buffer.clone(),
                format: index_format,
                indices: index.range.start..end,
                ranges,
                issued: Default::default(),
                completed_pass: Default::default(),
            })),
            committed: false,
            held_inputs: Some(inputs),
        })
    }

    /// Both the complete current stock restore and a new, fully resolved packet
    /// are mandatory. The previous layout/physical command is an input, never
    /// permission to queue or cull on a later frame by itself.
    pub fn matches_inputs(
        &self,
        packet: &ForestShadowPacket,
        restore: &ForestShadowRestore<'_>,
    ) -> bool {
        let Some(now) = packet.draw.as_deref() else {
            return false;
        };
        let old = &self.issued;
        (1..=i32::MAX as u32).contains(&now.view.frame.wrapping_sub(old.view.frame))
            && now.view == restore.view
            && old.view.same_layout(&now.view)
            && old.storage == now.storage
            && old.target == now.target
            && old.carrier == now.carrier
            && Arc::ptr_eq(&old.covered, &now.covered)
            && Arc::ptr_eq(&now.covered, restore.covered)
            && old.cached == now.cached
            && old.model.id() == now.model.id()
            && old.vertex.id() == now.vertex.id()
            && old.offset == now.offset
            && old.index.id() == now.index.id()
            && old.format == now.format
            && old.indices == now.indices
            && old.ranges == now.ranges
            && packet
                .held_inputs
                .as_ref()
                .is_some_and(|current| self.inputs.matches(current))
    }
}

impl ForestShadowPacket {
    /// Snapshot mutable suballocations at preparation time for an opt-in held sample.
    pub fn observe_hold_inputs(&mut self, world: &World) {
        self.held_inputs = self
            .draw
            .as_deref()
            .and_then(|draw| Inputs::read(world, draw));
    }
    /// Recheck the same allocations after the physical pass. A later generation
    /// may have reused a range in the same buffer or updated the same model page.
    pub fn current_held_pass(&self, world: &World) -> bool {
        self.draw.as_ref().is_some_and(|draw| {
            world
                .get_resource::<FrameCount>()
                .is_some_and(|frame| self.complete_pass(frame.0))
                && ShadowOverlayView::prepared(world, draw.view.view).as_ref() == Some(&draw.view)
                && self.held_inputs.as_ref().is_some_and(|prepared| {
                    Inputs::read(world, draw).is_some_and(|current| prepared.matches(&current))
                })
        })
    }
    /// Every range was encoded exactly once in this frame's complete, successful
    /// full primary C3 pass. Hardware completion is tracked separately.
    pub fn complete_pass(&self, frame: u32) -> bool {
        self.draw.as_ref().is_some_and(|draw| {
            draw.view.frame == frame
                && draw.completed_pass.load(Ordering::Acquire)
                && complete_issue(
                    self.committed,
                    draw.ranges.len(),
                    draw.issued.load(Ordering::Relaxed),
                )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_c3_receiver_attachment_clip_or_bias_denies_held_layout() {
        let mut world = World::new();
        let light = world.spawn_empty().id().into();
        let eye = world.spawn_empty().id().into();
        let other = world.spawn_empty().id().into();
        let view = ShadowOverlayView {
            view: world.spawn_empty().id(),
            retained: RetainedViewEntity::new(light, Some(eye), 3),
            frame: 4,
            stock_texture: TextureId::new(),
            layer: 3,
            light_index: 0,
            size: [1024; 2],
            clip_from_world: [0; 16],
            depth_bias: 0,
            normal_bias: 1,
        };
        let next = ShadowOverlayView {
            frame: 5,
            ..view.clone()
        };
        assert!(view.same_layout(&next));
        for changed in [
            ShadowOverlayView {
                retained: RetainedViewEntity::new(light, Some(other), 3),
                ..next.clone()
            },
            ShadowOverlayView {
                retained: RetainedViewEntity::new(light, Some(eye), 2),
                ..next.clone()
            },
            ShadowOverlayView {
                retained: RetainedViewEntity::new(other, Some(eye), 3),
                ..next.clone()
            },
            ShadowOverlayView {
                stock_texture: TextureId::new(),
                ..next.clone()
            },
            ShadowOverlayView {
                layer: 2,
                ..next.clone()
            },
            ShadowOverlayView {
                clip_from_world: [1; 16],
                ..next.clone()
            },
            ShadowOverlayView {
                normal_bias: 2,
                ..next.clone()
            },
        ] {
            assert!(!view.same_layout(&changed));
        }

        let packet = ForestShadowPacket::default();
        packet.finish_full_pass(view.view, view.frame);
        assert!(!packet.complete_pass(view.frame));
        assert!(ForestShadowHeld::capture(&world, &packet).is_none());
    }
    #[test]
    fn retained_packet_requires_every_and_only_its_authorized_draws() {
        for args in [
            (false, 1, 1),
            (true, 0, 0),
            (true, 4, 0),
            (true, 4, 3),
            (true, 4, 5),
        ] {
            assert!(!complete_issue(args.0, args.1, args.2));
        }
        assert!(complete_issue(true, 4, 4));
    }
}
