use std::{
    any::TypeId,
    fs::File,
    io::{BufWriter, Write},
    path::Path,
};

use bevy::{
    camera::visibility::VisibleEntities, ecs::system::SystemParam, material::OpaqueRendererMethod,
    pbr::StaticMeshInstances, prelude::*, window::PrimaryWindow,
};
use mundus_world::{BaseGeometry, NativeWorld, PlacementMarker, Pose};

use super::batch::{BatchProbe, Draw};
use crate::{
    geometry::MeshStream,
    pose,
    render::Surface,
    stream::{PlacementIdentity, Stream},
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct PlacementKey {
    space: &'static str,
    id: &'static str,
    base: &'static str,
    marker: Option<PlacementMarker>,
}

const WEST: PlacementKey = PlacementKey {
    space: "courtyard",
    id: "sculpture-west",
    base: "sculpture",
    marker: Some(PlacementMarker::Inspectable),
};
const EAST: PlacementKey = PlacementKey {
    space: "courtyard",
    id: "sculpture-east",
    base: "sculpture",
    marker: None,
};
const OBELISK: PlacementKey = PlacementKey {
    space: "courtyard",
    id: "obelisk",
    base: "obelisk",
    marker: None,
};
const OBSERVATORY: PlacementKey = PlacementKey {
    space: "observatory",
    id: "sculpture",
    base: "sculpture",
    marker: None,
};

#[derive(Clone, Copy)]
struct Binding {
    key: PlacementKey,
    entity: Entity,
    member: Option<usize>,
    pose: Pose,
    mesh: AssetId<Mesh>,
    material: AssetId<StandardMaterial>,
    lod: usize,
    main_visible: bool,
    portal_visible: bool,
    budget_hold: bool,
    spatial_lod: bool,
}

impl Binding {
    fn same_record(self, other: Self) -> bool {
        self.key == other.key && self.pose == other.pose && self.member == other.member
    }
}

type Placements<'w, 's> = Query<
    'w,
    's,
    (
        &'static Mesh3d,
        &'static MeshMaterial3d<StandardMaterial>,
        &'static Transform,
        &'static GlobalTransform,
        Option<&'static PlacementIdentity>,
        Option<&'static StaticMeshInstances>,
    ),
>;

#[derive(SystemParam)]
pub(crate) struct Geometry<'w, 's> {
    stream: Option<ResMut<'w, MeshStream>>,
    surface: Option<Res<'w, Surface>>,
    batch: Option<Res<'w, BatchProbe>>,
    materials: Option<Res<'w, Assets<StandardMaterial>>>,
    primary_window: Query<'w, 's, &'static Window, With<PrimaryWindow>>,
    visibility: Query<'w, 's, &'static VisibleEntities>,
    placements: Placements<'w, 's>,
    entities: Query<'w, 's, Entity>,
}

impl Geometry<'_, '_> {
    fn runtime(&self) -> Result<&MeshStream, String> {
        self.stream
            .as_deref()
            .ok_or_else(|| "missing mesh streaming resource".into())
    }

    pub(super) fn settled(&self) -> bool {
        self.stream.as_ref().is_some_and(|stream| stream.settled())
    }

    pub(super) fn flush(&mut self) -> std::io::Result<()> {
        if let Some(stream) = self.stream.as_deref_mut() {
            stream.flush()?;
        }
        Ok(())
    }

    fn surface(&self) -> Result<&Surface, String> {
        self.surface
            .as_deref()
            .ok_or_else(|| "missing camera surface".into())
    }

    fn visible(&self, camera: Entity, entity: Entity) -> Result<bool, String> {
        self.visibility
            .get(camera)
            .map(|visible| visible.get(TypeId::of::<Mesh3d>()).contains(&entity))
            .map_err(|error| format!("missing visibility for camera {camera}: {error}"))
    }

    fn binding(&self, rooms: &Stream, key: PlacementKey) -> Result<Binding, String> {
        let placement = rooms
            .mesh_placement(key.space, key.id)
            .ok_or_else(|| format!("missing bound placement {}/{}", key.space, key.id))?;
        let crate::stream::BoundPlacement {
            record,
            entity,
            mesh,
            material,
            member,
            lod_pixels,
            ..
        } = placement;
        let (render_mesh, render_material, local, global, identity, group) =
            self.placements.get(entity).map_err(|error| {
                format!(
                    "missing rendering components for {}/{}: {error}",
                    key.space, key.id
                )
            })?;
        let correct_pose = match (member, identity, group) {
            (None, Some(identity), None) => {
                identity.space.as_ref() == key.space
                    && identity.record.as_ref() == record
                    && record.pose == pose(*local)
            }
            (Some(offset), None, Some(group)) => {
                group.transforms().get(offset).is_some_and(|instance| {
                    global.affine() * *instance == crate::transform(record.pose).compute_affine()
                })
            }
            _ => false,
        };
        if record.id != key.id
            || record.base != key.base
            || record.marker != key.marker
            || !correct_pose
        {
            return Err(format!(
                "wrong placement record or draw transform on {}/{}",
                key.space, key.id
            ));
        }
        let stream = self.runtime()?;
        let lod = stream
            .draw_level(key.base, lod_pixels)
            .ok_or_else(|| format!("missing GPU LOD for {}/{}", key.space, key.id))?;
        if mesh != render_mesh.id()
            || material != render_material.id()
            || stream.handle(key.base, lod) != Some(mesh)
        {
            return Err(format!("wrong GPU binding for {}/{}", key.space, key.id));
        }
        let surface = self.surface()?;
        Ok(Binding {
            key,
            entity,
            member,
            pose: record.pose,
            mesh,
            material,
            lod,
            main_visible: self.visible(surface.main_camera, entity)?,
            portal_visible: surface.active && self.visible(surface.portal_camera, entity)?,
            budget_hold: stream.budget_held(key.base),
            spatial_lod: lod_pixels.is_some(),
        })
    }

    fn observed_instances(&self, west: Binding, draw: Draw) -> Result<Option<usize>, String> {
        let probe = self.batch.as_ref().ok_or("missing render batch probe")?;
        let materials = self.materials.as_ref().ok_or("missing render materials")?;
        let Some(material) = materials.get(west.material) else {
            return Ok(None);
        };
        let deferred = material.opaque_render_method == OpaqueRendererMethod::Deferred;
        let count = probe.instances(self.surface()?.main_camera, west.mesh, draw, deferred);
        if count.is_some_and(|n| n != 2) {
            return Err(format!(
                "expected exactly two courtyard sculpture instances, got {count:?}"
            ));
        }
        Ok(count)
    }

    fn static_instances(&self, binding: Binding) -> Result<Option<usize>, String> {
        if binding.member.is_none() {
            return Ok(Some(0));
        }
        self.observed_instances(
            binding,
            Draw::Static {
                entity: binding.entity,
                visible: binding.main_visible,
            },
        )
    }

    fn courtyard(&self, rooms: &Stream) -> Result<[Binding; 3], String> {
        let west = self.binding(rooms, WEST)?;
        let east = self.binding(rooms, EAST)?;
        if west.mesh != east.mesh
            || west.material != east.material
            || match (west.member, east.member) {
                (None, None) => west.entity == east.entity,
                (Some(a), Some(b)) => west.entity != east.entity || a == b,
                _ => true,
            }
            || west.pose == east.pose
        {
            return Err(
                "courtyard sculptures must share render assets and have distinct placements".into(),
            );
        }
        Ok([west, east, self.binding(rooms, OBELISK)?])
    }
}

#[derive(Clone, Copy)]
pub(super) enum MeshView {
    Near,
    Culled,
    Far,
}

impl MeshView {
    fn event(self) -> &'static str {
        match self {
            Self::Near => "near",
            Self::Culled => "culled",
            Self::Far => "far",
        }
    }

    pub(super) fn camera(self, rooms: &Stream, geometry: &Geometry) -> Result<Transform, String> {
        let center = rooms
            .mesh_bounds(WEST.space, WEST.id)
            .ok_or("cannot position the geometry camera without the west sculpture bounds")?
            .center;
        let window = geometry.primary_window.single().map_err(|error| {
            format!("could not read the primary window for mesh capture ({error})")
        })?;
        Ok(self.camera_at(center, window.physical_size().y))
    }

    fn camera_at(self, center: Vec3, viewport_height: u32) -> Transform {
        let offset = match self {
            Self::Near | Self::Culled => Vec3::new(0.0, 0.25, 2.4),
            Self::Far => {
                // At 600 pixels this view clears the wall and requests a
                // simplified tier. Keep its pixel footprint when resolution rises.
                let scale = (viewport_height as f32 / 600.0).max(1.0);
                Vec3::new(0.0, 0.50, 1.0).normalize() * (37.0 * scale)
            }
        };
        let direction = match self {
            Self::Culled => offset,
            Self::Near | Self::Far => -offset,
        };
        Transform::from_translation(center + offset).looking_to(direction, Vec3::Y)
    }
}

