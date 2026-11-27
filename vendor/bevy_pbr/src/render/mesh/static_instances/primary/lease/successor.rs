//! Stages equal-coverage regional backing and stock routing beside a live incumbent.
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

    let Some(slot) = main
        .get::<StaticMeshPrimaryCut>(eye)
        .and_then(|cut| cut.slots.get(&key))
        .filter(|slot| incumbent.matches_packet(&slot.packet))
    else {
        state.successor = None;
        return;
    };
    let Some(successor) = slot.successor.as_ref().filter(|staged| {
        staged.intent.frame == incumbent.frame
            && staged.intent.packet.0.authority.bind_eye(eye)
            && !staged
                .intent
                .packet
                .0
                .authority
                .withdrawn
                .load(Ordering::Acquire)
    }) else {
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

    if successor
        .routing
        .as_ref()
        .is_some_and(|delta| !routing_ready(main, render, eye, &incumbent.packet, delta))
    {
        return;
    }

    let next = next.clone();
    let removed = successor.removed.clone();
    let added = successor.added.clone();
    let routing = successor.routing.as_ref().map(|routing| {
        (
            slot.complete.clone(),
            slot.residual.clone(),
            routing.clone(),
        )
    });
    let affected = if recovery || routing.is_some() {
        CpuVisibilitySelection::new(
            removed
                .candidates()
                .iter()
                .copied()
                .chain(routing.iter().flat_map(|(_, _, delta)| {
                    delta
                        .added
                        .candidates()
                        .iter()
                        .chain(delta.removed.candidates())
                        .copied()
                }))
                // Recovery may have restored the old covered stock to visibility.
                .chain(
                    recovery
                        .then_some(&next.0.sources)
                        .into_iter()
                        .flatten()
                        .map(|id| id.id()),
                ),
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
    if let Some((before, _, delta)) = &routing {
        if !scopes.replace_footprint(key, before, &delta.complete, &delta.added, &delta.removed) {
            return;
        }
        scopes.set_residual(key, delta.residual.clone());
    }
    scopes.set(key, next.0.proxy_only.clone());
    scopes.set_staged(key, None);
    if !affected.candidates().is_empty()
        && bevy_camera::visibility::CpuVisibilityRecovery::repair_members(main, eye, affected)
            .is_none()
    {
        if let Some(mut scopes) = main.get_mut::<CpuVisibilityScopes>(eye) {
            scopes.set(key, previous_selection);
            scopes.set_staged(key, Some(&added));
            if let Some((before, residual, delta)) = &routing {
                scopes.replace_footprint(
                    key,
                    &delta.complete,
                    before,
                    &delta.removed,
                    &delta.added,
                );
                scopes.set_residual(key, residual.clone());
            }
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
        stock_routes_added = routing.as_ref().map_or(0, |(_, _, delta)| delta.covered_added.candidates().len()),
        stock_routes_removed = routing.as_ref().map_or(0, |(_, _, delta)| delta.covered_removed.candidates().len()),
        "direct regional coverage transferred"
    );
}

fn routing_ready(
    main: &World,
    render: &World,
    eye: Entity,
    incumbent: &StaticMeshPrimaryPacket,
    delta: &super::super::cut::StockRoutingDelta,
) -> bool {
    // A live ordinary draw would re-enter the unclaimed remainder on removal.
    // Retire the physical draw while the incumbent still covers its source.
    if delta
        .removed
        .candidates()
        .iter()
        .any(|&id| main.entities().contains(id))
    {
        return false;
    }
    if delta.covered_added.candidates().is_empty() {
        return true;
    }
    let Some(rows) = render.get_resource::<StaticMeshInstanceBuffers>() else {
        return false;
    };
    let Some(meshes) = render.get_resource::<RenderAssets<RenderMesh>>() else {
        return false;
    };
    let Some(allocator) = render.get_resource::<MeshAllocator>() else {
        return false;
    };
    let Some(materials) = render.get_resource::<ErasedRenderAssets<PreparedMaterial>>() else {
        return false;
    };
    delta.covered_added.candidates().iter().all(|&entity| {
        let Some(hold) = main.get::<StaticMeshRegionalDonor>(entity) else {
            return false;
        };
        let Some(mesh) = main.get::<Mesh3d>(entity).map(|mesh| mesh.id()) else {
            return false;
        };
        let Some(material) = main
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .map(|material| material.id().untyped())
        else {
            return false;
        };
        if hold.eye != eye
            || !hold.matches(incumbent)
            || main.get::<ManagedVisibilityCandidate>(entity).is_none()
            || materials.get(material).is_none()
            || ShadowDrawGeometry::get(mesh, meshes, allocator).is_none()
        {
            return false;
        }
        let id = MainEntity::from(entity);
        main.get::<StaticMeshInstances>(entity)
            .is_none_or(|instances| {
                rows.owns_rigid_rows(id, mesh, material)
                    && rows.instance_count(id, mesh)
                        == u32::try_from(instances.transforms().len()).ok()
                    && rows.groups.get(&id).is_some_and(|group| {
                        group.poses.as_ptr() == instances.transforms().as_ptr()
                    })
            })
    })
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
        let Some(pending) = rows.primary.successors.get(&address) else {
            return false;
        };
        let Some(sample) = &staged.sample else {
            return false;
        };
        if !Arc::ptr_eq(&staged.packet.0, &packet.0)
            || !Arc::ptr_eq(&pending.packet.0, &packet.0)
            || packet.0.authority.withdrawn.load(Ordering::Acquire)
        {
            return false;
        }
        let current = Current {
            eye,
            view: pending.view,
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
