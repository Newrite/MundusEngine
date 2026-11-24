use super::*;
use crate::{
    editor::Editor,
    terrain::{Stage as NearStage, live::Product},
};
use mundus_world::{
    EditorChange, Pose, Space, SpaceScene, SpawnPoint, TerrainBrush, TerrainEdit,
    WORLD_FORMAT_VERSION, WORLD_INDEX_KEY, WorldEditor, WorldIndex, WorldRepresentation,
};

struct Harness {
    f: Fixture,
    editor: Editor,
    epoch: u64,
}

impl Harness {
    fn new() -> Self {
        Self::with_height(0.0)
    }

    fn with_height(height: f32) -> Self {
        IoTaskPool::get_or_init(|| bevy::tasks::TaskPoolBuilder::new().num_threads(2).build());
        let mut f = Fixture::grid(8, 3, true);
        let room = f.terrain.rooms.get_mut("yard").unwrap();
        room.bootstrap = None;
        let layout = room.source.layout;
        const SCENE: &str = "world/portal-lab/yard.json";
        let index = WorldIndex {
            version: WORLD_FORMAT_VERSION,
            representation: WorldRepresentation::Authoring,
            id: "yard".into(),
            spawn: SpawnPoint {
                space: "yard".into(),
                pose: Pose::IDENTITY,
            },
            spaces: vec![Space {
                id: "yard".into(),
                scene: SCENE.into(),
                bounds: room.source.bounds,
            }],
            portals: vec![],
            textures: vec![],
            meshes: vec![],
            base_objects: vec![],
        };
        let scene = SpaceScene {
            version: WORLD_FORMAT_VERSION,
            space: "yard".into(),
            placements: vec![],
            terrain_pages: None,
            terrain: Some(Terrain {
                origin: layout.origin,
                spacing: layout.spacing,
                dimensions: layout.dimensions,
                samples: vec![
                    TerrainSample {
                        height,
                        material: 0
                    };
                    layout.dimensions.into_iter().map(|v| v as usize).product()
                ],
            }),
            sun: None,
            grass_patches: vec![],
            water_surfaces: vec![],
        };
        let world = WorldEditor::open(|key| match key {
            WORLD_INDEX_KEY => Ok(serde_json::to_vec(&index).unwrap()),
            SCENE => Ok(serde_json::to_vec(&scene).unwrap()),
            _ => Err(io::ErrorKind::NotFound.into()),
        })
        .unwrap();
        let editor = Editor::new(world, default());
        let digest = room
            .capture(
                &editor,
                "yard",
                Product::Near([0, 0], mundus_world::TerrainLod::Coarse),
                true,
            )
            .unwrap()
            .source_hash();
        f.upload(0, 0, true);
        f.terrain.job.as_mut().unwrap().request.digest = Some(digest);
        f.poll();
        f.world.flush();
        let mut h = Self {
            f,
            editor,
            epoch: 0,
        };
        h.until(true, |s| {
            s.f.terrain.overview.rooms["yard"].1.active.len() > 1
        });
        h
    }

    fn tick(&mut self, confirm: bool) {
        self.tick_with_clock(confirm, std::time::Instant::now);
    }

    fn tick_with_clock(&mut self, confirm: bool, clock: impl FnMut() -> std::time::Instant) {
        if confirm {
            acknowledge(&mut self.f);
            if let Some(job) = &mut self.f.terrain.job
                && let NearStage::Uploading { ready, .. } = &mut job.stage
            {
                *ready = true;
            }
        }
        self.f.poll();
        let t = &mut self.f.terrain;
        t.frame += 1;
        t.overview
            .update(
                t.frame,
                Instant::now(),
                &t.vfs,
                t.delay,
                t.device_limit,
                &mut t.rooms,
                &mut self.f.rooms,
                &mut PageAssets {
                    meshes: &mut self.f.meshes,
                    cache: &mut self.f.cache,
                    images: &mut self.f.images,
                    materials: &mut self.f.materials,
                },
                &mut self.f.world.commands(),
                Some(&self.editor),
            )
            .unwrap();
        t.advance_live_with_clock(
            &self.editor,
            &mut self.f.rooms,
            &mut self.f.world.commands(),
            clock,
        )
        .unwrap();
        self.f.world.flush();
        assert!(t.reserved <= t.budgets.gpu_bytes);
        let (far, limit) = t.overview_reservation();
        assert!(far <= limit);
    }

