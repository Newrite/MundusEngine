//! Capture-only split of the current physical primary C3 stock phase or its committed seed.
use super::read_depth;
use crate::geometry::{MeshStream, handle_text};
use bevy::{
    math::Affine3A,
    pbr::{
        OpaqueShadowSource, Shadow, ShadowDepthSeedDraws, ShadowOverlayView, StaticMeshInstances,
        queued_static_shadow_depth,
    },
    prelude::*,
    render::{
        MainWorld, RenderApp,
        diagnostic::RecordDiagnostics,
        render_phase::{PreparedBinnedItemKind, ViewBinnedRenderPhases},
        renderer::RenderContext,
        sync_world::{MainEntity, RenderEntity},
    },
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::ControlFlow,
    path::Path,
    sync::Weak,
};

#[derive(Deserialize)]
struct Record {
    mesh: String,
    effective_level: usize,
    indices_per_instance: usize,
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct Group {
    stock_key: String,
    ordered_pose_hash: String,
    instances: u32,
}

struct Member {
    stock_key: String,
    pose_hash: String,
    source: OpaqueShadowSource,
    render: Entity,
    poses: Weak<[Affine3A]>,
}

struct Roster {
    row: u64,
    effective: HashSet<AssetId<Mesh>>,
    members: HashMap<MainEntity, Member>,
}

#[derive(Resource)]
pub(super) struct Partition {
    record: Record,
    roster: Option<Roster>,
}

pub(super) fn install(app: &mut App) {
    let Some(path) = std::env::var_os("MUNDUS_C3_COHORT_PARTITION") else {
        return;
    };
    let record = std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).map_err(|e| e.to_string()));
    match record {
        Ok(record) if !record.groups.is_empty() && record.indices_per_instance > 0 => {
            app.sub_app_mut(RenderApp).insert_resource(Partition {
                record,
                roster: None,
            });
        }
        _ => error!("invalid MUNDUS_C3_COHORT_PARTITION writer record"),
    }
}

impl Partition {
    pub(super) fn extract(
        &mut self,
        main: &MainWorld,
        row: u64,
        keys: &HashMap<Entity, (AssetId<Mesh>, String)>,
    ) {
        self.roster = match self.resolve(main, row, keys) {
            Ok(roster) => Some(roster),
            Err(reason) => {
                error!(
                    row,
                    reason, "C3 cohort partition identities differ from the current authored draw"
                );
                None
            }
        };
    }

