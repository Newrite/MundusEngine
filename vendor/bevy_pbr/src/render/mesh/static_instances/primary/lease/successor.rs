//! Stages an independent regional representation and stock routing beside a live incumbent.
use super::*;

pub(super) struct StagedLease {
    packet: StaticMeshPrimaryPacket,
    clock: ScopeClock,
    sample: Option<Arc<PhysicalInputs>>,
    offer: Option<Arc<Published>>,
    ready_release: MainEntityHashMap<AssetId<Mesh>>,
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
            ready_release: MainEntityHashMap::default(),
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

    if successor.routing.as_ref().is_some_and(|delta| {
        !routing_ready(
            main,
            render,
            eye,
            &incumbent.packet,
            delta,
            &staged.ready_release,
        )
    }) {
        return;
    }

    let next = next.clone();
    let removed = successor.removed.clone();
    let staged_selection = if recovery { &successor.added } else { &successor.staged }.clone();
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
                        .chain(delta.covered_added.candidates())
                        .chain(delta.covered_removed.candidates())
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
            scopes.set_staged(key, Some(&staged_selection));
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
    let transfer = routing.as_ref().and_then(|(_, _, delta)| delta.transfer.as_ref());
    tracing::debug!(target: "bevy_pbr::regional_successor",
        ?eye, ?key, previous_submission, recovery, frame = incumbent.frame,
        incumbent = %incumbent.packet.generation(), successor = %next.generation(),
        stock_routes_added = routing.as_ref().map_or(0, |(_, _, delta)| delta.covered_added.candidates().len()),
        stock_routes_removed = routing.as_ref().map_or(0, |(_, _, delta)| delta.covered_removed.candidates().len()),
        stock_released = transfer.map_or(0, |stock| stock.release.len()),
        stock_absorbed = transfer.map_or(0, |stock| stock.absorb.len()),
        "direct regional coverage transferred"
    );
}