struct InitialRoom {
    bindings: [Binding; 3],
    coarse_mesh: AssetId<Mesh>,
}

pub(super) struct MeshProof {
    coarse_lod: usize,
    trace: BufWriter<File>,
    initial: Option<InitialRoom>,
    reloaded: Option<Binding>,
    near: Option<Binding>,
}

impl MeshProof {
    pub(super) fn new(index: &NativeWorld, directory: &Path) -> Result<Self, String> {
        if index.spawn.space != WEST.space
            || ![WEST, OBELISK].iter().all(|key| {
                index.render_bases().iter().any(|base| {
                    base.id == key.base
                        && matches!(&base.geometry, BaseGeometry::Mesh { mesh } if mesh == key.base)
                })
            })
            || !index
                .meshes()
                .iter()
                .any(|mesh| mesh.id == OBELISK.base && mesh.lods.len() == 1)
        {
            return Err(
                "Portal Lab requires its courtyard sculpture and obelisk mesh bases".into(),
            );
        }
        let coarse_lod = index
            .meshes()
            .iter()
            .find(|mesh| mesh.id == WEST.base && mesh.lods.len() >= 2)
            .ok_or("Portal Lab requires a sculpture mesh with multiple LODs")?
            .lods
            .len()
            - 1;
        let mut trace = BufWriter::new(
            File::create(directory.join("mesh-route.csv")).map_err(|e| e.to_string())?,
        );
        writeln!(
            trace,
            "event,space,placement,base,entity,mesh_handle,material_handle,lod,marker,main_visible,portal_visible,budget_hold,bin_instances,x,y,z,qx,qy,qz,qw"
        ).map_err(|error| error.to_string())?;
        Ok(Self {
            coarse_lod,
            trace,
            initial: None,
            reloaded: None,
            near: None,
        })
    }