    fn resolve(
        &self,
        main: &MainWorld,
        row: u64,
        keys: &HashMap<Entity, (AssetId<Mesh>, String)>,
    ) -> Result<Roster, &'static str> {
        let effective: HashSet<_> = main
            .resource::<MeshStream>()
            .shadow_capture_tiers()
            .filter(|(_, _, level, asset)| {
                *level == self.record.effective_level && asset.id == self.record.mesh
            })
            .map(|(mesh, _, _, _)| mesh)
            .collect();
        if effective.is_empty() {
            return Err("the authored tier has no current shadow mesh");
        }
        let mut required: HashMap<_, _> = self
            .record
            .groups
            .iter()
            .map(|g| (g.stock_key.as_str(), g))
            .collect();
        if required.len() != self.record.groups.len() {
            return Err("the authored roster contains duplicate stock keys");
        }
        let mut members = HashMap::new();
        for (&entity, (mesh, key)) in keys {
            let Some(group) = required.get(key.as_str()) else {
                continue;
            };
            let models = main
                .get::<StaticMeshInstances>(entity)
                .ok_or("a stock mesh key no longer has rigid instances")?;
            let count = u32::try_from(models.transforms().len())
                .map_err(|_| "the rigid instance count is out of range")?;
            let mut hash = blake3::Hasher::new();
            for pose in models.transforms() {
                for value in pose.to_cols_array() {
                    hash.update(&value.to_bits().to_le_bytes());
                }
            }
            let pose_hash = hash.finalize().to_hex().to_string();
            if pose_hash != group.ordered_pose_hash || count != group.instances {
                return Err("the current rigid instance poses differ");
            }
            let material = main
                .get::<MeshMaterial3d<StandardMaterial>>(entity)
                .ok_or("a stock mesh key has no standard material")?
                .id();
            let render = main
                .get::<RenderEntity>(entity)
                .map_or(Entity::PLACEHOLDER, RenderEntity::id);
            members.insert(
                entity.into(),
                Member {
                    stock_key: key.clone(),
                    pose_hash,
                    source: OpaqueShadowSource {
                        mesh: *mesh,
                        material,
                        members: count,
                    },
                    render,
                    poses: models.pose_lifetime(),
                },
            );
        }
        // Detect both missing keys and distinct entities that claimed the same key.
        for member in members.values() {
            required
                .remove(member.stock_key.as_str())
                .ok_or("multiple current entities claim one stock key")?;
        }
        if !required.is_empty() {
            return Err("the current stock keys do not cover the authored roster");
        }
        Ok(Roster {
            row,
            effective,
            members,
        })
    }

    pub(super) fn capture(
        &self,
        world: &World,
        ctx: &mut RenderContext,
        entity: Entity,
        frame: u64,
        output: &Path,
    ) -> Result<(), &'static str> {
        let roster = self
            .roster
            .as_ref()
            .filter(|r| r.row == frame)
            .ok_or("missing current cohort roster")?;
        let view = ShadowOverlayView::current(world, entity)
            .filter(|v| {
                u64::from(v.frame) == frame && v.size == [2048; 2] && v.retained.subview_index == 3
            })
            .ok_or("different stock view")?;
        let phase = world
            .get_resource::<ViewBinnedRenderPhases<Shadow>>()
            .and_then(|p| p.get(&view.retained))
            .ok_or("missing stock phase")?;
        let stock = ShadowDepthSeedDraws::new(world, &view)
            .ok_or("current direct stock witnesses unavailable")?;
        for (&entity, member) in &roster.members {
            if stock.source(entity, &member.poses) != Some(member.source) {
                return Err("current model pose or stock material differs");
            }
        }
        let seed = queued_static_shadow_depth(world, &view);
        if let Some((seed, _)) = seed
            && (seed.covered.len() != roster.members.len()
                || roster
                    .members
                    .iter()
                    .any(|(main, m)| seed.covered.get(main) != Some(&m.render)))
        {
            return Err("queued seed covers a different set of entity pairs");
        }

        let target = ctx
            .render_device()
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("isolated primary C3 partition"),
                size: wgpu::Extent3d {
                    width: view.size[0],
                    height: view.size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth32Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
        let depth = target.create_view(&default());
        let arms: &[&str] = if seed.is_some() {
            &["seed"]
        } else {
            &["cohort", "residual"]
        };
        for &arm in arms {
            let diagnostics = ctx.diagnostic_recorder();
            let label = match arm {
                "cohort" => "c3_partition_cohort",
                "residual" => "c3_partition_residual",
                _ => "c3_partition_seed",
            };
            let mut pass = ctx.begin_tracked_render_pass(wgpu::RenderPassDescriptor {
                label: Some(label),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                ..default()
            });
            let mut span = diagnostics
                .as_deref()
                .map(|d| d.pass_span(&mut pass, label));
            pass.start_draw_census();
            let mut visited = 0u64;
            let mut included = 0u64;
            let mut physical = BTreeMap::new();
            let mut seen = HashSet::new();
            let mut generation = None;
            if let Some((seed, id)) = seed {
                seed.record(&mut pass);
                included = 1;
                generation = Some(format!("{id:?}"));
            } else {
                let result = phase.render_filtered(&mut pass, world, entity, |item, kind| {
                    visited += 1;
                    let main = item.representative_entity.1;
                    let member = roster.members.get(&main);
                    if let Some(member) = member {
                        if kind != PreparedBinnedItemKind::Unbatchable
                            || item.representative_entity.0 != member.render
                            || !seen.insert(main)
                        {
                            return ControlFlow::Break(());
                        }
                        let Some(draw) = stock.opaque(item, member.source) else {
                            return ControlFlow::Break(());
                        };
                        if !roster.effective.contains(&draw.effective_mesh)
                            || draw.indices.len() != self.record.indices_per_instance
                            || draw.instances.len() != member.source.members as usize
                        {
                            return ControlFlow::Break(());
                        }
                        physical.insert(
                            &member.stock_key,
                            json!({
                                "pose": member.pose_hash,
                                "main": main.id().to_bits(),
                                "render": member.render.to_bits(),
                                "source": handle_text(draw.mesh),
                                "effective": handle_text(draw.effective_mesh),
                                "indices": [draw.indices.start, draw.indices.end],
                                "instances": [draw.instances.start, draw.instances.end],
                                "model_binding": format!("{:?}", draw.model_binding),
                                "pipeline": format!("{:?}", draw.pipeline)
                            }),
                        );
                    }
                    let keep = member.is_some() == (arm == "cohort");
                    included += u64::from(keep);
                    ControlFlow::Continue(keep)
                });
                if !matches!(result, Ok(true)) || seen.len() != roster.members.len() {
                    return Err("prepared stock draw roster or geometry differs");
                }
            }
            let counts = pass
                .end_draw_census()
                .ok_or("missing physical replay draw census")?;
            if let Some(span) = span.take() {
                span.end(&mut pass);
            }
            drop(span);
            drop(pass);
            if included == 0
                || counts.draws != included
                || counts.direct_draws != included
                || counts.raw_accesses != 0
            {
                return Err("incomplete direct replay");
            }
            let keys: BTreeMap<_, _> = roster
                .members
                .iter()
                .map(|(id, member)| {
                    (
                        &member.stock_key,
                        json!({
                            "main": id.id().to_bits(),
                            "render": member.render.to_bits(),
                            "pose": member.pose_hash,
                            "instances": member.source.members
                        }),
                    )
                })
                .collect();
            let manifest = json!({
                "arm": arm, "frame": frame, "view": format!("{entity:?}"),
                "layer": view.layer, "size": view.size, "clip_bits": view.clip_from_world,
                "generation": generation, "members": keys, "draws": physical,
                "visited_phase_items": visited, "direct": counts.direct_draws, "raw": counts.raw_accesses,
                "order": format!("{:016x}", counts.direct_order), "timing_path": label
            });
            read_depth(
                ctx,
                &depth,
                view.size,
                &output.with_file_name(format!("{arm}.d32")),
                label,
                frame,
                Some(manifest),
                None,
            );
        }
        Ok(())
    }
}
