//! One strictly larger parent can replace its incumbent aliases plus a
//! newly covered stock tranche. The incumbent source watch stays installed.
use super::*;

#[derive(Clone, Copy, Debug)]
pub struct StaticMeshPromotionStatus {
    pub application_frame: u32,
    pub emitting: bool,
    pub reason: &'static str,
    pub delta_binding_checks: usize,
    pub restored_stock: usize,
    pub submitted_frame: Option<u32>,
}

#[derive(Default)]
pub(super) struct PromotionLease {
    pub(super) candidate: Option<StaticMeshPromotionCandidate>,
    pub(super) draw: Option<FrameDraws>,
    clock: ScopeClock,
    sample: Option<(Arc<PhysicalInputs>, SourceBindings, Mat4)>,
    offer: Option<Offer>,
    application_frame: u32,
    reason: &'static str,
    delta_checks: usize,
    restored: usize,
}

struct Offer {
    staged_frame: u32,
    proof: Arc<Published>,
    visible_stock: usize,
    pose: Mat4,
    cheaper_without_delta: bool,
    inside_bounds: Option<Aabb>,
}

impl PromotionLease {
    pub(super) fn last_complete(&self, old: Option<&FrameDraws>, render: &World) -> bool {
        let (Some(parent), Some(p), Some(old), Some(rows)) = (
            &self.draw,
            &self.candidate,
            old,
            render.get_resource::<StaticMeshInstanceBuffers>(),
        ) else {
            return false;
        };
        parent.application_frame == old.application_frame
            && p.proposal()
                .outgoing()
                .proof
                .ptr_eq(&Arc::downgrade(&old.proof))
            && completed(Some(parent), &parent.proof, rows)
    }

    pub(super) fn record(&self, owner: &EyeLease, rows: &StaticMeshInstanceBuffers) {
        let (Some(candidate), Some(offer), Some(s)) = (&self.candidate, &self.offer, &owner.active)
        else {
            return;
        };
        let valid_link = offer
            .proof
            .sample
            .planar
            .as_ref()
            .is_none_or(|p| owner.confirmed == Some(p.request.link));
        let current = !candidate.0.withdrawn.load(Ordering::Acquire)
            && valid_link
            && candidate
                .proposal()
                .outgoing()
                .proof
                .ptr_eq(&Arc::downgrade(&s.proof))
            && !candidate
                .0
                .delta_watch
                .0
                .authority
                .withdrawn
                .load(Ordering::Acquire)
            && !s.proof.packet.0.authority.withdrawn.load(Ordering::Acquire);
        if let Some(f) = &self.draw {
            let complete = current && completed(Some(f), &f.proof, rows);
            candidate.0.completed.store(
                if complete {
                    u64::from(f.application_frame) + 1
                } else {
                    0
                },
                Ordering::Release,
            );
            candidate.0.hint.store(complete, Ordering::Release);
        } else {
            let cost = rows
                .promotion_stock_receipt(s.proof.eye, candidate)
                .and_then(|r| {
                    let n = usize::try_from(r.draws[2].checked_add(r.draws[3])?).ok()?;
                    let indices = r.index_references[2].checked_add(r.index_references[3])?;
                    if !rows.promotion_triangle_list(s.proof.eye, candidate)
                        || n != offer.visible_stock
                        || r.draws[0] != 0
                        || r.draws[1] != 0
                        || r.draws[4] != 0
                        || r.draws[5] != 0
                    {
                        return None;
                    }
                    let (old_cmd, old_index) = s.proof.cost_for(s.frontier)?;
                    let (cmd, idx) = offer.proof.cost()?;
                    Some(cmd < old_cmd.checked_add(n)? && idx < old_index.checked_add(indices)?)
                })
                .unwrap_or(false);
            candidate.0.hint.store(
                offer.staged_frame == self.application_frame
                    && current
                    && cost
                    && completed(Some(s), &s.proof, rows),
                Ordering::Release,
            );
        }
    }
}

pub(super) fn restore_delta(
    main: &mut World,
    eye: Entity,
    scope: Option<StaticMeshCutScope>,
    candidate: &StaticMeshPromotionCandidate,
) -> usize {
    let Some(key) = scope else { return 0 };
    let residual = main
        .get::<StaticMeshPrimaryCut>(eye)
        .and_then(|c| c.slots.get(&key))
        .map(|s| s.residual.clone());
    if let (Some(mut s), Some(residual)) = (main.get_mut::<CpuVisibilityScopes>(eye), residual) {
        s.set_residual(key, residual);
    }
    bevy_camera::visibility::CpuVisibilityRecovery::repair_members(
        main,
        eye,
        candidate.0.delta_selection.clone(),
    )
    .unwrap_or(0)
}