    pub(super) fn start(&mut self, rooms: &Stream, geometry: &Geometry) -> Result<bool, String> {
        if self.initial.is_some() {
            return Ok(true);
        }
        let bindings @ [west, east, _] = geometry.courtyard(rooms)?;
        let coarse_mesh = self.coarse_mesh(geometry)?;
        let draw = if west.member.is_some() {
            Draw::Static {
                entity: west.entity,
                visible: true,
            }
        } else {
            Draw::Automatic([west.entity, east.entity])
        };
        let Some(instances) = geometry.observed_instances(west, draw)? else {
            return Ok(false);
        };
        for binding in bindings {
            self.write(
                "spawn",
                binding,
                if binding.key.base == WEST.base {
                    instances
                } else {
                    0
                },
            )?;
        }
        self.initial = Some(InitialRoom {
            bindings,
            coarse_mesh,
        });
        Ok(true)
    }

    pub(super) fn released(&mut self, rooms: &Stream, geometry: &Geometry) -> Result<bool, String> {
        let initial = self
            .initial
            .as_ref()
            .ok_or("missing initial courtyard bindings")?;
        if self.coarse_mesh(geometry)? != initial.coarse_mesh {
            return Err("courtyard eviction changed the pinned sculpture mesh".into());
        }
        if initial
            .bindings
            .iter()
            .any(|binding| geometry.entities.contains(binding.entity))
        {
            return Err("courtyard eviction left a former placement entity alive".into());
        }
        let runtime = geometry.runtime()?;
        if !runtime.demand_withdrawn(OBELISK.base) {
            return Ok(false);
        }
        let obelisk = initial.bindings[2];
        let event = match runtime.standby_handle(OBELISK.base, obelisk.lod) {
            Some(mesh) if mesh == obelisk.mesh => "detached_warm",
            Some(_) => return Err("withdrawn obelisk changed its exact standby mesh ID".into()),
            None if runtime.retirement_pending(obelisk.mesh) => return Ok(false),
            None => "released",
        };
        self.write(event, geometry.binding(rooms, OBSERVATORY)?, 0)?;
        Ok(true)
    }

