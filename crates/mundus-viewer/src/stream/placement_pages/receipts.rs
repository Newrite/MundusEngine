use super::*;

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MUNDUS_PLACEMENT_PAGE_RECEIPTS").as_deref() == Ok("1"))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Reasons(u16);

impl Reasons {
    const MAIN_COLOR: u16 = 1 << 0;
    const PORTAL_COLOR: u16 = 1 << 1;
    const MIRROR_COLOR: u16 = 1 << 2;
    const DIRECTIONAL_SHADOW: u16 = 1 << 3;
    const LOCAL_SHADOW: u16 = 1 << 4;
    const ATTEMPTED_SHIFT: u32 = 5;
    const PROPOSED_SUN: u16 = 1 << 10;
    const PENDING_LOCAL_LIGHT: u16 = 1 << 11;
    const ALL_PAGES: u16 = 1 << 12;
    const EDITOR_REFRESH: u16 = 1 << 13;
    const CURRENT_MAIN_C3_ONLY: u16 = 1 << 14;
    const CURRENT_MAIN_C3_COVERED_DONORS: u16 = 1 << 15;

    fn set(&mut self, bit: u16, included: bool) {
        self.0 |= bit * u16::from(included);
    }

    fn view(coverage: coverage::PageCoverage, main: bool) -> Self {
        let mut reasons = Self::default();
        reasons.set(
            if main {
                Self::MAIN_COLOR
            } else {
                Self::PORTAL_COLOR
            },
            coverage.main_color,
        );
        reasons.set(Self::MIRROR_COLOR, coverage.mirror_color);
        reasons.set(Self::DIRECTIONAL_SHADOW, coverage.directional_shadow);
        reasons.set(Self::LOCAL_SHADOW, coverage.local_shadow);
        reasons
    }
}

struct DemandVolumes {
    current: coverage::Volume,
    attempted: Option<coverage::Volume>,
    proposed_sun: Option<coverage::Volume>,
    pending_lights: Vec<Bounds>,
    all: bool,
}

impl DemandVolumes {
    fn new(
        pose: Pose,
        attempted: Option<Pose>,
        settings: ViewSettings,
        lights: &LocalLightDemand,
    ) -> Self {
        let current_settings = ViewSettings {
            proposed_sun: None,
            ..settings
        };
        let current = coverage::Volume::new(pose, current_settings, &lights.active);
        let attempted =
            attempted.map(|pose| coverage::Volume::new(pose, current_settings, &lights.active));
        let proposed_sun = settings
            .sun
            .zip(settings.proposed_sun)
            .filter(|((active, _), proposed)| !settings.all && active != proposed)
            .map(|((_, distance), direction)| {
                coverage::Volume::new(
                    pose,
                    ViewSettings {
                        sun: Some((direction, distance)),
                        ..current_settings
                    },
                    &[],
                )
            });
        let pending_lights = lights
            .pending
            .iter()
            .copied()
            .filter(|&light| {
                current.sees_local_light(light)
                    || attempted
                        .as_ref()
                        .is_some_and(|eye| eye.sees_local_light(light))
            })
            .collect();

        Self {
            current,
            attempted,
            proposed_sun,
            pending_lights,
            all: settings.all,
        }
    }

    fn reasons(&self, bounds: Bounds, main: bool, regional_color: bool) -> Reasons {
        let mut reasons = Reasons::view(self.current.page_coverage(bounds), main);
        if let Some(eye) = &self.attempted {
            reasons.0 |=
                Reasons::view(eye.page_coverage(bounds), main).0 << Reasons::ATTEMPTED_SHIFT;
        }
        reasons.set(
            Reasons::PROPOSED_SUN,
            self.proposed_sun
                .as_ref()
                .is_some_and(|eye| eye.page_coverage(bounds).directional_shadow),
        );
        reasons.set(
            Reasons::PENDING_LOCAL_LIGHT,
            self.pending_lights
                .iter()
                .any(|&light| coverage::intersects(light, bounds)),
        );
        if regional_color {
            reasons.0 &= !(Reasons::MAIN_COLOR | Reasons::MAIN_COLOR << Reasons::ATTEMPTED_SHIFT);
        }
        reasons.set(Reasons::ALL_PAGES, self.all);
        reasons
    }
}
#[derive(Default)]
pub(super) struct Cut {
    main: bool,
    pages: BTreeMap<PlacementPageId, Reasons>,
    deferred: BTreeMap<PlacementPageId, u64>,
    next_deferral: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Request {
    pub(super) ticket: u64,
    pub(super) reasons: u16,
    pub(super) admitted: Instant,
}

impl Cut {
    pub(super) fn request(&self, id: PlacementPageId) -> Request {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Request {
            ticket: NEXT.fetch_add(1, Ordering::Relaxed),
            reasons: self.reasons(id),
            admitted: Instant::now(),
        }
    }

