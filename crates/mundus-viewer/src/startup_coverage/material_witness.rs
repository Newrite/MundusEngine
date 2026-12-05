use super::*;
use crate::{SceneIndex, render::Surface, stream::material_textures::MaterialTextures};
use bevy::{
    core_pipeline::{
        core_3d::{Opaque3d, Opaque3dBinKey},
        deferred::Opaque3dDeferred,
        prepass::OpaqueNoLightmap3dBinKey,
    },
    ecs::system::SystemParam,
    pbr::{RenderMaterialInstances, RenderMeshInstances, StaticMeshInstances},
    render::{
        mesh::RenderMesh, render_phase::ViewBinnedRenderPhases, render_resource::PipelineCache,
        view::RetainedViewEntity,
    },
};
use mundus_world::PlacementPageId;
use serde::Deserialize;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MaterialWitness {
    pub(crate) placement: String,
    pub(crate) page: PlacementPageId,
}

#[derive(PartialEq)]
pub(super) struct Draw {
    entity: Entity,
    camera: Entity,
    mesh: AssetId<Mesh>,
    material: MaterialId,
    instances: Option<u32>,
    pose: Pose,
    resolution: [u32; 2],
}

#[derive(Serialize)]
pub(super) struct Sample {
    placement: String,
    page: PlacementPageId,
    space: String,
    pose: Pose,
    pub(super) resolution: [u32; 2],
    entity: Option<u64>,
    material: Option<String>,
    mesh: Option<String>,
    member: Option<usize>,
    reason: &'static str,
    pub(super) generation: Option<u64>,
    pub(super) render_frame: Option<u32>,
    pub(super) ready: bool,
    textures: Vec<Texture>,
}

#[derive(Serialize)]
struct Texture {
    role: TextureFormat,
    id: String,
    required_mip: Option<u32>,
    resident_mip: Option<u32>,
    image: Option<String>,
    gpu: Option<String>,
    cpu_matches: bool,
    render_matches: bool,
}

#[derive(SystemParam)]
pub(super) struct Sources<'w, 's> {
    stream: Res<'w, Stream>,
    index: Res<'w, SceneIndex>,
    textures: Res<'w, TextureStream>,
    materials: Res<'w, Assets<StandardMaterial>>,
    draws: Query<
        'w,
        's,
        (
            &'static Mesh3d,
            &'static MeshMaterial3d<StandardMaterial>,
            Option<&'static StaticMeshInstances>,
        ),
    >,
}

pub(super) fn sample(
    mut probe: ResMut<StartupCoverage>,
    pilot: Res<Pilot>,
    surface: Res<Surface>,
    main: Query<&Camera, With<crate::render::MainEye>>,
    sources: Sources,
) {
    let Some(resolution) = main.single().ok().and_then(Camera::physical_target_size) else {
        probe.query = None;
        probe.ack = None;
        probe.report.material_witness = None;
        return;
    };
    let witness = probe.witness.as_ref().expect("scoped startup coverage");
    let mut sample = Sample {
        placement: witness.placement.clone(),
        page: witness.page,
        space: pilot.space.clone(),
        pose: pilot.pose,
        resolution: resolution.to_array(),
        entity: None,
        material: None,
        mesh: None,
        member: None,
        reason: "draw_pending",
        generation: None,
        render_frame: None,
        ready: false,
        textures: Vec::new(),
    };
    let request = candidate(witness, surface.main_camera, &sources, &mut sample);
    if let Some((draw, bindings)) = request {
        sample.reason = "render_pending";
        if !probe.query.as_ref().is_some_and(|request| {
            request.witness.as_ref() == Some(&draw) && request.bindings == bindings
        }) {
            probe.query = Some(Arc::new(Request {
                generation: probe.next_generation(),
                witness: Some(draw),
                bindings,
                groups: Arc::default(),
                camera: None,
                color_lods: Vec::new(),
            }));
        }
        let query = probe.query.as_ref().expect("installed witness request");
        sample.generation = Some(query.generation);
        if let Some(ack) = probe
            .ack
            .as_ref()
            .filter(|ack| ack.generation == query.generation)
        {
            sample.render_frame = Some(ack.render_frame);
            for (texture, binding) in sample.textures.iter_mut().zip(&query.bindings) {
                texture.render_matches = ack
                    .materials
                    .get(&binding.slot)
                    .is_some_and(|&(image, gpu)| binding.matches(image, gpu));
            }
            sample.ready = ack.witness_ready;
            if sample.ready {
                sample.reason = "ready";
            }
        }
    } else {
        probe.query = None;
    }
    probe.report.material_witness = Some(sample);
}