    fn until(&mut self, confirm: bool, done: impl Fn(&Self) -> bool) {
        let start = std::time::Instant::now();
        loop {
            self.tick(confirm);
            if done(self) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(6),
                "editor did not reach requested state"
            );
            std::thread::yield_now();
        }
    }

    fn notify(&mut self) {
        let Some(EditorChange::Terrain {
            space,
            pages,
            samples,
        }) = self.editor.world.take_last_change()
        else {
            panic!("expected successful brush")
        };
        self.epoch += 1;
        self.f
            .terrain
            .change_live(&space, self.epoch, pages, samples)
            .unwrap();
    }

    fn paint(&mut self, coord: Cell, value: u16) {
        assert!(
            self.editor
                .world
                .apply_terrain_brush(
                    "yard",
                    TerrainBrush {
                        center: coord.map(|c| c as f32),
                        radius: 0.25,
                        edit: TerrainEdit::Paint { material: value }
                    }
                )
                .unwrap()
        );
        self.notify();
    }
    fn near(&self) -> AssetId<SurfaceMaterial> {
        self.f.terrain.coarse_binding("yard", [0, 0]).unwrap()
    }
    fn fallback(&self) -> AssetId<SurfaceMaterial> {
        self.f.terrain.overview.rooms["yard"].1.assets[&CoverTile {
            tile: TerrainTile {
                level: 0,
                coord: [0, 0],
            },
            stitch_mask: 0,
        }]
            .buffer
            .material
            .id()
    }
    fn status(&self) -> crate::terrain::edit::TerrainEditStatus {
        self.f.terrain.edit_status("yard").unwrap()
    }
}

#[test]
fn expensive_snapshots_resume_next_update_and_admit_when_capture_finishes() {
    let mut h = Harness::new();
    let old = (h.near(), h.fallback());
    h.paint([8, 8], 3);

    let tick_one = |h: &mut Harness| {
        let mut next = std::time::Instant::now();
        h.tick_with_clock(false, move || {
            let now = next;
            next += Duration::from_micros(1_100);
            now
        });
    };
    tick_one(&mut h);
    assert!(h.f.terrain.job.is_none());
    assert!(
        !h.f.terrain
            .overview
            .edit_inflight(h.f.terrain.rooms["yard"].root)
    );
    assert_eq!(h.status().published, 0);
    assert_eq!((h.near(), h.fallback()), old);

    tick_one(&mut h);
    assert!(h.f.terrain.job.is_some());
    assert!(
        h.f.terrain
            .overview
            .edit_inflight(h.f.terrain.rooms["yard"].root)
    );
    assert_eq!(h.status().published, 0);
    assert_eq!((h.near(), h.fallback()), old);

    h.until(true, |s| s.status().published == 1);
    assert_ne!(h.near(), old.0);
    assert_ne!(h.fallback(), old.1);
}

#[test]
fn signed_zero_replacements_keep_original_bits_until_both_ledgers_publish() {
    let mut h = Harness::with_height(-0.0);
    let old = (h.near(), h.fallback());
    let capture = |h: &Harness, committed| {
        h.f.terrain.rooms["yard"]
            .capture(
                &h.editor,
                "yard",
                Product::Near([0, 0], mundus_world::TerrainLod::Coarse),
                committed,
            )
            .unwrap()
    };
    let before = capture(&h, true).source_hash();
    for delta in [1.0, -1.0] {
        assert!(
            h.editor
                .world
                .apply_terrain_brush(
                    "yard",
                    TerrainBrush {
                        center: [8., 8.],
                        radius: 0.25,
                        edit: TerrainEdit::Height { delta },
                    }
                )
                .unwrap()
        );
        h.notify();
    }
    let height_bits = |committed| {
        capture(&h, committed)
            .build(0)
            .unwrap()
            .vertices
            .into_iter()
            .find(|v| v.position[0] == 8.0 && v.position[2] == 8.0)
            .unwrap()
            .position[1]
            .to_bits()
    };
    assert_eq!(height_bits(true), (-0.0f32).to_bits());
    assert_eq!(height_bits(false), 0.0f32.to_bits());
    let target = capture(&h, false).source_hash();
    assert_ne!(target, before);
    assert_eq!(capture(&h, true).source_hash(), before);
    h.until(true, |s| s.status().published == 2);
    assert_eq!(capture(&h, true).source_hash(), target);
    assert_ne!(h.near(), old.0);
    assert_ne!(h.fallback(), old.1);
}