    pub(super) fn reasons(&self, id: PlacementPageId) -> u16 {
        self.pages.get(&id).copied().unwrap_or_default().0
    }
}

impl PageRoom {
    pub(in crate::stream) fn record_demand_receipts(
        &mut self,
        space: &str,
        generation: Entity,
        main: bool,
        changed: bool,
    ) {
        if !enabled() || !changed && self.receipts.as_ref().is_some_and(|cut| cut.main == main) {
            return;
        }
        let Some(demand) = &self.demand else {
            return;
        };
        let volumes = DemandVolumes::new(
            demand.pose,
            demand.attempted,
            demand.settings,
            &self.local_lights,
        );
        let mut next: BTreeMap<_, _> = demand
            .ranked
            .iter()
            .map(|&index| {
                let page = self.source.descriptor(index);
                let regional_color = self.regional_color.contains(&page.id.cell);
                let mut reasons = volumes.reasons(page.bounds, main, regional_color);
                let c3_only = demand.donors[index].main_c3 && !demand.donors[index].independent;
                reasons.set(Reasons::CURRENT_MAIN_C3_ONLY, c3_only);
                let omission = self
                    .resident
                    .get(&page.id)
                    .and_then(|page| page.omission.as_ref())
                    .or_else(|| {
                        self.regional_donors
                            .get(&page.id.cell)
                            .map(|grant| &grant.coverage)
                    });
                reasons.set(
                    Reasons::CURRENT_MAIN_C3_COVERED_DONORS,
                    c3_only
                        && omission.is_some_and(|omission| {
                            demand
                                .canopy
                                .as_ref()
                                .and_then(|canopy| canopy.coverage.as_ref())
                                .is_some_and(|coverage| {
                                    coverage.matches_bases(page.id, omission.donor_bases())
                                })
                        }),
                );
                (page.id, reasons)
            })
            .collect();
        if let PageSource::Authoring(catalog) = &self.source {
            for &id in &catalog.refresh_resident {
                next.entry(id)
                    .or_default()
                    .set(Reasons::EDITOR_REFRESH, true);
            }
        }
        let mut deferred = BTreeSet::new();
        if !self.regional_color.is_empty() {
            for eye in std::iter::once(&volumes.current).chain(volumes.attempted.as_ref()) {
                self.index.visit_matching(
                    |bounds| eye.sees_main(bounds),
                    |index| self.source.descriptor(index).bounds,
                    |index| {
                        let id = self.source.descriptor(index).id;
                        if self.regional_color.contains(&id.cell) && !next.contains_key(&id) {
                            deferred.insert(id);
                        }
                        true
                    },
                );
            }
        }
        let cut = self.receipts.get_or_insert_with(Default::default);
        cut.update_deferrals(space, generation, deferred, &self.resident);
        let mut changed_pages = 0;
        for (&id, &reasons) in &next {
            let previous = cut.pages.remove(&id);
            if previous != Some(reasons) {
                changed_pages += 1;
                debug!(target: "mundus_viewer::placement_page_receipts",
                    %space, ?generation, ?id, previous = previous.map_or(0, |mask| mask.0),
                    reasons = reasons.0, wanted = true, "placement page demand changed");
            }
        }
        for (&id, &previous) in &cut.pages {
            changed_pages += 1;
            debug!(target: "mundus_viewer::placement_page_receipts",
                %space, ?generation, ?id, previous = previous.0, reasons = 0_u16,
                wanted = false, "placement page demand changed");
        }
        if changed_pages != 0 || cut.main != main {
            debug!(target: "mundus_viewer::placement_page_receipts",
                %space, ?generation, main, changed_pages,
                catalog_pages = self.source.len(), wanted_pages = next.len(),
                granted_regional_color_cells = self.regional_color.len(),
                regional_only_pages = cut.deferred.len(),
                required_pages = demand.required.len(), resident_pages = self.resident.len(),
                "placement page demand cut");
        }
        cut.main = main;
        cut.pages = next;
    }