    pub(super) fn reload(&mut self, rooms: &Stream, geometry: &Geometry) -> Result<bool, String> {
        let initial = self
            .initial
            .as_ref()
            .ok_or("missing initial courtyard bindings")?;
        let bindings = geometry.courtyard(rooms)?;
        if self.coarse_mesh(geometry)? != initial.coarse_mesh
            || bindings
                .iter()
                .zip(initial.bindings)
                .any(|(after, before)| !after.same_record(before) || after.entity == before.entity)
        {
            return Err("courtyard reload changed a record or reused a despawned entity".into());
        }
        let (before, after) = (initial.bindings[2], bindings[2]);
        if after.mesh != before.mesh {
            let runtime = geometry.runtime()?;
            if runtime.standby_handle(OBELISK.base, before.lod) == Some(before.mesh) {
                return Err("courtyard reload bypassed the valid exact standby mesh".into());
            }
            if runtime.retirement_pending(before.mesh) {
                return Ok(false);
            }
        }
        let Some(count) = geometry.static_instances(bindings[0])? else {
            return Ok(false);
        };
        for binding in bindings {
            self.write(
                "reload",
                binding,
                if binding.member.is_some() { count } else { 0 },
            )?;
        }
        self.reloaded = Some(bindings[0]);
        Ok(true)
    }

    pub(super) fn open(&mut self, rooms: &Stream, geometry: &Geometry) -> Result<bool, String> {
        let west = geometry.binding(rooms, WEST)?;
        let observatory = geometry.binding(rooms, OBSERVATORY)?;
        if (west.lod == observatory.lod && west.mesh != observatory.mesh)
            || !observatory.portal_visible
        {
            return Err(
                "main and portal bindings must share each GPU tier and the portal draw must be visible".into(),
            );
        }
        let Some(count) = geometry.static_instances(west)? else {
            return Ok(false);
        };
        self.write("open", west, count)?;
        self.write("open", observatory, 0)?;
        Ok(true)
    }

    pub(super) fn checkpoint(
        &mut self,
        rooms: &Stream,
        geometry: &Geometry,
        view: MeshView,
        captured: bool,
    ) -> Result<bool, String> {
        let binding = geometry.binding(rooms, WEST)?;
        let reloaded = self.reloaded.ok_or("missing reloaded west sculpture")?;
        if !binding.same_record(reloaded)
            || binding.entity != reloaded.entity
            || binding.material != reloaded.material
        {
            return Err("the selected sculpture changed while switching visibility or LOD".into());
        }
        let valid = match view {
            MeshView::Near => binding.main_visible && (binding.lod == 0 || binding.budget_hold),
            MeshView::Culled => {
                !binding.main_visible && (binding.spatial_lod || binding.lod == self.coarse_lod)
            }
            MeshView::Far => {
                let near = self.near.ok_or("missing near sculpture checkpoint")?;
                binding.main_visible
                    && binding.lod > 0
                    && (near.lod != 0 || near.mesh != binding.mesh)
            }
        };
        if !valid {
            return Err(format!(
                "mesh {}: unexpected visibility or LOD for {}/{} (visible={}, level={}, budget_hold={})",
                view.event(),
                binding.key.space,
                binding.key.id,
                binding.main_visible,
                binding.lod,
                binding.budget_hold,
            ));
        }
        let Some(count) = geometry.static_instances(binding)? else {
            return Ok(false);
        };
        if captured {
            self.write(view.event(), binding, count)?;
            if matches!(view, MeshView::Near) {
                self.near = Some(binding);
            }
        }
        Ok(true)
    }

    fn coarse_mesh(&self, geometry: &Geometry) -> Result<AssetId<Mesh>, String> {
        geometry
            .runtime()?
            .handle(WEST.base, self.coarse_lod)
            .ok_or_else(|| "missing pinned sculpture mesh".into())
    }