#[test]
fn shared_headroom_admits_the_whole_live_seam_before_either_worker_starts() {
    use crate::memory::{self, BackingKind, Consumer, Memory};
    let mut h = Harness::new();
    let mut app = App::new();
    let (competing, _) = memory::install(&mut app, Default::default());
    let account = app
        .world()
        .resource::<Memory>()
        .account(Consumer::Terrain, BackingKind::Dedicated);
    h.f.terrain = h.f.terrain.with_memory(account);
    let old = (h.near(), h.fallback());
    let room = &h.f.terrain.rooms["yard"];
    let near_bytes = room.source.coarse_cost([0, 0]).sample_bytes();
    let far_bytes = room
        .source
        .overview_cost(TerrainTile {
            level: 0,
            coord: [0, 0],
        })
        .unwrap()
        .sample_bytes();
    let free = competing.free();
    let other = competing.reserve(free - near_bytes).unwrap();
    h.paint([8, 8], 4);
    h.until(false, |s| s.status().phase == "held");
    assert_eq!(h.f.terrain.samples.coverage, Some(near_bytes + far_bytes));
    assert!(h.f.terrain.job.is_none());
    assert!(
        !h.f.terrain
            .overview
            .edit_inflight(h.f.terrain.rooms["yard"].root)
    );
    assert_eq!(competing.free(), near_bytes);
    assert_eq!((h.near(), h.fallback()), old);

    drop(other);
    h.until(false, |s| {
        s.f.terrain.job.is_some()
            && s.f
                .terrain
                .overview
                .edit_inflight(s.f.terrain.rooms["yard"].root)
    });
    assert_eq!(free - competing.free(), near_bytes + far_bytes);
    assert_eq!((h.near(), h.fallback()), old);
    h.until(true, |s| s.status().published == 1);
    assert_ne!(h.near(), old.0);
    assert_ne!(h.fallback(), old.1);
    assert_eq!(free - competing.free(), near_bytes + far_bytes);
}

#[test]
fn either_budget_holds_both_bindings_and_returning_demand_reads_the_committed_source() {
    for constrain_near in [true, false] {
        let mut h = Harness::new();
        let old = (h.near(), h.fallback());
        let near_limit = h.f.terrain.budgets.gpu_bytes;
        let far_limit = h.f.terrain.overview.ledger.budget.gpu_bytes;
        let digest = h.f.terrain.rooms["yard"]
            .page([0, 0])
            .unwrap()
            .coarse
            .request
            .digest
            .unwrap();
        let (near_reserved, far_reserved) =
            (h.f.terrain.reserved, h.f.terrain.overview.ledger.reserved);
        if constrain_near {
            h.f.terrain.budgets.gpu_bytes = near_reserved;
        } else {
            h.f.terrain.overview.ledger.budget.gpu_bytes = far_reserved;
        }
        h.paint([8, 8], 3);
        h.until(true, |s| s.status().phase == "held");
        assert_eq!(h.status().published, 0);
        assert_eq!((h.near(), h.fallback()), old);
        assert_eq!(
            (h.f.terrain.reserved, h.f.terrain.overview.ledger.reserved),
            (near_reserved, far_reserved)
        );
        let room = &h.f.terrain.rooms["yard"];
        let returning = room
            .capture(
                &h.editor,
                "yard",
                Product::Near([0, 0], mundus_world::TerrainLod::Coarse),
                true,
            )
            .unwrap();
        assert_eq!(returning.source_hash(), digest);
        assert_ne!(
            room.capture(
                &h.editor,
                "yard",
                Product::Near([0, 0], mundus_world::TerrainLod::Coarse),
                false
            )
            .unwrap()
            .source_hash(),
            digest
        );
        h.f.terrain.budgets.gpu_bytes = near_limit;
        h.f.terrain.overview.ledger.budget.gpu_bytes = far_limit;
        h.until(false, |s| {
            s.f.terrain.job.is_some()
                && s.f
                    .terrain
                    .overview
                    .edit_inflight(s.f.terrain.rooms["yard"].root)
        });
        assert_eq!((h.near(), h.fallback()), old);
        let mut observed = false;
        for _ in 0..10000 {
            h.tick(true);
            let bindings = (h.near(), h.fallback());
            assert_eq!(bindings.0 == old.0, bindings.1 == old.1);
            if h.status().published == 1 {
                assert_ne!(bindings.0, old.0);
                observed = true;
                break;
            }
            std::thread::yield_now();
        }
        assert!(observed);
        assert!(
            h.f.terrain
                .retired
                .iter()
                .any(|r| r.surface.material == old.0)
        );
        assert!(
            h.f.terrain
                .overview
                .ledger
                .retired
                .iter()
                .any(|r| r.id == old.1)
        );
    }
}

