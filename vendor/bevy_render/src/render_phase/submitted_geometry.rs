//! Request-scoped provenance from native geometry commands.
use super::TrackedRenderPass;
use crate::{render_resource::Buffer, sync_world::MainEntity, view::RetainedViewEntity};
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
    pub physical_layer: Option<u32>,
    pub atlas: Option<String>,
    pub draws: Vec<SubmittedMesh>,
    pub proxies: Vec<SubmittedProxy>,
    pub counted: Vec<CountedGeometry>,
    pub unsupported_indirect_calls: u64,
    pub cpu_packed_commands: u64,
    pub commands: Option<[u64; 4]>,
}

impl GeometryPassReceipt {
    pub fn new(view: GeometryView, state: GeometryPassState) -> Self {
        Self {
            view,
            state,
            physical_layer: None,
            atlas: None,
            draws: Vec::new(),
            proxies: Vec::new(),
            counted: Vec::new(),
            unsupported_indirect_calls: 0,
            cpu_packed_commands: 0,
            commands: None,
        }
    }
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
    /// Conservative world-space bounds of an admitted cull job, when available.
    pub group_bounds: Option<[[f32; 3]; 2]>,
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

#[derive(Clone, Copy)]
pub struct ReflectionExportReceipt {
    pub view: Entity,
    pub camera: MainEntity,
    pub generation: u64,
    pub drew: bool,
    pub bound_by_eye: bool,
    pub world_from_view: [[f32; 4]; 4],
    pub clip_from_view: [[f32; 4]; 4],
}

/// Present only while extracting a capture. Ordinary passes remain unchanged.
#[derive(Resource)]
pub struct SubmittedGeometry {
    eye: MainEntity,
    mirror: Option<MainEntity>,
    main: bool,
    directional: bool,
    planar: bool,
    passes: Mutex<Vec<GeometryPassReceipt>>,
    reflection: Mutex<Option<ReflectionExportReceipt>>,
}

impl SubmittedGeometry {
    pub fn new(
        eye: Entity,
        mirror: Option<Entity>,
        main: bool,
        directional: bool,
        planar: bool,
    ) -> Self {
        Self {
            eye: eye.into(),
            mirror: mirror.map(Into::into),
            main,
            directional,
            planar,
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

    pub fn record_reflection(&self, stamp: ReflectionExportReceipt) {
        *self.reflection.lock().unwrap() = Some(stamp);
    }

    pub fn take(&self) -> (Vec<GeometryPassReceipt>, Option<ReflectionExportReceipt>) {
        (
            core::mem::take(&mut *self.passes.lock().unwrap()),
            self.reflection.lock().unwrap().take(),
        )
    }
}