pub(super) fn guard(
    main: &mut World,
    render: &World,
    eye: Entity,
    intent: &StaticMeshPrimaryIntent,
    state: &mut EyeLease,
    request: Option<&(StaticMeshPromotionCandidate, bool)>,
) {
    let address = intent.packet.address(eye);
    let scope = address.1;
    let previous = state.promotion.draw.take();
    let Some((p, omitted)) = request else {
        if let Some(old) = state.promotion.candidate.take() {
            old.clear();
            source_watch::current_delta(main, address, None);
        }
        let parked = scope.and_then(|key| {
            main.get::<StaticMeshPrimaryCut>(eye)?
                .slots
                .get(&key)?
                .preview
                .clone()
        });
        state.promotion = PromotionLease {
            candidate: parked,
            application_frame: intent.frame,
            reason: "no current target request",
            ..default()
        };
        return;
    };
    if state
        .promotion
        .candidate
        .as_ref()
        .is_none_or(|old| !old.same(p))
    {
        if let Some(old) = &state.promotion.candidate {
            old.clear();
        }
        state.promotion = PromotionLease {
            candidate: Some(p.clone()),
            ..default()
        };
    }
    let promotion = &mut state.promotion;
    promotion.sample = None;
    promotion.application_frame = intent.frame;
    promotion.delta_checks = 0;
    promotion.restored = 0;
    let selection_matches = scope.is_some_and(|key| {
        let residual = if *omitted {
            Some(&p.0.remaining)
        } else {
            main.get::<StaticMeshPrimaryCut>(eye)
                .and_then(|c| c.slots.get(&key))
                .map(|s| &s.residual)
        };
        residual.is_some_and(|r| {
            main.get::<CpuVisibilityScopes>(eye)
                .is_some_and(|s| s.same_residual(key, r))
        })
    });
    let ready = (|| -> Result<(), &'static str> {
        if p.0.withdrawn.load(Ordering::Acquire) {
            return Err("proposal withdrawn");
        }
        if !selection_matches {
            return Err("residual selection changed");
        }
        let slot = scope
            .and_then(|key| main.get::<StaticMeshPrimaryCut>(eye)?.slots.get(&key))
            .ok_or("scope withdrawn")?;
        if slot.promotion_frame != Some(intent.frame)
            || slot.preview.as_ref().is_none_or(|x| !x.same(p))
            || !p.0.delta_watch.0.authority.bind_eye(eye)
        {
            return Err("promotion request changed");
        }
        let outgoing = state
            .active
            .as_ref()
            .ok_or("incumbent has no current lease")?;
        let origin = p.proposal().outgoing();
        if !origin.proof.ptr_eq(&Arc::downgrade(&outgoing.proof))
            || origin.frontier != outgoing.frontier
        {
            return Err("different incumbent");
        }
        let (checks, watch) = source_watch::current_delta(main, address, Some(&p.0.delta_watch));
        promotion.delta_checks = checks;
        let (epoch, roster) = watch.ok_or("new stock source changed")?;
        let sample = Arc::new(
            PhysicalInputs::sample(
                main,
                eye,
                p.aliases(),
                epoch,
                &roster,
                &mut promotion.clock,
                intent.planar,
                None,
                false,
                false,
            )
            .ok_or("new assets or target unavailable")?,
        );
        let pose = main
            .get::<GlobalTransform>(eye)
            .ok_or("camera transform missing")?
            .to_matrix();
        promotion.sample = Some((sample.clone(), roster, pose));
        if !*omitted {
            return Err("warming target or measuring incumbent");
        }
        if !p.0.hint.load(Ordering::Acquire) {
            return Err("prior physical output incomplete");
        }
        if let Some(last) = &previous
            && !render
                .get_resource::<StaticMeshInstanceBuffers>()
                .is_some_and(|rows| completed(Some(last), &last.proof, rows))
        {
            return Err("parent submission incomplete");
        }
        let offer = promotion.offer.as_ref().ok_or("no prepared target")?;
        if !offer.cheaper_without_delta
            && offer.pose != pose
            && !offer.inside_bounds.as_ref().is_some_and(|b| {
                main.get::<bevy_camera::primitives::Frustum>(eye)
                    .is_some_and(|f| f.contains_aabb_identity(b))
            })
        {
            return Err("stock cost view changed");
        }
        if let Some(reason) = offer
            .proof
            .rejection(render, &p.0.delta_watch, Some(&sample))
        {
            return Err(reason);
        }
        let proof = offer.proof.clone();
        let receipts = (0..proof.buckets.len())
            .map(|_| DrawCount::default())
            .collect();
        promotion.draw = Some(FrameDraws {
            application_frame: intent.frame,
            packet: proof.packet.clone(),
            proof,
            frontier: StaticMeshRangeFrontier::Parent,
            receipts,
            visible: None,
        });
        Ok(())
    })();
    promotion.reason = match ready {
        Ok(()) => "parent owns current coverage",
        Err(reason) => {
            if *omitted || !selection_matches {
                p.clear();
                promotion.offer = None;
                promotion.restored = restore_delta(main, eye, scope, p);
            }
            reason
        }
    };
}

