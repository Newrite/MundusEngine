mod shadow_fragments;
pub use shadow_fragments::ShadowFragmentProbe;
mod directional_shadow_source;
pub(crate) use directional_shadow_source::RegionalShadowQueueCoverage;
mod directional_history;
mod directional_cadence;
mod directional_caster_content;
pub use directional_cadence::DirectionalCascadeCadence;
pub use directional_caster_content::{DirectionalCasterContent, DirectionalShadowMaterial};
pub use directional_history::{DirectionalDepthHistory, DirectionalDepthSampling, DirectionalDepthWrite};
mod fog;
mod gpu_preprocess;
mod light;
mod local_shadow_groups;
pub(crate) mod mesh;
mod mesh_bindings;
mod mesh_view_bindings;
pub(crate) mod mirror_depth;
mod morph;
mod shadow_c2_probe;
mod shadow_draw_probe;
mod shadow_tile_overlay;
mod shadow_terrain;
pub use shadow_terrain::TerrainDepthMember;
mod spot_shadow_fade;
pub(crate) mod stock_shadow;
pub(crate) mod stock_local_depth;
pub use stock_local_depth::mixed::{MixedLocalShadowSeeds, MixedLocalShadowReceipt};
pub use stock_local_depth::{LocalShadowLayerAction, LocalShadowLayerReceipt, StockLocalDepth};
pub use stock_shadow::{StockShadowBudget, StockShadowTargets};
pub(crate) mod skin;

pub use directional_shadow_source::{
    CoveredShadowCasters, StaticShadowDepthGeneration, StaticShadowSeed, StaticShadowViewOffer,
    linked_planar_camera, linked_planar_shadow_camera, offer_static_shadow_depth, offer_static_shadow_depths,
    queued_static_shadow_depth, static_shadow_depth_queued, validate_static_shadow_c3_pair,
    withdraw_static_shadow_depth,
};
pub use fog::*;
pub use gpu_preprocess::*;
pub use light::*;
pub use local_shadow_groups::*;
pub use mesh::*;
pub use mesh_bindings::MeshLayouts;
pub use mesh_view_bindings::*;
pub use mirror_depth::{MirrorDepthCounts, PlanarDepthRetention};
pub use morph::*;
pub use shadow_c2_probe::install_c2_shadow_lattice_probe;
pub use shadow_draw_probe::*;
pub use shadow_tile_overlay::*;
pub use spot_shadow_fade::{SpotShadowFade, SpotShadowFades};
pub use skin::{extract_skins, prepare_skins, skins_use_uniform_buffers, SkinUniforms, MAX_JOINTS};

pub const CORE_3D_SHADOW_MAP_FORMAT: wgpu_types::TextureFormat =
    wgpu_types::TextureFormat::Depth32Float;
