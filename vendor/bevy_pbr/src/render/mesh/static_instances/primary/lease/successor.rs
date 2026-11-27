//! Stages equal-coverage regional backing beside a live incumbent.
use super::*;

pub(super) struct StagedLease {
    packet: StaticMeshPrimaryPacket,
    clock: ScopeClock,
    sample: Option<Arc<PhysicalInputs>>,
    offer: Option<Arc<Published>>,
}

pub(super) fn guard(
    main: &mut World,
    render: &World,
    eye: Entity,
    key: StaticMeshCutScope,
    incumbent: &StaticMeshPrimaryIntent,
    state: &mut EyeLease,
    incumbent_receipt: Option<Option<u32>>,
) {
    use StaticMeshRangeFrontier::Parent;

    let Some(successor) = main
        .get::<StaticMeshPrimaryCut>(eye)
        .and_then(|cut| cut.slots.get(&key))
        .filter(|slot| incumbent.matches_packet(&slot.packet))
        .and_then(|slot| slot.successor.as_ref())
        .filter(|staged| {
            staged.intent.frame == incumbent.frame
                && staged.intent.packet.0.authority.bind_eye(eye)
                && !staged
                    .intent
                    .packet
                    .0
                    .authority
                    .withdrawn
                    .load(Ordering::Acquire)
        })
    else {
        state.successor = None;
        return;
    };
    let Some((_, _, _, roster)) = &state.sample else {
        state.successor = None;
        return;
    };
    let next = &successor.intent.packet;
    if state
        .successor
        .as_ref()
        .is_none_or(|s| !successor.intent.matches_packet(&s.packet))
    {
        state.successor = Some(StagedLease {
            packet: next.clone(),
            clock: ScopeClock::default(),
            sample: None,
            offer: None,
        });
    }
    let staged = state.successor.as_mut().unwrap();
    staged.sample = PhysicalInputs::sample(
        main,
        eye,
        &next.0.aliases,
        0,
        roster,
        &mut staged.clock,
        None,
        None,
        true,
        true,
    )
    .map(Arc::new);

    // The incumbent can lose physical backing after submitting the previous
    // frame. Its current logical intent still fences an independently valid
    // replacement. A live incumbent must have completed its visible draw.
    let recovery = state.active.is_none();
    if incumbent
        .packet
        .0
        .authority
        .withdrawn
        .load(Ordering::Acquire)
        || (!recovery && incumbent_receipt.is_none())
    {
        return;
    }
    let previous_submission = incumbent_receipt.flatten();
    let Some(offer) = &staged.offer else { return };
    let proof = match offer.refresh_regional_bindings(render, next, staged.sample.as_ref()) {
        Ok(rebound) => rebound.unwrap_or_else(|| offer.clone()),
        Err(_) => {
            staged.offer = None;
            return;
        }
    };

    let next = next.clone();
    let removed = successor.removed.clone();
    let added = successor.added.clone();
    let affected = if recovery {
        // The ordinary fallback may already have restored this footprint's
        // stock into the visibility list. Remove that overlap before extraction.
        CpuVisibilitySelection::new(
            removed
                .candidates()
                .iter()
                .copied()
                .chain(next.0.sources.iter().map(|id| id.id())),
        )
    } else {
        removed
    };
    let Some(mut scopes) = main.get_mut::<CpuVisibilityScopes>(eye) else {
        return;
    };
    let Some(previous_selection) = scopes.get(key).cloned() else {
        return;
    };
    scopes.set(key, next.0.proxy_only.clone());
    scopes.set_staged(key, None);
    if !affected.candidates().is_empty()
        && bevy_camera::visibility::CpuVisibilityRecovery::repair_members(main, eye, affected)
            .is_none()
    {
        if let Some(mut scopes) = main.get_mut::<CpuVisibilityScopes>(eye) {
            scopes.set(key, previous_selection);
            scopes.set_staged(key, Some(&added));
        }
        return;
    }
    main.get_mut::<StaticMeshPrimaryCut>(eye)
        .unwrap()
        .commit_regional_successor(key);

    let visible = Some(regional_visibility(main, eye, &proof));
    let receipts = (0..proof.buckets.len())
        .map(|_| DrawCount::default())
        .collect();
    state.active = Some(FrameDraws {
        application_frame: incumbent.frame,
        packet: next.clone(),
        proof: proof.clone(),
        frontier: Parent,
        receipts,
        visible,
    });
    state.clocks[0] = core::mem::take(&mut staged.clock);
    state.sample = Some((
        eye,
        next.clone(),
        [staged.sample.clone(), staged.sample.clone()],
        roster.clone(),
    ));
    state.successor = None;
    state.offer = Some(proof);
    state.last_reason = "regional successor acquired coverage";
    next.0
        .authority
        .offer_hint
        .store(Parent.hint(), Ordering::Release);
    next.0
        .regional_coverage_frame
        .store(u64::from(incumbent.frame) + 1, Ordering::Release);
    tracing::debug!(target: "bevy_pbr::regional_successor",
        ?eye, ?key, previous_submission, recovery, frame = incumbent.frame,
        incumbent = %incumbent.packet.generation(), successor = %next.generation(),
        "direct regional coverage transferred"
    );
}

impl StaticMeshPrimarySteady {
    /// Verify a staged packet's device backing without granting it coverage.
    pub fn stage_regional_successor(
        &mut self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
    ) -> bool {
        let address = packet.address(eye);
        let Some(staged) = self
            .eyes
            .get_mut(&address)
            .and_then(|s| s.successor.as_mut())
        else {
            return false;
        };
        let Some((view, pending, _)) = rows.primary.successors.get(&address) else {
            return false;
        };
        let Some(sample) = &staged.sample else {
            return false;
        };
        if !Arc::ptr_eq(&staged.packet.0, &packet.0)
            || !Arc::ptr_eq(&pending.0, &packet.0)
            || packet.0.authority.withdrawn.load(Ordering::Acquire)
        {
            return false;
        }
        let current = Current {
            eye,
            view: *view,
            packet: packet.clone(),
            overlap: false,
            state: EyeState::default(),
        };
        let Some(proof) = Published::capture(
            eye,
            packet,
            StaticMeshRangeFrontier::Parent,
            sample,
            &current,
            rows,
            phases,
        ) else {
            return false;
        };
        staged.offer = Some(Arc::new(proof));
        true
    }
}
