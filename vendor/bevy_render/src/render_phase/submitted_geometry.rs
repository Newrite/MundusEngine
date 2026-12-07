//! Request-scoped provenance from native geometry commands.
use super::TrackedRenderPass;
use crate::{
    render_resource::{Buffer, TextureId, TextureView, TextureViewId},
    sync_world::MainEntity,
    view::RetainedViewEntity,
};
use bevy_asset::AssetId;
use bevy_ecs::{entity::Entity, prelude::Resource};
use bevy_mesh::Mesh;
use core::ops::Range;
use std::sync::Mutex;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GeometryConsumer {
    Main,
    Directional,
    Planar,
}

#[derive(Clone, Copy)]
pub struct GeometryView {
    pub consumer: GeometryConsumer,
    pub view: Entity,
    pub retained: RetainedViewEntity,
    pub pass: &'static str,
}

#[derive(Clone, Copy)]
pub enum GeometryPassState {
    Raster,
    Retained {
        source_frame: u32,
    },
    ClearOnly,
    Restored {
        source_frame: u32,
    },
    RasterWithDepthSeed {
        generation: u64,
        covered_groups: usize,
    },
}

pub struct GeometryPassReceipt {
    pub view: GeometryView,
    pub state: GeometryPassState,
    pub directional: Option<DirectionalGeometrySource>,
    pub draws: Vec<SubmittedMesh>,
    pub proxies: Vec<SubmittedProxy>,
    pub counted: Vec<CountedGeometry>,
    pub unsupported_indirect_calls: u64,
    pub cpu_packed_commands: u64,
    pub commands: Option<[u64; 4]>,
    pub raw_pass_accesses: u64,
}

impl GeometryPassReceipt {
    pub fn new(view: GeometryView, state: GeometryPassState) -> Self {
        Self {
            view,
            state,
            directional: None,
            draws: Vec::new(),
            proxies: Vec::new(),
            counted: Vec::new(),
            unsupported_indirect_calls: 0,
            cpu_packed_commands: 0,
            commands: None,
            raw_pass_accesses: 0,
        }
    }
}

/// Physical layer and clip transform used by the depth producer.
#[derive(Clone, Copy)]
pub struct DirectionalGeometrySource {
    pub atlas: TextureId,
    pub layer: u32,
    pub clip_from_world: [[f32; 4]; 4],
}

/// What the recorded entity proves about the rows of one physical draw.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum GeometryOwnership {
    /// An ordinary direct draw with one entity's instance row.
    Individual,
    /// The prepared range belongs to one stock static model group.
    StaticModel,
    /// A regional or forest replacement binds separate model storage.
    ProxyStorage,
    /// The bin or sorted batch names a representative of multiple entities.
    BatchRepresentative,
}

impl GeometryOwnership {
    pub fn ordinary(rows: u32) -> Self {
        if rows == 1 {
            Self::Individual
        } else {
            Self::BatchRepresentative
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::Individual => "individual",
            Self::StaticModel => "static_model",
            Self::ProxyStorage => "proxy_storage",
            Self::BatchRepresentative => "batch_representative",
        }
    }
}

pub struct SubmittedMesh {
    pub entity: MainEntity,
    pub ownership: GeometryOwnership,
    pub source: AssetId<Mesh>,
    pub emitted: AssetId<Mesh>,
    pub owner: &'static str,
    pub rows: Range<u32>,
    pub index_count: u32,
    pub vertex_count: u32,
    pub generation: Option<u64>,
    pub lod: Option<usize>,
    /// Conservative world-space bounds tied to the emitted geometry and its owning rows.
    pub group_bounds: Option<[[f32; 3]; 2]>,
    pub rigid_bounds_issue: Option<RigidBoundsIssue>,
}

/// Reason the stock direct draw could not certify a rigid footprint.
#[derive(Clone, Copy)]
pub enum RigidBoundsIssue {
    InstanceRows,
    VertexPipeline,
    PositionUpload,
    InstanceTransform,
}

impl RigidBoundsIssue {
    pub const fn code(self) -> &'static str {
        match self {
            Self::InstanceRows => "instance_rows_unproved",
            Self::VertexPipeline => "vertex_pipeline_unproved",
            Self::PositionUpload => "position_upload_unverified",
            Self::InstanceTransform => "instance_transform_unavailable",
        }
    }
}

/// A submitted regional product with private buffers and no Mesh asset ID.
pub struct SubmittedProxy {
    pub owner: &'static str,
    pub fingerprint: [u8; 32],
    pub indices: u32,
    pub covered_sources: Option<usize>,
}