#[test]
fn undo_and_redo_during_upload_cannot_publish_the_superseded_pair() {
    let mut h = Harness::new();
    let old = (h.near(), h.fallback());
    h.paint([8, 8], 5);
    h.until(false, |s| {
        s.f.terrain
            .job
            .as_ref()
            .is_some_and(|j| matches!(j.stage, NearStage::Uploading { .. }))
            && s.f
                .terrain
                .overview
                .jobs
                .iter()
                .any(|j| j.ticket.edit_epoch == 1 && matches!(j.stage, Stage::Uploading { .. }))
    });
    assert!(h.editor.world.undo());
    h.notify();
    h.tick(false);
    assert_eq!(h.status().published, 2);
    assert_eq!((h.near(), h.fallback()), old);
    assert!(h.editor.world.redo());
    h.notify();
    h.until(true, |s| s.status().published == 3);
    assert_ne!(h.near(), old.0);
    assert_ne!(h.fallback(), old.1);
    assert!(h.status().discarded >= 2);
}

#[test]
fn eviction_shrinks_unfunded_seam_and_relocation_uses_current_after_commit() {
    let mut h = Harness::new();
    let t = &mut h.f.terrain;
    t.budgets.gpu_bytes = t.reserved;
    h.paint([8, 8], 2);
    h.until(true, |s| s.status().phase == "held");
    let p =
        h.f.terrain
            .rooms
            .get_mut("yard")
            .unwrap()
            .pages
            .remove(&0)
            .unwrap();
    h.f.terrain
        .evict("yard", p, &mut h.f.rooms, &mut h.f.world.commands())
        .unwrap();
    h.until(true, |s| s.status().published == 1);
    let room = &h.f.terrain.rooms["yard"];
    let key = Product::Near([0, 0], mundus_world::TerrainLod::Coarse);
    assert_eq!(
        room.capture(&h.editor, "yard", key, true)
            .unwrap()
            .source_hash(),
        room.capture(&h.editor, "yard", key, false)
            .unwrap()
            .source_hash()
    );
    assert_eq!(
        h.f.terrain
            .overview_binding(
                "yard",
                TerrainTile {
                    level: 0,
                    coord: [0, 0]
                }
            )
            .unwrap()
            .1,
        h.fallback()
    );
}

fn request_page(h: &mut Harness, coord: Cell, lod: mundus_world::TerrainLod) {
    let t = &mut h.f.terrain;
    let room = &t.rooms["yard"];
    let request = crate::terrain::Request {
        coord,
        lod,
        cost: match lod {
            mundus_world::TerrainLod::Fine => room.source.fine_cost(coord),
            mundus_world::TerrainLod::Coarse => room.source.coarse_cost(coord),
        },
        edit_epoch: 0,
        ..room.page([0, 0]).unwrap().coarse.request.clone()
    };
    t.start(request, Some(&h.editor)).unwrap();
}

#[test]
fn fine_only_paint_downgrades_in_the_same_commit_and_keeps_coarse_fallback_handles() {
    let mut h = Harness::new();
    let sources = crate::terrain::ray::TerrainRaySources::new(1 << 20);
    h.f.terrain.rooms.get_mut("yard").unwrap().ray_sources = Some(sources.clone());
    request_page(&mut h, [0, 0], mundus_world::TerrainLod::Fine);
    h.until(true, |s| {
        s.f.terrain.rooms["yard"]
            .page([0, 0])
            .unwrap()
            .fine
            .is_some()
    });
    let old = (h.near(), h.fallback());
    let fine = h.f.terrain.binding("yard", [0, 0]).unwrap().1;
    let root = h.f.terrain.rooms["yard"].root;
    let key = h.f.terrain.ray_page_at("yard", root, [0, 0]).unwrap().key;
    assert_eq!(key.material, fine);
    let page = h.f.terrain.ray_page_at("yard", root, [0, 0]).unwrap();
    let fine_geometry = sources
        .capture(
            &page,
            &h.f.meshes,
            &mut crate::frame_budget::FrameBudget::new(Duration::MAX, Instant::now),
        )
        .unwrap();
    assert_eq!(terrain_ray_height(&fine_geometry, [8.5, 8.5]), Some(0.0));
    assert!(matches!(
        key.tile,
        crate::terrain::ray::TerrainRayTile::Near {
            lod: mundus_world::TerrainLod::Fine,
            ..
        }
    ));
    h.paint([3, 3], 4);
    h.until(true, |s| s.status().published == 1);
    assert_eq!((h.near(), h.fallback()), old);
    assert_eq!(h.f.terrain.binding("yard", [0, 0]).unwrap().1, old.0);
    assert_eq!(
        h.f.terrain
            .ray_page_at("yard", root, [0, 0])
            .unwrap()
            .key
            .material,
        old.0
    );
    assert!(
        h.f.terrain
            .retired
            .iter()
            .any(|r| r.surface.material == fine)
    );
}