    pub(in crate::stream) fn record_room_release(&self, space: &str, generation: Entity) {
        if !enabled() {
            return;
        }
        for (&id, page) in &self.resident {
            record_release(space, generation, id, page, "room");
        }
        debug!(target: "mundus_viewer::placement_page_receipts",
            %space, ?generation, "placement page room released");
    }
}

pub(super) fn record_release(
    space: &str,
    generation: Entity,
    id: PlacementPageId,
    page: &PageDraws,
    cause: &str,
) {
    if enabled() {
        debug!(target: "mundus_viewer::placement_page_receipts",
            %space, ?generation, ?id, revision = page.revision, root = ?page.draws.root,
            cause, "placement page released");
    }
}

impl PageRequest {
    pub(super) fn record_outcome(&self, outcome: &str) {
        if let Some(receipt) = self.receipt {
            debug!(target: "mundus_viewer::placement_page_receipts",
                ticket = receipt.ticket, elapsed_us = %receipt.admitted.elapsed().as_micros(),
                outcome, "placement page progress");
        }
    }
}

pub(super) fn record_publication(
    index: &SceneIndex,
    space: &str,
    id: PlacementPageId,
    receipt: Request,
    draws: &PlacementDraws,
    section: &str,
) {
    let mesh_ids: Vec<_> = draws
        .mesh_groups
        .keys()
        .map(|&slot| &index.0.meshes()[slot].id)
        .collect();
    let texture_ids: Vec<_> = draws
        .texture_slots
        .iter()
        .map(|&slot| &index.0.textures()[slot].id)
        .collect();
    debug!(target: "mundus_viewer::placement_page_receipts",
        ticket = receipt.ticket, %space, ?id, root = ?draws.root, section,
        mesh_placements = draws.mesh_placements.len(), render_entities = draws.assets.len(),
        batches = draws.static_draws.counts.len(),
        model_rows = draws.static_draws.counts.iter().copied().map(u64::from).sum::<u64>(),
        model_bytes = draws.static_draws.reserved_bytes,
        ?mesh_ids, ?texture_ids, "placement page attached");
}

impl Cut {
    fn update_deferrals(
        &mut self,
        space: &str,
        generation: Entity,
        deferred: BTreeSet<PlacementPageId>,
        resident: &BTreeMap<PlacementPageId, PageDraws>,
    ) {
        let next = deferred
            .into_iter()
            .map(|id| {
                let episode = self.deferred.remove(&id).unwrap_or_else(|| {
                    self.next_deferral += 1;
                    debug!(target: "mundus_viewer::placement_page_receipts",
                        %space, ?generation, ?id, episode = self.next_deferral,
                        resident = resident.contains_key(&id), deferred = true,
                        "placement page regional-only coverage");
                    self.next_deferral
                });
                (id, episode)
            })
            .collect();
        for (&id, &episode) in &self.deferred {
            debug!(target: "mundus_viewer::placement_page_receipts",
                %space, ?generation, ?id, episode, resident = resident.contains_key(&id),
                deferred = false, "placement page regional-only coverage");
        }
        self.deferred = next;
    }

    pub(super) fn editor_refresh_completed(
        &mut self,
        space: &str,
        generation: Entity,
        id: PlacementPageId,
    ) {
        let Some(reasons) = self.pages.get_mut(&id) else {
            return;
        };
        let previous = reasons.0;
        reasons.0 &= !Reasons::EDITOR_REFRESH;
        let reasons = reasons.0;
        if reasons != previous {
            if reasons == 0 {
                self.pages.remove(&id);
            }
            debug!(target: "mundus_viewer::placement_page_receipts",
                %space, ?generation, ?id, previous, reasons,
                wanted = reasons != 0, "placement page demand changed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> ViewSettings {
        ViewSettings {
            far: 1000.,
            aspect: 1.,
            shadow_map_size: 2048,
            mirror_height: None,
            sun: Some(([-1., 0., 0.], 500.)),
            proposed_sun: Some([1., 0., 0.]),
            motion_sun: None,
            all: false,
        }
    }

    fn page(x: f32, z: f32) -> Bounds {
        Bounds {
            min: [x - 1., -1., z - 1.],
            max: [x + 1., 1., z + 1.],
        }
    }

    #[test]
    fn overlapping_color_and_shadow_lanes_keep_one_page_with_all_its_reasons() {
        let lights = LocalLightDemand {
            active: vec![page(0., -50.)],
            pending: vec![page(0., -50.)],
        };
        let volumes = DemandVolumes::new(Pose::IDENTITY, None, settings(), &lights);
        let shared = Reasons::DIRECTIONAL_SHADOW
            | Reasons::LOCAL_SHADOW
            | Reasons::PROPOSED_SUN
            | Reasons::PENDING_LOCAL_LIGHT;
        assert_eq!(
            volumes.reasons(page(0., -50.), true, false).0,
            shared | Reasons::MAIN_COLOR
        );
        assert_eq!(
            volumes.reasons(page(0., -50.), false, false).0,
            shared | Reasons::PORTAL_COLOR
        );
        assert_eq!(volumes.reasons(page(0., -50.), true, true).0, shared);
        assert_eq!(
            volumes.reasons(page(0., -50.), false, true).0,
            shared | Reasons::PORTAL_COLOR
        );
        assert_eq!(
            volumes.reasons(page(250., -50.), true, false).0,
            Reasons::DIRECTIONAL_SHADOW
        );
        assert_eq!(
            volumes.reasons(page(-250., -50.), true, false).0,
            Reasons::PROPOSED_SUN
        );
    }

    #[test]
    fn attempted_pose_demand_does_not_become_active_demand() {
        let settings = ViewSettings {
            sun: None,
            proposed_sun: None,
            ..settings()
        };
        let turned = Pose {
            rotation: Quat::from_rotation_y(std::f32::consts::PI).to_array(),
            ..Pose::IDENTITY
        };
        let volumes = DemandVolumes::new(Pose::IDENTITY, Some(turned), settings, &default());
        assert_eq!(
            volumes.reasons(page(0., 50.), true, false).0,
            Reasons::MAIN_COLOR << Reasons::ATTEMPTED_SHIFT
        );
        assert_eq!(
            volumes.reasons(page(0., -50.), true, false).0,
            Reasons::MAIN_COLOR
        );
    }
}