pub struct CountedGeometry {
    // The recorded multi-draw may consume up to this many argument records.
    pub max_commands: u32,
    pub args: Buffer,
    pub count: Buffer,
    pub jobs: Vec<CountedGeometryJob>,
}

pub struct CountedGeometryJob {
    pub draw: SubmittedMesh,
    pub first_index: u32,
    pub base_vertex: i32,
}

pub struct ReflectionExportReceipt {
    pub view: Entity,
    pub camera: MainEntity,
    pub generation: u64,
    pub drew: bool,
    pub source_render_frame: Option<u32>,
    pub viewport: [u32; 4],
    pub reciprocal: bool,
    pub texture: TextureView,
    pub size: [u32; 2],
    pub history_candidate_render_frame: Option<u32>,
    pub world_from_view: [[f32; 4]; 4],
    pub clip_from_view: [[f32; 4]; 4],
}

#[derive(Default)]
pub struct ReflectionGeometry {
    pub planar: Option<ReflectionExportReceipt>,
    pub screen: Option<ReflectionExportReceipt>,
    bindings: Vec<(Entity, Option<TextureViewId>, Option<TextureViewId>)>,
}

impl ReflectionGeometry {
    pub fn is_bound(&self, eye: Entity, export: &ReflectionExportReceipt, planar: bool) -> bool {
        self.bindings.iter().any(|&(view, screen, mirror)| {
            view == eye && (if planar { mirror } else { screen }) == Some(export.texture.id())
        })
    }
}

/// Present only while extracting a capture. Ordinary passes remain unchanged.
#[derive(Resource)]
pub struct SubmittedGeometry {
    eye: MainEntity,
    mirror: Option<MainEntity>,
    main: bool,
    directional: bool,
    planar: bool,
    screen: bool,
    passes: Mutex<Vec<GeometryPassReceipt>>,
    reflection: Mutex<ReflectionGeometry>,
}

impl SubmittedGeometry {
    pub fn new(
        eye: Entity,
        mirror: Option<Entity>,
        main: bool,
        directional: bool,
        planar: bool,
        screen: bool,
    ) -> Self {
        Self {
            eye: eye.into(),
            mirror: mirror.map(Into::into),
            main,
            directional,
            planar,
            screen,
            passes: Mutex::default(),
            reflection: Mutex::default(),
        }
    }

    pub fn camera(&self, retained: RetainedViewEntity) -> Option<GeometryConsumer> {
        if self.main && retained.main_entity == self.eye {
            Some(GeometryConsumer::Main)
        } else if self.mirror == Some(retained.main_entity) && self.planar {
            Some(GeometryConsumer::Planar)
        } else {
            None
        }
    }

    pub fn directional(&self, retained: RetainedViewEntity) -> bool {
        self.directional && retained.auxiliary_entity == Some(self.eye)
    }

    pub fn mirror(&self, camera: MainEntity) -> bool {
        self.planar && self.mirror == Some(camera)
    }

    pub fn start_camera(
        &self,
        pass: &mut TrackedRenderPass,
        view: Entity,
        retained: RetainedViewEntity,
        name: &'static str,
    ) {
        if let Some(consumer) = self.camera(retained) {
            pass.observe_geometry(GeometryPassReceipt::new(
                GeometryView {
                    consumer,
                    view,
                    retained,
                    pass: name,
                },
                GeometryPassState::Raster,
            ));
        }
    }

    pub fn finish_pass(&self, pass: &mut TrackedRenderPass) {
        if let Some(pass) = pass.take_submitted_geometry() {
            self.record_pass(pass);
        }
    }

    pub fn record_pass(&self, pass: GeometryPassReceipt) {
        self.passes.lock().unwrap().push(pass);
    }

    pub fn screen(&self, camera: MainEntity) -> bool {
        self.screen && self.eye == camera
    }

    pub fn record_reflection(&self, stamp: ReflectionExportReceipt, planar: bool) {
        let mut reflection = self.reflection.lock().unwrap();
        if planar {
            reflection.planar = Some(stamp);
        } else {
            reflection.screen = Some(stamp);
        }
    }

    pub fn record_reflection_bindings(
        &self,
        view: Entity,
        screen: Option<TextureViewId>,
        planar: Option<TextureViewId>,
    ) {
        if self.screen && screen.is_some() || self.planar && planar.is_some() {
            self.reflection
                .lock()
                .unwrap()
                .bindings
                .push((view, screen, planar));
        }
    }

    pub fn take(&self) -> (Vec<GeometryPassReceipt>, ReflectionGeometry) {
        (
            core::mem::take(&mut *self.passes.lock().unwrap()),
            core::mem::take(&mut *self.reflection.lock().unwrap()),
        )
    }
}
