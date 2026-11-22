//! Render-world observations of commands the RTGI systems actually encode in this update.
use bevy::prelude::{App, Resource};
use bevy::render::diagnostic::{DiagnosticsRecorder, TimeSpanGuard};

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Blas,
    Tlas,
    Trace,
    TraceTransfer,
    ReceiptTransfer,
    Retire,
    AtlasInit,
}

impl Stage {
    pub(crate) const ALL: [Self; 7] = [
        Self::Blas,
        Self::Tlas,
        Self::Trace,
        Self::TraceTransfer,
        Self::ReceiptTransfer,
        Self::Retire,
        Self::AtlasInit,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Blas => "rtgi_blas",
            Self::Tlas => "rtgi_tlas",
            Self::Trace => "rtgi_trace",
            Self::TraceTransfer => "rtgi_trace_transfer",
            Self::ReceiptTransfer => "rtgi_receipt_transfer",
            Self::Retire => "rtgi_retire",
            Self::AtlasInit => "rtgi_atlas_init",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AtlasAllocation {
    pub job: u64,
    pub texture: u32,
    pub view: u32,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(crate) struct SharedSceneBuild {
    pub job: u64,
    pub blas_built: u32,
    pub blas_referenced: usize,
    pub tlas_instances: usize,
    pub handles: [u64; 4],
    pub surface_bytes: u64,
    pub normal_bytes: u64,
    pub unknown_bytes: u64,
}

/// Process-local fingerprints of wgpu handle identity. Combine with the actual
/// build job and byte lengths; handles from different processes are unrelated.
pub(super) fn handles(
    tlas: &wgpu::Tlas,
    surfaces: &wgpu::Buffer,
    normals: &wgpu::Buffer,
    unknown: &wgpu::Buffer,
) -> [u64; 4] {
    fn id(value: &impl std::hash::Hash) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hash = std::hash::DefaultHasher::new();
        value.hash(&mut hash);
        hash.finish()
    }
    [id(tlas), id(surfaces), id(normals), id(unknown)]
}

#[derive(Clone, Copy, Default, Resource)]
pub(crate) struct Frame {
    pub(crate) enabled: bool,
    pub(crate) update_seen: bool,
    pub(crate) shared_scene: Option<SharedSceneBuild>,
    pub(crate) retire_required: bool,
    pub(crate) retire_seen: bool,
    pub(crate) range_upload_bytes: u64,
    pub(crate) atlas_prepared: Option<AtlasAllocation>,
    pub(crate) atlas_count: usize,
    pub(crate) atlas_bytes: u64,
    pub(crate) atlas_clear: Option<(AtlasAllocation, &'static str)>,
    pub(crate) expected: [u32; Stage::ALL.len()],
}

impl Frame {
    pub(crate) fn for_app(app: &App) -> Self {
        let runtime = app.world().get_resource::<super::Runtime>();
        Self {
            enabled: runtime.is_some(),
            retire_required: runtime
                .is_some_and(|r| r.settings.grass_clearance_budget_us.is_some()),
            ..Self::default()
        }
    }

    pub(crate) fn reset(&mut self) {
        *self = Self {
            enabled: self.enabled,
            retire_required: self.retire_required,
            ..Self::default()
        };
    }
}

pub(super) struct Recording<'a> {
    frame: Option<&'a mut Frame>,
    recorder: Option<&'a DiagnosticsRecorder>,
}

impl<'a> Recording<'a> {
    pub(super) fn new(
        frame: Option<&'a mut Frame>,
        recorder: Option<&'a DiagnosticsRecorder>,
    ) -> Self {
        Self { frame, recorder }
    }

    pub(super) fn shared_scene(&mut self, build: impl FnOnce() -> SharedSceneBuild) {
        if let Some(frame) = self.frame.as_mut() {
            frame.shared_scene = Some(build());
        }
    }

    pub(super) fn atlas_clear(
        &mut self,
        job: u64,
        physical: super::atlas::Physical,
        method: &'static str,
    ) {
        if let Some(frame) = self.frame.as_mut() {
            frame.atlas_clear = Some((physical.receipt(job), method));
        }
    }

    pub(super) fn range_upload(&mut self, bytes: usize) {
        if let Some(frame) = self.frame.as_mut() {
            frame.range_upload_bytes += bytes as u64;
        }
    }

    pub(super) fn begin(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        stage: Stage,
        job: u64,
    ) -> Option<TimeSpanGuard<'a, DiagnosticsRecorder, wgpu::CommandEncoder>> {
        self.frame.as_mut()?.expected[stage as usize] += 1;
        Some(self.recorder?.job_time_span(encoder, stage.label(), job))
    }
}