impl StaticMeshPrimarySteady {
    /// Current render-world attribution for exactly this target identity.
    pub fn promotion_status(
        &self,
        candidate: &StaticMeshPromotionCandidate,
    ) -> Option<StaticMeshPromotionStatus> {
        let origin = candidate.proposal().outgoing();
        let s = &self.eyes.get(&origin.packet.address(origin.eye))?.promotion;
        if !s.candidate.as_ref()?.same(candidate) {
            return None;
        }
        Some(StaticMeshPromotionStatus {
            application_frame: s.application_frame,
            emitting: s.draw.is_some(),
            reason: s.reason,
            delta_binding_checks: s.delta_checks,
            restored_stock: s.restored,
            submitted_frame: candidate.completed_promotion(),
        })
    }

    /// Stage only after the owner checked its current source, target image
    /// authority and real reciprocal binding. Cleanup gates admission on the
    /// actually emitted incumbent + delta commands and index references.
    pub fn stage_promotion(
        &mut self,
        candidate: &StaticMeshPromotionCandidate,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
        stock: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
    ) -> bool {
        let origin = candidate.proposal().outgoing();
        let address = origin.packet.address(origin.eye);
        let Some(s) = self.eyes.get(&address) else {
            return false;
        };
        if !s
            .promotion
            .candidate
            .as_ref()
            .is_some_and(|p| p.same(candidate))
        {
            return false;
        }
        if let Some(draw) = &s.promotion.draw {
            return draw
                .proof
                .sample
                .planar
                .as_ref()
                .is_none_or(|p| s.confirmed == Some(p.request.link));
        }
        let (Some((input, source, pose)), Some(active)) =
            (s.promotion.sample.as_ref(), s.active.as_ref())
        else {
            return false;
        };
        let Some((report, buckets)) =
            self.promotion_buckets(candidate, rows, phases, stock, Some(source))
        else {
            return false;
        };
        let proof = Arc::new(Published {
            tier: StaticMeshRangeFrontier::Parent,
            packet: candidate.0.delta_watch.clone(),
            view: active.proof.view,
            eye: origin.eye,
            sample: input.clone(),
            buckets,
        });
        let Some((old_commands, old_indices)) = active.proof.cost_for(active.frontier) else {
            return false;
        };
        // Motion can change the ordinary geometry LOD. Use *only* the
        // incumbent's verified index cost as the moving lower bound; the
        // fully contained immutable stock envelope adds visible commands.
        let inside_bounds = source.world_bounds.filter(|_| {
            report.culled_stock == 0
                && old_commands
                    .checked_add(report.visible_stock)
                    .is_some_and(|n| report.preparing_aliases < n)
                && report.candidate_indices < old_indices
        });
        if active
            .proof
            .buckets
            .iter()
            .chain(proof.buckets.iter())
            .any(|b| (b.indices.end - b.indices.start) % 3 != 0)
        {
            return false;
        }
        let offer = Offer {
            inside_bounds,
            staged_frame: report.application_frame,
            cheaper_without_delta: report.preparing_aliases < old_commands
                && report.candidate_indices < old_indices,
            proof,
            visible_stock: report.visible_stock,
            pose: *pose,
        };
        let state = &mut self.eyes.get_mut(&address).unwrap().promotion;
        state.offer = Some(offer);
        state.reason = "target staged, awaiting real stock cost";
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_core_pipeline::core_3d::Opaque3d;
    use std::num::NonZeroU32;

    #[test]
    fn current_request_promotes_one_stock_tranche_and_restores_it_when_the_target_is_cold() {
        let mut world = World::new();
        world.insert_resource(FrameCount(17));
        world.init_resource::<Trial>();
        let eye = world.spawn((Camera::default(), NoIndirectDrawing)).id();
        let [s, d, a, t, sibling, other] =
            std::array::from_fn(|_| MainEntity::from(world.spawn_empty().id()));
        let key = NonZeroU64::MIN;
        let second = NonZeroU64::new(2).unwrap();
        let frontier = StaticMeshRangeFrontier::Parent;
        let mut cut = StaticMeshPrimaryCut::default();
        let old = StaticMeshPrimaryPacket::new(key, [s], [a]).unwrap();
        let adjacent = StaticMeshPrimaryPacket::new(key, [sibling], [other]).unwrap();
        assert!(cut.install(key, old.clone()));
        assert!(cut.install(second, adjacent.clone()));
        assert!(!cut.extend_stock(key, CpuVisibilitySelection::new([sibling.id()])));
        assert!(cut.extend_stock(key, CpuVisibilitySelection::new([d.id()])));
        let basis = StaticMeshCoverageBasis::new(Box::new([StaticMeshCoverageSlab {
            identity: [1; 32],
            rows: NonZeroU32::new(2).unwrap(),
        }]))
        .unwrap();
        let rows = |r| {
            StaticMeshCanonicalRows::new(
                &basis,
                Box::new([StaticMeshCanonicalRun { slab: 0, rows: r }]),
            )
            .unwrap()
        };
        let mat = AssetId::<StandardMaterial>::default();
        let cover = StaticMeshSubmittedCover::from_draws(
            std::sync::Weak::new(),
            eye,
            16,
            frontier,
            &old,
            &basis,
            [(mat, &rows(0..1))],
        )
        .unwrap();
        let delta = StaticMeshStockCoverage {
            draw: d,
            material: mat,
            rows: rows(1..2),
        };
        let plan = Arc::new(StaticMeshPromotionCoverage::new(&cover, Box::new([delta])).unwrap());
        let candidate = cut.preview_promotion(key, plan, Box::new([t])).unwrap();
        assert!(cut.request(key, Some(StaticMeshPrimaryIntent::new(&old, 17, frontier))));
        assert!(cut.request(
            second,
            Some(StaticMeshPrimaryIntent::new(&adjacent, 17, frontier))
        ));
        assert!(cut.request_promotion(key, 17, &candidate));
        // Inject prior hardware completion only at its atomic handoff point.
        // The ECS selection, cut routing and late withdrawal below are real.
        old.0
            .authority
            .offer_hint
            .store(frontier.hint(), Ordering::Release);
        adjacent
            .0
            .authority
            .offer_hint
            .store(frontier.hint(), Ordering::Release);
        world.entity_mut(eye).insert(cut);
        let mut sched = Schedule::default();
        sched.add_systems(propose);
        sched.run(&mut world);
        let scope = world.get::<CpuVisibilityScopes>(eye).unwrap();
        let sibling_selection = scope.get(second).unwrap().clone();
        let stock = world.get::<StaticMeshPrimaryCut>(eye).unwrap().slots[&key]
            .residual
            .clone();
        assert!(scope.same_residual(key, &stock));
        assert!(!world.resource::<Trial>().promotions[&(eye, Some(key))].1);
        candidate.0.hint.store(true, Ordering::Release);
        sched.run(&mut world);
        assert!(world.resource::<Trial>().promotions[&(eye, Some(key))].1);
        assert!(
            world
                .get::<CpuVisibilityScopes>(eye)
                .unwrap()
                .same_residual(key, &candidate.0.remaining)
        );
        let view = RetainedViewEntity::new(eye.into(), None, 0);
        let addr = (eye, Some(key));
        let mut gpu = StaticMeshInstanceBuffers::default();
        gpu.primary.begin();
        gpu.primary.update(Current {
            eye,
            view,
            packet: old.clone(),
            overlap: false,
            state: EyeState {
                leased: Some(frontier),
                ..default()
            },
        });
        gpu.primary.update(Current {
            eye,
            view,
            packet: adjacent,
            overlap: false,
            state: EyeState {
                leased: Some(frontier),
                ..default()
            },
        });
        gpu.primary.set_preview(addr, view, Some(&candidate));
        gpu.primary.set_promoted(addr, view, Some(&candidate), true);
        gpu.primary.finish();
        assert!(
            gpu.primary_blocks::<Opaque3d>(Some(eye), s)
                && gpu.primary_blocks::<Opaque3d>(Some(eye), d)
        );
        let mut state = EyeLease::default();
        let render = World::new();
        // A successful past candidate cannot emit in the absence of a real
        // current incumbent/GPU proof. Restore exactly D and leave S omitted.
        guard(
            &mut world,
            &render,
            eye,
            &StaticMeshPrimaryIntent::new(&old, 17, frontier),
            &mut state,
            Some(&(candidate.clone(), true)),
        );
        assert!(state.promotion.draw.is_none());
        assert_eq!(state.promotion.reason, "incumbent has no current lease");
        gpu.primary
            .set_promoted(addr, view, Some(&candidate), false);
        assert!(gpu.primary_blocks::<Opaque3d>(Some(eye), s));
        assert!(!gpu.primary_blocks::<Opaque3d>(Some(eye), d));
        let scope = world.get::<CpuVisibilityScopes>(eye).unwrap();
        assert!(scope.same_residual(key, &stock));
        assert!(
            scope
                .get(second)
                .unwrap()
                .same_selection(&sibling_selection)
        );
        world.resource_mut::<FrameCount>().0 += 1;
        sched.run(&mut world);
        assert!(!world.resource::<Trial>().promotions.contains_key(&addr));
    }
}