fn candidate(
    witness: &MaterialWitness,
    camera: Entity,
    sources: &Sources,
    sample: &mut Sample,
) -> Option<(Draw, Vec<Binding>)> {
    let bound = sources.stream.bound_mesh_placement_in_page(
        &sample.space,
        witness.page,
        &witness.placement,
    )?;
    let (mesh, material, instances) = sources.draws.get(bound.entity).ok()?;
    let material_id = material.id();
    if mesh.id() != bound.mesh || material_id != bound.material {
        return None;
    }
    sample.entity = Some(bound.entity.to_bits());
    sample.material = Some(crate::geometry::handle_text(material_id));
    sample.mesh = Some(crate::geometry::handle_text(bound.mesh));
    sample.member = bound.member;
    let instances = instances.map(|instances| {
        let range = instances.instance_range();
        range.end - range.start
    });
    if bound.member.is_some() != instances.is_some()
        || bound
            .member
            .zip(instances)
            .is_some_and(|(member, count)| member >= count as usize)
    {
        sample.reason = "instance_binding_pending";
        return None;
    }
    let draw = Draw {
        entity: bound.entity,
        camera,
        mesh: bound.mesh,
        material: material_id,
        instances,
        pose: sample.pose,
        resolution: sample.resolution,
    };
    let index = &*sources.index;
    let base = index
        .0
        .render_bases()
        .get(*index.2.bases.get(&bound.record.base)?)?;
    let material = sources.materials.get(material_id)?;
    if material.alpha_mode != AlphaMode::Opaque {
        sample.reason = "expected_opaque_material";
        return None;
    }
    sample.reason = "texture_pending";
    let mut bindings = Vec::with_capacity(3);
    let expected = MaterialTextures::for_base(base, &index.2);
    for (role, slot) in expected.iter() {
        let asset = index.0.textures().get(slot)?;
        let demand = sources.textures.startup_main_target(slot);
        let allocation = sources.textures.confirmed_tail(slot);
        let cpu_matches = allocation.is_some_and(|(image, _, mip)| {
            demand.as_ref().is_some_and(|target| mip <= target.required)
                && material_image(material, role).is_some_and(|handle| handle.id() == image)
                && (role != TextureFormat::MetallicRoughness
                    || (material.metallic == 1.0 && material.perceptual_roughness == 1.0))
        });
        sample.textures.push(Texture {
            role,
            id: asset.id.clone(),
            required_mip: demand.map(|target| target.required),
            resident_mip: allocation.map(|(_, _, mip)| mip),
            image: allocation.map(|(image, _, _)| crate::geometry::handle_text(image)),
            gpu: allocation.map(|(_, gpu, _)| format!("{gpu:?}")),
            cpu_matches,
            render_matches: false,
        });
        if cpu_matches && let Some((image, gpu, _)) = allocation {
            bindings.push(Binding {
                slot: (material_id, role),
                image,
                gpu,
            });
        }
    }
    (bindings.len() == expected.iter().count()).then_some((draw, bindings))
}

#[derive(SystemParam)]
pub(super) struct RenderSources<'w> {
    materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    allocators: Res<'w, MaterialBindGroupAllocators>,
    images: Res<'w, RenderAssets<GpuImage>>,
    meshes: Res<'w, RenderAssets<RenderMesh>>,
    mesh_instances: Res<'w, RenderMeshInstances>,
    material_instances: Res<'w, RenderMaterialInstances>,
    forward: Res<'w, ViewBinnedRenderPhases<Opaque3d>>,
    deferred: Res<'w, ViewBinnedRenderPhases<Opaque3dDeferred>>,
    pipelines: Res<'w, PipelineCache>,
    instances: Option<Res<'w, StaticMeshInstanceBuffers>>,
}