#[test]
fn a_delayed_nonresident_page_survives_publication_only_if_its_source_digest_matches() {
    for retained in [false, true] {
        let mut h = Harness::new();
        request_page(&mut h, [1, 0], mundus_world::TerrainLod::Coarse);
        h.until(false, |s| {
            s.f.terrain
                .job
                .as_ref()
                .is_some_and(|j| matches!(j.stage, NearStage::Uploading { .. }))
        });
        let Some(crate::terrain::Job {
            stage: NearStage::Uploading { buffers, .. },
            ..
        }) = &h.f.terrain.job
        else {
            unreachable!()
        };
        let id = buffers.surface.material.id();
        h.paint(if retained { [24, 8] } else { [19, 3] }, 6);
        let start = std::time::Instant::now();
        while h.status().published != 1 {
            acknowledge(&mut h.f);
            h.tick(false);
            assert!(start.elapsed() < Duration::from_secs(6));
            std::thread::yield_now();
        }
        assert_eq!(h.f.terrain.job.as_ref().unwrap().stale, retained);
        h.tick(true);
        assert_eq!(
            h.f.terrain.coarse_binding("yard", [1, 0]),
            (!retained).then_some(id)
        );
    }
}

#[test]
fn brush_publishes_identical_wilderness_samples_on_both_sides_of_a_page_seam() {
    let mut h = Harness::new();
    use crate::frame_budget::FrameBudget;
    use crate::terrain::ray::TerrainRaySources;
    let sources = TerrainRaySources::new(1 << 20);
    h.f.terrain.rooms.get_mut("yard").unwrap().ray_sources = Some(sources.clone());
    let color = [0.48, 0.28, 0.125, 1.0];
    h.f.terrain.rooms.get_mut("yard").unwrap().appearance =
        Some(Arc::new(crate::terrain::TerrainAppearance {
            colors: [(9, color)].into_iter().collect(),
        }));
    request_page(&mut h, [1, 0], mundus_world::TerrainLod::Coarse);
    h.until(true, |h| {
        h.f.terrain.coarse_binding("yard", [1, 0]).is_some()
    });
    let root = h.f.terrain.rooms["yard"].root;
    let page_key = |h: &Harness, coord| h.f.terrain.ray_page_at("yard", root, coord).unwrap().key;
    let original = page_key(&h, [1, 0]);
    assert!(
        h.editor
            .world
            .apply_terrain_brush(
                "yard",
                TerrainBrush {
                    center: [16.0, 8.0],
                    radius: 0.25,
                    edit: TerrainEdit::Height { delta: 3.5 }
                }
            )
            .unwrap()
    );
    h.notify();
    h.paint([16, 8], 9);
    h.tick(false);
    assert_eq!(page_key(&h, [1, 0]), original);
    assert!(
        h.f.terrain
            .committed_editor_ray_layout("yard", root)
            .is_none()
    );
    h.until(true, |h| h.status().published == 2);
    assert!(
        h.f.terrain
            .committed_editor_ray_layout("yard", root)
            .is_some()
    );
    let edited = page_key(&h, [1, 0]);
    assert_ne!(edited, original);
    assert!(
        h.f.terrain
            .ray_page_at("yard", Entity::PLACEHOLDER, [1, 0])
            .is_none()
    );
    assert!(
        h.f.terrain
            .ray_page_at("yard", root, [u32::MAX, 0])
            .is_none()
    );
    let room = &h.f.terrain.rooms["yard"];
    let [left, right] =
        [[0, 0], [1, 0]].map(|coord| &room.page(coord).unwrap().coarse.buffers.surface);
    assert!(Arc::ptr_eq(&left.geometry, &right.geometry));
    assert_ne!(left.material.id(), right.material.id());
    let mut budget = FrameBudget::new(Duration::from_secs(1), Instant::now);
    for (coord, buffer) in [[0, 0], [1, 0]].into_iter().zip([left, right]) {
        let page = h.f.terrain.ray_page_at("yard", root, coord).unwrap();
        let captured = sources.capture(&page, &h.f.meshes, &mut budget).unwrap();
        assert_eq!(sources.resident_bytes().1, page.geometry_bytes());
        assert_eq!(terrain_ray_height(&captured, [16.0, 8.0]), Some(3.5));
        let material = h.f.materials.get(&buffer.material).unwrap();
        let image = h.f.images.get(&material.extension.samples).unwrap();
        let mesh = h.f.meshes.get(&buffer.geometry.handle).unwrap();
        let positions = mesh
            .attribute(Mesh::ATTRIBUTE_POSITION)
            .unwrap()
            .as_float3()
            .unwrap();
        let data = image.data.as_ref().unwrap();
        let width = image.width() as usize;
        let sample = |x: usize, row: usize, channel: usize| {
            let offset = ((row * width + x) * 4 + channel) * 4;
            f32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
        };
        let index = positions
            .iter()
            .position(|grid| {
                sample(grid[0] as usize, 0, 0) == 16.0 && sample(grid[2] as usize, 0, 2) == 8.0
            })
            .unwrap();
        let bevy::mesh::Indices::U32(raster_indices) = mesh.indices().unwrap() else {
            panic!("terrain topology")
        };
        assert_eq!(captured.indices.as_ref(), raster_indices);
        for (i, p) in positions.iter().enumerate() {
            assert_eq!(
                captured.positions[i].map(f32::to_bits),
                [
                    sample(p[0] as usize, 0, 0),
                    sample(i, 0, 1),
                    sample(p[2] as usize, 0, 2)
                ]
                .map(f32::to_bits)
            );
            assert_eq!(captured.albedo[i], std::array::from_fn(|c| sample(i, 2, c)));
        }
        assert_eq!(sample(index, 0, 1), 3.5);
        assert_eq!(
            [
                sample(index, 2, 0),
                sample(index, 2, 1),
                sample(index, 2, 2)
            ],
            color[..3]
        );
        assert_eq!(buffer.bounds.max().y, 3.5);
    }
    assert_eq!(sources.resident_bytes().1, 0);
    for _ in 0..2 {
        assert!(h.editor.world.undo());
        h.notify();
    }
    h.tick(false);
    assert_eq!(page_key(&h, [1, 0]), edited);
    assert!(
        h.f.terrain
            .committed_editor_ray_layout("yard", root)
            .is_none()
    );
    h.until(true, |h| h.status().published == 4);
    assert!(
        h.f.terrain
            .committed_editor_ray_layout("yard", root)
            .is_some()
    );
    for coord in [[0, 0], [1, 0]] {
        let page = h.f.terrain.ray_page_at("yard", root, coord).unwrap();
        let g = sources.capture(&page, &h.f.meshes, &mut budget).unwrap();
        assert_eq!(terrain_ray_height(&g, [16.0, 8.0]), Some(0.0));
    }
    assert_ne!(page_key(&h, [1, 0]), edited);
}

/// Intersect a vertical ray with the actual indexed triangles at the page seam.
fn terrain_ray_height(
    g: &crate::terrain::ray::TerrainRayGeometry,
    [x, z]: [f32; 2],
) -> Option<f32> {
    for triangle in g.indices.as_chunks::<3>().0 {
        let [a, b, c] = triangle.map(|i| Vec3::from_array(g.positions[i as usize]));
        let e = (b - a).xz();
        let f = (c - a).xz();
        let point = Vec2::new(x, z) - a.xz();
        let twice_area = e.perp_dot(f);
        if twice_area == 0.0 {
            continue;
        }
        let u = point.perp_dot(f) / twice_area;
        let v = e.perp_dot(point) / twice_area;
        if u >= 0.0 && v >= 0.0 && u + v <= 1.0 {
            return Some(a.y + u * (b.y - a.y) + v * (c.y - a.y));
        }
    }
    None
}
