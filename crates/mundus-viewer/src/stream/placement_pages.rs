use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

use mundus_world::Bounds;

impl Stream {
    pub(crate) fn placement_environment(
        &self,
        space: &str,
        root: Entity,
        source: &Arc<PlacementPages>,
    ) -> Option<&Arc<crate::rtgi::environment::Environment>> {
        let room = self.resident.get(space)?;
        let pages = room.pages.as_ref()?;
        if room.root != root || !Arc::ptr_eq(source, &pages.source) {
            return None;
        }
        pages.environment.as_ref()
    }

    /// The draw root changes when a page is released and re-admitted.
    pub(crate) fn placement_page_draw(
        &self,
        space: &str,
        root: Entity,
        id: PlacementPageId,
    ) -> Option<Entity> {
        let room = self.resident.get(space)?;
        let page = room.pages.as_ref()?.resident.get(&id)?;
        (room.root == root && page.preparation.ready()).then_some(page.draws.root)
    }
}

pub(super) struct PreparedPageSource {
    source: Arc<PlacementPages>,
    environment: Option<Arc<crate::rtgi::environment::Environment>>,
}

pub(super) struct PageRoom {
    pub source: Arc<PlacementPages>,
    environment: Option<Arc<crate::rtgi::environment::Environment>>,
    pub resident: BTreeMap<PlacementPageId, PageDraws>,
    pub announced_view: Option<RoomView>,
    demand: Option<PageDemand>,
}

struct PageDemand {
    eye: Vec3,
    attempted: Option<Vec3>,
    radius: f64,
    all: bool,
}

pub(super) struct PageDraws {
    pub draws: PlacementDraws,
    pub preparation: Preparation,
}

pub(super) struct PreparedPage {
    pub placements: PreparedPlacements,
    pub batches: batches::BatchPlan,
}

pub(super) struct PageLoad {
    pub space: String,
    pub generation: Entity,
    pub id: PlacementPageId,
    pub cancelled: Arc<AtomicBool>,
    pub task: Task<Option<Result<PreparedPage, String>>>,
}

impl PageRoom {
    pub(super) fn new(prepared: PreparedPageSource) -> Self {
        Self {
            source: prepared.source,
            environment: prepared.environment,
            resident: BTreeMap::new(),
            announced_view: None,
            demand: None,
        }
    }

    pub(super) fn draws(&self) -> impl Iterator<Item = &PlacementDraws> {
        self.resident.values().map(|page| &page.draws)
    }

    pub(super) fn demand(
        &mut self,
        eye: Vec3,
        attempted: Option<Vec3>,
        far: f32,
        aspect: f32,
        all: bool,
    ) {
        let vertical = f64::from((PerspectiveProjection::default().fov * 0.5).tan());
        let radius =
            f64::from(far) * (1.0 + vertical * vertical * (1.0 + f64::from(aspect).powi(2))).sqrt();
        self.demand = Some(PageDemand {
            eye,
            attempted,
            radius,
            all,
        });
    }

    pub(super) fn ready(&self) -> bool {
        self.demand
            .as_ref()
            .is_some_and(|demand| self.covered_at(demand.eye))
    }

    pub(super) fn covered_at(&self, eye: Vec3) -> bool {
        let Some(demand) = &self.demand else {
            return false;
        };
        if demand.all {
            return self.resident.len() == self.source.pages().len()
                && self.resident.values().all(|page| page.preparation.ready());
        }
        self.source.pages().iter().all(|page| {
            !demand.required(eye, page.bounds)
                || self
                    .resident
                    .get(&page.id)
                    .is_some_and(|resident| resident.preparation.ready())
        })
    }

    pub(super) fn next(&self) -> Option<PlacementPageId> {
        if self.resident.len() == self.source.pages().len() {
            return None;
        }
        let demand = self.demand.as_ref()?;
        self.source
            .pages()
            .iter()
            .filter_map(|page| {
                if self.resident.contains_key(&page.id) {
                    return None;
                }
                let required = demand.required(demand.eye, page.bounds);
                if !required
                    && demand
                        .attempted
                        .is_none_or(|eye| !demand.required(eye, page.bounds))
                {
                    return None;
                }
                let eye = if required {
                    demand.eye
                } else {
                    demand.attempted?
                }
                .as_dvec3();
                let min = Vec3::from_array(page.bounds.min).as_dvec3();
                let max = Vec3::from_array(page.bounds.max).as_dvec3();
                Some((
                    !required,
                    eye.distance_squared(eye.clamp(min, max)),
                    page.id,
                ))
            })
            .min_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.total_cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
            })
            .map(|(_, _, id)| id)
    }
}