    fn write(&mut self, event: &str, binding: Binding, bin_instances: usize) -> Result<(), String> {
        let Binding {
            key,
            entity,
            member: _,
            pose,
            mesh,
            material,
            lod,
            main_visible,
            portal_visible,
            budget_hold,
            spatial_lod: _,
        } = binding;
        let (
            AssetId::Index { index: mesh, .. },
            AssetId::Index {
                index: material, ..
            },
        ) = (mesh, material)
        else {
            return Err("Portal Lab expects streamed asset handles with runtime indices".into());
        };
        let marker = match key.marker {
            Some(PlacementMarker::Inspectable) => "inspectable",
            None => "",
        };
        let [x, y, z] = pose.translation;
        let [qx, qy, qz, qw] = pose.rotation;
        writeln!(self.trace, "{event},{},{},{},{},{},{},{lod},{marker},{main_visible},{portal_visible},{budget_hold},{bin_instances},{x},{y},{z},{qx},{qy},{qz},{qw}",
            key.space, key.id, key.base, entity.to_bits(), mesh.to_bits(), material.to_bits())
            .and_then(|_| self.trace.flush())
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_world::WorldIndex;

    #[test]
    fn mesh_proof_rejects_a_missing_fixture_mesh() {
        let index = WorldIndex::from_bytes(include_bytes!(
            "../../../../data/portal-lab/world/portal-lab/index.json"
        ))
        .unwrap();
        let index = crate::test_content::portal_world(std::sync::Arc::new(index));
        let directory = tempfile::tempdir().unwrap();
        assert!(MeshProof::new(&index, directory.path()).is_ok());
        let mut missing = index.header().as_ref().clone();
        missing.meshes.retain(|mesh| mesh.id != OBELISK.base);
        assert!(index.with_header(std::sync::Arc::new(missing)).is_err());
    }

    #[test]
    fn mesh_probe_moves_at_fixed_projection_and_culls_by_turning() {
        let center = Vec3::new(-2.2, 0.9, 2.7);
        let near = MeshView::Near.camera_at(center, 600);
        let culled = MeshView::Culled.camera_at(center, 600);
        let far = MeshView::Far.camera_at(center, 600);
        assert_eq!(near.translation, culled.translation);
        assert!(near.forward().dot(*culled.forward()) < -0.999);
        for eye in [near, far] {
            assert!(eye.forward().dot((center - eye.translation).normalize()) > 0.999);
        }
        assert!(far.translation.distance(center) > 10.0 * near.translation.distance(center));
    }

    #[test]
    fn mesh_probe_far_frames_the_authored_sculptures_at_each_viewport_height() {
        use crate::texture::{SubjectBounds, TextureView};

        let index = WorldIndex::from_bytes(include_bytes!(
            "../../../../data/portal-lab/world/portal-lab/index.json"
        ))
        .unwrap();
        let scene = mundus_world::SpaceScene::from_bytes(include_bytes!(
            "../../../../data/portal-lab/world/portal-lab/spaces/courtyard.json"
        ))
        .unwrap();
        let asset = index
            .meshes
            .iter()
            .find(|asset| asset.id == WEST.base)
            .unwrap();
        let bounds = [WEST, EAST].map(|key| {
            let placement = scene.placements.iter().find(|p| p.id == key.id).unwrap();
            SubjectBounds::authored_mesh(crate::transform(placement.pose), asset.bounds)
        });
        let diameter =
            (Vec3::from_array(asset.bounds.max) - Vec3::from_array(asset.bounds.min)).max_element();
        for size in [
            UVec2::new(960, 600),
            UVec2::new(1280, 720),
            UVec2::new(2560, 1440),
            UVec2::new(3840, 2160),
        ] {
            let far = TextureView::main(MeshView::Far.camera_at(bounds[0].center, size.y), size);
            for subject in &bounds {
                let pixels = far
                    .pixels(subject)
                    .expect("sculpture framed by far checkpoint");
                assert!(
                    asset.lods[1].error * pixels as f32 <= diameter,
                    "{size}: {pixels} px"
                );
                assert!(
                    asset.lods[2].error * pixels as f32 > diameter,
                    "{size}: {pixels} px"
                );
            }
        }
    }
}