fn routing_ready(
    main: &World,
    render: &World,
    eye: Entity,
    incumbent: &StaticMeshPrimaryPacket,
    delta: &super::super::cut::StockRoutingDelta,
    ready_release: &MainEntityHashMap<AssetId<Mesh>>,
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
    if delta.covered_added.candidates().is_empty() && delta.transfer.is_none() {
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
    let held = |entity| {
        main.get::<StaticMeshRegionalDonor>(entity)
            .is_some_and(|hold| hold.eye == eye && hold.matches(incumbent))
    };
    let ready = |id: MainEntity, expected: Option<&StaticMeshStockCoverage>| {
        let entity = id.id();
        let Some(mesh) = main.get::<Mesh3d>(entity).map(|mesh| mesh.id()) else {
            return false;
        };
        let Some(material) = main
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .map(|material| material.id().untyped())
        else {
            return false;
        };
        if main.get::<ManagedVisibilityCandidate>(entity).is_none()
            || materials.get(material).is_none()
            || ShadowDrawGeometry::get(mesh, meshes, allocator).is_none()
        {
            return false;
        }
        let instances = main.get::<StaticMeshInstances>(entity);
        let count = instances.map_or(Some(1), |i| u32::try_from(i.transforms().len()).ok());
        if expected
            .is_some_and(|e| e.material.untyped() != material || count != Some(e.rows.row_count()))
        {
            return false;
        }
        instances.is_none_or(|instances| {
            rows.owns_rigid_rows(id, mesh, material)
                && rows.instance_count(id, mesh) == count
                && rows
                    .groups
                    .get(&id)
                    .is_some_and(|group| group.poses.as_ptr() == instances.transforms().as_ptr())
        })
    };
    let transfer = delta.transfer.as_ref();
    if !delta.covered_added.candidates().iter().all(|&entity| {
        let id = MainEntity::from(entity);
        transfer.is_some_and(|stock| stock.absorb_ids.contains(&id))
            || held(entity) && ready(id, None)
    }) {
        return false;
    }
    transfer.is_none_or(|stock| {
        let Some(visible) = main.get::<VisibleEntities>(eye) else {
            return false;
        };
        let visible = visible.get(TypeId::of::<Mesh3d>());
        stock.absorb.iter().all(|draw| ready(draw.draw, Some(draw)))
            && stock.release.iter().all(|draw| {
                let id = draw.draw;
                (incumbent.0.sources.contains(&id) || held(id.id()))
                    && main
                        .get::<bevy_camera::visibility::InheritedVisibility>(id.id())
                        .is_some_and(|visibility| visibility.get())
                    && ready(id, Some(draw))
                    && (visible.binary_search(&id.id()).is_err()
                        || ready_release.get(&id).is_some_and(|&mesh| {
                            main.get::<Mesh3d>(id.id())
                                .is_some_and(|current| current.id() == mesh)
                        }))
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
        staged.ready_release.clear();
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
        if let Some(stock) = pending
            .transfer
            .as_ref()
            .filter(|stock| !stock.release.is_empty())
            && let Some(visible) = phases.visible.get(eye).ok().and_then(|v| v.get::<Mesh3d>())
            && phases
                .ready_for(
                    &current,
                    rows,
                    &stock.release_ids,
                    stock.release.iter().map(|draw| {
                        (
                            draw.draw,
                            phases.mesh_instances.mesh_asset_id(draw.draw),
                            draw.material,
                            draw.rows.row_count(),
                        )
                    }),
                    None,
                )
                .is_some()
        {
            staged
                .ready_release
                .extend(stock.release.iter().filter_map(|draw| {
                    visible
                        .entities_cpu_culling
                        .binary_search_by_key(&draw.draw, |(_, main)| *main)
                        .ok()?;
                    Some((draw.draw, phases.mesh_instances.mesh_asset_id(draw.draw)?))
                }));
        }
        staged.offer = Some(Arc::new(proof));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::num::NonZeroU32;
    use StaticMeshRangeFrontier::Parent;

    #[test]
    fn removing_residual_waits_for_exact_entity_retirement() {
        let mut main = World::new();
        let render = World::new();
        let eye = main.spawn_empty().id();
        let alias = main.spawn_empty().id().into();
        let retiring = main.spawn_empty().id();
        let retained = main.spawn_empty().id();
        let added = main.spawn_empty().id();
        let basis = StaticMeshCoverageBasis::new(Box::new([StaticMeshCoverageSlab {
            identity: [1; 32],
            rows: NonZeroU32::MIN,
        }]))
        .unwrap();
        let cover = [StaticMeshCanonicalRows::new(
            &basis,
            Box::new([StaticMeshCanonicalRun { slab: 0, rows: 0..1 }]),
        )
        .unwrap()];
        let packet = |generation| {
            StaticMeshPrimaryPacket::new_authoritative_regional(
                NonZeroU64::new(generation).unwrap(),
                [],
                [2; 32],
                &cover,
                &cover,
                [StaticMeshRegionalBinding {
                    representative: alias,
                    mesh: AssetId::default(),
                    material: AssetId::default(),
                    instance_rows: NonZeroU32::MIN,
                }],
            )
            .unwrap()
        };
        let incumbent = packet(1);
        let next = packet(2);
        let mut cut = StaticMeshPrimaryCut::default();
        let key = NonZeroU64::MIN;
        assert!(cut.install_partial(
            key,
            CpuVisibilitySelection::new([retiring, retained]),
            incumbent.clone(),
        ));
        incumbent.0.regional_coverage_frame.store(1, Ordering::Release);
        let complete = CpuVisibilitySelection::new([retained, added]);
        assert!(cut.request_regional_routing_successor(
            key,
            incumbent.generation(),
            StaticMeshPrimaryIntent::new(&next, 1, Parent),
            complete.clone(),
        ));
        let staged = cut.slots[&key].successor.as_ref().unwrap();
        let delta = staged.routing.as_ref().unwrap();
        let ready = |main: &World| {
            routing_ready(main, &render, eye, &incumbent, delta, &MainEntityHashMap::default())
        };
        assert!(!ready(&main));
        assert!(main.despawn(retiring));
        assert!(ready(&main));

        cut.commit_regional_successor(key);
        assert_eq!(cut.slots[&key].residual.candidates(), complete.candidates());
    }
}