impl PageDemand {
    // Ignoring orientation conservatively includes the whole perspective
    // envelope during turns, plus any geometry crossing storage-cell boundaries.
    fn required(&self, eye: Vec3, bounds: Bounds) -> bool {
        self.all
            || [0, 2].into_iter().all(|axis| {
                f64::from(bounds.min[axis]) - f64::from(eye[axis]) <= self.radius
                    && f64::from(eye[axis]) - f64::from(bounds.max[axis]) <= self.radius
            })
    }
}

impl PageLoad {
    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

pub(super) fn read_room(
    vfs: &Vfs,
    space: &mundus_world::Space,
    world: &Arc<mundus_world::WorldIndex>,
    slots: &crate::ModelSlots,
    ray: Option<&crate::rtgi::environment::EnvironmentBudget>,
) -> Result<Option<PreparedRoom>, String> {
    if world.representation != mundus_world::WorldRepresentation::Cooked {
        return Ok(None);
    }
    let pages = match PlacementPages::read(vfs, world.clone(), &space.id) {
        Ok(pages) => Arc::new(pages),
        Err(mundus_world::WorldError::Io { source, .. })
            if source.kind() == io::ErrorKind::NotFound =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.to_string()),
    };
    let metadata = pages.read_metadata().map_err(|e| e.to_string())?;
    let environment = ray.and_then(|budget| budget.capture(&metadata, space.bounds));
    if ray.is_some() {
        info!(
            "ray_irradiance environment space={} validated_payload_bytes={} retained_bytes={:?}",
            space.id,
            pages.environment_byte_len(),
            environment.as_ref().map(|e| e.bytes())
        );
    }
    let mut room = prepare(metadata, space.bounds, false, world, slots)?;
    room.page_source = Some(PreparedPageSource {
        source: pages,
        environment,
    });
    Ok(Some(room))
}

