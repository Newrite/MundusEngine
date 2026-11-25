//! Current main-world raster identity of rigid placement pages, collected alongside model rows.

use super::*;
use bevy_camera::visibility::InheritedVisibility;
use bevy_ecs::entity::EntityHashMap;
use bevy_light::shadow_spatial::ShadowCasterPage;
use bevy_mesh::morph::MeshMorphWeights;
use core::sync::atomic::{AtomicU64, Ordering};

pub(super) type PageRoles<'w, 's> = Query<
    'w,
    's,
    (
        &'static ShadowCasterPage,
        Option<&'static InheritedVisibility>,
        Option<&'static RenderLayers>,
        Option<&'static RenderEntity>,
        Has<NotShadowCaster>,
        Has<VisibilityRange>,
        Has<SkinnedMesh>,
        Has<MeshMorphWeights>,
    ),
>;

/// Revisions of nonempty, main-world caster pages in the completed static-instance extraction.
/// Insert in the render world to opt in, and read after [`ExtractStaticMeshInstances`].
/// First authenticate the complete source subset and its page membership. An unchanged
/// revision then preserves those members' mesh, material handle, poses, transform,
/// stock eligibility, layers and main/render pairing. Material assets, GPU resources,
/// cascade visibility and per-view LOD selections have separate owners.
#[derive(Resource, Default)]
pub struct StaticShadowCasterPageRevisions {
    members: MainEntityHashMap<Member>,
    pages: EntityHashMap<Page>,
    previous: u64,
    current: u64,
}

struct Member {
    page: Entity,
    seen: u64,
    render: Entity,
    eligible: bool,
    layers: RenderLayers,
}

#[derive(Default)]
struct Page {
    revision: u64,
    members: usize,
    seen: usize,
}

impl StaticShadowCasterPageRevisions {
    /// Stamp for an observed main-world page root. A missing root has no authority.
    pub fn get(&self, root: Entity) -> Option<u64> {
        self.pages.get(&root).map(|p| p.revision)
    }

    pub(super) fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub(super) fn begin(&mut self) {
        // One new stamp per extraction, also unique across resource reinstallation.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.previous = self.current;
        self.current = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("static shadow caster page revision exhausted");
    }

    pub(super) fn remove(&mut self, main: MainEntity) {
        self.members.remove(&main);
    }

    pub(super) fn observe(
        &mut self,
        main: MainEntity,
        root: Entity,
        render: Entity,
        eligible: bool,
        layers: &RenderLayers,
        source_changed: bool,
    ) {
        let changed = match self.members.entry(main) {
            Entry::Vacant(entry) => {
                entry.insert(Member {
                    page: root,
                    seen: self.current,
                    render,
                    eligible,
                    layers: layers.clone(),
                });
                true
            }
            Entry::Occupied(mut entry) => {
                let member = entry.get_mut();
                let changed = source_changed
                    || member.seen != self.previous
                    || member.page != root
                    || member.render != render
                    || member.eligible != eligible
                    || &member.layers != layers;
                if changed {
                    member.page = root;
                    member.render = render;
                    member.eligible = eligible;
                    if &member.layers != layers {
                        member.layers.clone_from(layers);
                    }
                }
                member.seen = self.current;
                changed
            }
        };
        let page = self.pages.entry(root).or_default();
        page.seen += 1;
        if changed {
            page.revision = self.current;
        }
    }

    pub(super) fn finish(&mut self) -> usize {
        let mut tracked = 0;
        self.pages.retain(|_, page| {
            // Default-disabling filters can withdraw a member without a component removal.
            // A same-sized swap is caught by the incoming member's page or observation gap.
            if page.members != page.seen {
                page.revision = self.current;
            }
            page.members = core::mem::take(&mut page.seen);
            tracked += page.members;
            page.members != 0
        });
        tracked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_pages_preserve_revisions_and_moves_remaps_and_withdrawals_revoke_them() {
        let mut world = World::new();
        let [a, b, x, y, z, remap] = core::array::from_fn(|_| world.spawn_empty().id());
        let mut revisions = StaticShadowCasterPageRevisions::default();
        let layers = RenderLayers::default();
        let frame = |r: &mut StaticShadowCasterPageRevisions,
                     draws: &[(Entity, Entity, Entity, bool)]| {
            r.begin();
            for &(main, page, render, changed) in draws {
                r.observe(main.into(), page, render, true, &layers, changed);
            }
            assert_eq!(r.finish(), draws.len());
            (r.get(a), r.get(b))
        };
        let original = [(x, a, x, false), (y, b, y, false), (z, b, z, false)];
        let first = frame(&mut revisions, &original);
        assert_eq!(first, frame(&mut revisions, &original));
        let moved = [(x, b, x, false), (y, a, y, false), (z, b, z, false)];
        let second = frame(&mut revisions, &moved);
        assert_ne!(first.0, second.0);
        assert_ne!(first.1, second.1);
        let mut remapped = moved;
        remapped[0].2 = remap;
        let third = frame(&mut revisions, &remapped);
        assert_eq!(second.0, third.0);
        assert_ne!(second.1, third.1);
        let hidden = frame(&mut revisions, &remapped[1..]);
        assert_ne!(third.1, hidden.1);
        let restored = frame(&mut revisions, &remapped);
        assert_ne!(hidden.1, restored.1);
        revisions.remove(z.into());
        assert_ne!(restored.1, frame(&mut revisions, &remapped).1);
        let empty = frame(&mut revisions, &[]);
        assert_eq!(empty, (None, None));
        assert_ne!(first, frame(&mut revisions, &original));
        assert_ne!(
            first,
            frame(&mut StaticShadowCasterPageRevisions::default(), &original)
        );
    }

    #[test]
    fn current_source_and_stock_roles_invalidate_only_their_page() {
        let mut world = World::new();
        let [page, other, x, y] = core::array::from_fn(|_| world.spawn_empty().id());
        let mut r = StaticShadowCasterPageRevisions::default();
        let mut frame = |eligible, layers: &RenderLayers, source_changed| {
            r.begin();
            r.observe(x.into(), page, x, eligible, layers, source_changed);
            r.observe(y.into(), other, y, true, &RenderLayers::default(), false);
            r.finish();
            (r.get(page).unwrap(), r.get(other).unwrap())
        };
        let a = frame(true, &RenderLayers::default(), false);
        let b = frame(false, &RenderLayers::default(), false);
        let c = frame(true, &RenderLayers::layer(3), false);
        let d = frame(true, &RenderLayers::layer(3), true);
        assert!(a.0 < b.0 && b.0 < c.0 && c.0 < d.0);
        assert_eq!([a.1; 3], [b.1, c.1, d.1]);
    }
}