impl RenderSources<'_> {
    fn queued(
        &self,
        draw: &Draw,
        material: &PreparedMaterial,
        uses_normal_map: bool,
    ) -> Option<()> {
        let entity = draw.entity.into();
        if self.material_instances.instances.get(&entity)?.asset_id != draw.material.untyped() {
            return None;
        }
        let mesh = self.mesh_instances.render_mesh_queue_data(entity)?;
        let binding = mesh.material_bindings_index();
        if mesh.mesh_asset_id() != draw.mesh
            || binding.group != material.binding.group
            || binding.slot != material.binding.slot
            || uses_normal_map
                && !self
                    .meshes
                    .get(draw.mesh)?
                    .layout
                    .0
                    .contains(Mesh::ATTRIBUTE_TANGENT)
        {
            return None;
        }
        if let Some(count) = draw.instances
            && self.instances.as_ref()?.instance_count(entity, draw.mesh) != Some(count)
        {
            return None;
        }
        let view = RetainedViewEntity::new(draw.camera.into(), None, 0);
        let asset_id = draw.mesh.into();
        let pipeline = if material.properties.render_method
            == bevy::material::OpaqueRendererMethod::Deferred
        {
            let phase = self.deferred.get(&view)?;
            let batch = phase.queued_batch(entity)?;
            (batch.material_bind_group_index == Some(binding.group.0)
                && phase.has_queued_mesh(entity, batch, &OpaqueNoLightmap3dBinKey { asset_id }))
            .then_some(batch.pipeline)?
        } else {
            let phase = self.forward.get(&view)?;
            let batch = phase.queued_batch(entity)?;
            (batch.material_bind_group_index == Some(binding.group.0)
                && phase.has_queued_mesh(entity, batch, &Opaque3dBinKey { asset_id }))
            .then_some(batch.pipeline)?
        };
        self.pipelines.get_render_pipeline(pipeline)?;
        Some(())
    }

    fn binding(&self, binding: &Binding) -> Option<(AssetId<Image>, TextureId)> {
        // StandardMaterial's declared texture and sampler indices. These are
        // resolved through the prepared allocator in either binding mode.
        let (texture, sampler, format) = match binding.slot.1 {
            TextureFormat::BaseColorSrgb => (1, 2, wgpu::TextureFormat::Rgba8UnormSrgb),
            TextureFormat::NormalXy => (9, 10, wgpu::TextureFormat::Rg8Unorm),
            TextureFormat::MetallicRoughness => (5, 6, wgpu::TextureFormat::Rgba8Unorm),
        };
        let image = self.images.get(binding.image)?;
        let prepared = self.materials.get(binding.slot.0)?;
        let pair = self
            .allocators
            .get(&TypeId::of::<StandardMaterial>())?
            .sampled_texture_2d(prepared.binding, texture, sampler)?;
        let texture = &image.texture;
        (texture.id() == binding.gpu
            && texture.format() == format
            && pair == (image.texture_view.id(), image.sampler.id()))
            .then_some((binding.image, texture.id()))
    }
}

pub(super) fn confirm(
    mut proof: ResMut<RenderProof>,
    sources: RenderSources,
    frame: Res<FrameCount>,
) {
    let Some(query) = &proof.query else { return };
    let Some(draw) = &query.witness else { return };
    let materials: HashMap<_, _> = query
        .bindings
        .iter()
        .filter_map(|binding| Some((binding.slot, sources.binding(binding)?)))
        .collect();
    let uses_normal_map = query
        .bindings
        .iter()
        .any(|binding| binding.slot.1 == TextureFormat::NormalXy);
    let queued = sources
        .materials
        .get(draw.material)
        .is_some_and(|material| sources.queued(draw, material, uses_normal_map).is_some());
    let witness_ready = queued && materials.len() == query.bindings.len();
    if let Some(shot) = &proof.shot {
        shot.attest(frame.0, query.generation, witness_ready);
    }
    proof.ack = Some(Acknowledgement {
        generation: query.generation,
        render_frame: frame.0,
        materials,
        group_query: query.groups.clone(),
        groups: 0,
        color_lods: StaticColorCoverage::default(),
        witness_ready,
    });
}