/// One room or page reader and one queued page publication at a time.
pub(super) fn schedule(
    stream: &mut Stream,
    index: &SceneIndex,
    main: &str,
    portal: Option<&str>,
    device: Option<&RenderDevice>,
) {
    let next = std::iter::once(main).chain(portal).find_map(|space| {
        if stream.failed.contains_key(space)
            || stream
                .held_skins
                .get(space)
                .is_some_and(|held| held.bytes > stream.available_pose_bytes())
        {
            return None;
        }
        let (generation, source) = stream.placement_page_source(space)?;
        let id = stream.resident.get(space)?.pages.as_ref()?.next()?;
        Some((space, generation, id, source.clone()))
    });
    let Some((space, generation, id, source)) = next else {
        return;
    };
    let Some(bounds) = index.space(space).map(|space| space.bounds) else {
        return;
    };
    let slots = index.2.clone();
    let world = index.0.clone();
    let cell = stream.static_mesh_batch_cell_meters;
    let bytes = stream.static_batch_bytes();
    let capacity = if bytes != 0 {
        device.map_or(0, StaticMeshInstances::capacity)
    } else {
        0
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let delay = stream.delay;
    let task = IoTaskPool::get().spawn(async move {
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let read = || -> Result<_, String> {
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.worker.placement_page.read").entered();
            source.read_page(id).map_err(|error| error.to_string())
        };
        if flag.load(Ordering::Relaxed) {
            return None;
        }
        let records = read();
        if flag.load(Ordering::Relaxed) {
            return None;
        }
        let placements =
            records.and_then(|records| PreparedPlacements::new(records, &world, &slots, false));
        if flag.load(Ordering::Relaxed) {
            return None;
        }
        Some(placements.map(|placements| {
            let batches = batches::BatchPlan::build(
                &placements,
                &world,
                &slots,
                bounds.min,
                cell,
                capacity,
                bytes,
            );
            PreparedPage {
                placements,
                batches,
            }
        }))
    });
    debug!(space, ?id, ?generation, "placement page requested");
    stream.page_load = Some(PageLoad {
        space: space.to_owned(),
        generation,
        id,
        cancelled,
        task,
    });
}

pub(super) fn poll(
    stream: &mut Stream,
    main: &str,
    defer_apply: bool,
    commands: &mut Commands,
    exit: &mut MessageWriter<AppExit>,
) -> bool {
    let Some(load) = &mut stream.page_load else {
        return false;
    };
    if !stream
        .resident
        .get(&load.space)
        .is_some_and(|room| room.root == load.generation)
    {
        load.cancel();
    }
    if defer_apply && !load.is_cancelled() {
        return true;
    }
    let Some(result) = block_on(poll_once(&mut load.task)) else {
        return true;
    };
    let load = stream
        .page_load
        .take()
        .expect("polled active placement page");
    if load.is_cancelled() {
        stream.discarded += 1;
        debug!(space = %load.space, id = ?load.id, "placement page discarded");
        return false;
    }
    let Some(result) = result else { return false };
    let prepared = match result {
        Ok(prepared) => prepared,
        Err(error) => {
            error!(
                "loading placement page {:?} in {}: {error}",
                load.id, load.space
            );
            stream.failed.insert(load.space.clone(), 0);
            if load.space == main {
                exit.write(AppExit::error());
            }
            return true;
        }
    };
    let required = prepared.placements.pose_bytes;
    if required > stream.available_pose_bytes() {
        stream.held_skins.insert(
            load.space.clone(),
            HeldSkins {
                bytes: required,
                revision: stream.room_revision(&load.space),
                author_revision: 0,
            },
        );
        return true;
    }
    let input = PublishPage {
        space: load.space,
        generation: load.generation,
        id: load.id,
        prepared,
    };
    commands.queue(move |world: &mut World| {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.apply.placement_page").entered();
        let start = Instant::now();
        if let Err(error) = world.run_system_cached_with(publish_page, input) {
            error!("applying placement page: {error}");
            world.write_message(AppExit::error());
        }
        let elapsed = start.elapsed();
        let mut stream = world.resource_mut::<Stream>();
        // Charge elapsed deferred work across updates. A single page is indivisible.
        stream.page_apply_debt = elapsed.saturating_sub(stream.placement_page_apply_budget);
    });
    true
}

struct PublishPage {
    space: String,
    generation: Entity,
    id: PlacementPageId,
    prepared: PreparedPage,
}

fn publish_page(
    In(input): In<PublishPage>,
    index: Res<SceneIndex>,
    mut stream: ResMut<Stream>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut commands: Commands,
) {
    let Some(room) = stream.resident.get(&input.space) else {
        return;
    };
    if room.root != input.generation {
        return;
    }
    let layers = RenderLayers::layer(room.layer);
    let layer_root = commands
        .spawn((
            Transform::IDENTITY,
            Visibility::default(),
            ChildOf(room.root),
        ))
        .id();
    let draws = spawn_placements(
        &input.space,
        layer_root,
        &layers,
        input.prepared.placements,
        input.prepared.batches,
        &index,
        stream.static_mesh_batch_spatial_lod,
        &mut commands,
        &mut stream.placement_assets,
        &mut meshes,
        &mut materials,
    );
    stream.held_skins.remove(&input.space);
    stream.skin_installs.admit(
        &Arc::from(input.space.as_str()),
        Some(input.id),
        draws
            .mesh_groups
            .iter()
            .filter_map(|(&slot, group)| group.installed_skins.map(|_| slot)),
    );
    let Some(pages) = stream
        .resident
        .get_mut(&input.space)
        .and_then(|room| room.pages.as_mut())
    else {
        return;
    };
    let previous = pages.resident.insert(
        input.id,
        PageDraws {
            draws,
            preparation: Preparation::default(),
        },
    );
    assert!(previous.is_none(), "one reader and publisher per page");
    stream.placement_revision += 1;
    debug!(space = %input.space, id = ?input.id, "placement page published");
}
