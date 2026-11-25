//! Stock point cubes and directional/spot arrays shared by all cameras.
use std::collections::BTreeMap;

use bevy_ecs::prelude::*;
use bevy_render::{
    dedicated_memory::{DedicatedGpuBudget, DedicatedGpuReservation},
    render_resource::*,
    renderer::{RenderDevice, RenderQueue},
    texture::CachedTexture,
};

use super::CORE_3D_SHADOW_MAP_FORMAT;

/// The host's shared physical admission and retirement policy for stock shadow maps.
#[derive(Resource)]
pub struct StockShadowBudget {
    policy: DedicatedGpuBudget,
    revision: Box<dyn Fn() -> u64 + Send + Sync>,
    request_growth: Box<dyn Fn(u64) + Send + Sync>,
}

impl StockShadowBudget {
    /// Report the next physical growth required for full quality. Retry after physical headroom changes.
    pub fn new(
        policy: DedicatedGpuBudget,
        revision: impl Fn() -> u64 + Send + Sync + 'static,
        request_growth: impl Fn(u64) + Send + Sync + 'static,
    ) -> Self {
        Self {
            policy,
            revision: Box::new(revision),
            request_growth: Box::new(request_growth),
        }
    }
}

/// The allocation's usage and layout. Zero maps still require a valid sampled view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Layout {
    edge: u32,
    maps: u32,
    copy: bool,
}

impl Layout {
    fn covers(self, request: Self) -> bool {
        self.maps >= request.maps && self.edge >= request.edge && (!request.copy || self.copy)
    }
}

struct Generation<T> {
    layout: Layout,
    image: T,
    charge: Option<DedicatedGpuReservation>,
}

struct Generations<T> {
    active: [Option<Generation<T>>; 2],
    // Stable frames touch only their active entry. An eviction costs two ordered lookups.
    inactive: BTreeMap<(Role, Layout), (u64, Generation<T>)>,
    order: BTreeMap<u64, (Role, Layout)>,
    sequence: u64,
    denied: [Option<(Layout, u64)>; 2],
    last_bound: [Option<Layout>; 2],
}

impl<T> Default for Generations<T> {
    fn default() -> Self {
        Self {
            active: [None, None],
            inactive: Default::default(),
            order: Default::default(),
            sequence: 0,
            denied: [None, None],
            last_bound: [None, None],
        }
    }
}

impl<T> Generations<T> {
    fn activate(&mut self, role: Role, mut next: Generation<T>) {
        if let Some(charge) = &mut next.charge {
            charge.set_pinned(true);
        }
        self.withdraw(role);
        self.active[role as usize] = Some(next);
    }

    fn withdraw(&mut self, role: Role) {
        let slot = role as usize;
        self.denied[slot] = None;
        if let Some(mut previous) = self.active[slot].take()
            && let Some(charge) = &mut previous.charge
        {
            charge.set_pinned(false);
            self.sequence += 1;
            let key = (role, previous.layout);
            self.last_bound[slot] = Some(previous.layout);
            self.order.insert(self.sequence, key);
            self.inactive.insert(key, (self.sequence, previous));
        }
    }

    fn reuse(&mut self, role: Role, layout: Layout) -> bool {
        let Some((age, generation)) = self.inactive.remove(&(role, layout)) else {
            return false;
        };
        self.order.remove(&age);
        tracing::debug!(target:"mundus::stock_shadow", ?role, ?layout, "reused inactive stock shadow backing");
        self.activate(role, generation);
        true
    }

    fn evict_oldest(&mut self) -> u64 {
        let Some((_, key)) = self.order.pop_first() else {
            return 0;
        };
        let (_, generation) = self.inactive.remove(&key).unwrap();
        let bytes = generation.charge.as_ref().unwrap().bytes();
        tracing::debug!(target:"mundus::stock_shadow", role=?key.0, layout=?generation.layout, bytes, "retiring inactive stock shadow allocation under shared pressure");
        bytes
    }

    fn select(
        &mut self,
        role: Role,
        request: Layout,
        revision: u64,
        pressure: impl FnOnce() -> u64,
        mut allocate: impl FnMut(Layout) -> Option<Generation<T>>,
    ) {
        let slot = role as usize;
        let active = self.active[slot].as_ref().map(|g| g.layout);
        if active == Some(request) {
            self.denied[slot] = None;
            return;
        }
        if self.denied[slot] == Some((request, revision)) {
            return;
        }
        self.denied[slot] = None;
        // A larger array can publish a smaller set of same-resolution maps without churn.
        if request.maps > 0
            && active.is_some_and(|g| g.edge == request.edge && g.covers(request))
            && pressure() == 0
        {
            return;
        }
        let mut candidate = request;
        loop {
            if active == Some(candidate) {
                break;
            }
            if self.reuse(role, candidate) {
                break;
            }
            if candidate != request && active.is_some_and(|g| g.covers(candidate)) {
                break;
            }
            if let Some(generation) = allocate(candidate) {
                self.activate(role, generation);
                break;
            }
            // Mirror copying is optional. Preserve full-resolution stock shading on denial.
            if active.is_some_and(|g| g.maps >= request.maps && g.edge >= request.edge) {
                break;
            }
            if candidate.edge > 1 {
                candidate.edge = (candidate.edge / 2).max(1);
            } else if candidate.maps > active.map_or(0, |g| g.maps) {
                let fewer = candidate.maps / 2;
                if active.is_some_and(|current| fewer <= current.maps) {
                    break;
                }
                candidate.maps = fewer;
                if candidate.maps > 0 {
                    candidate.edge = request.edge;
                }
            } else {
                break;
            }
        }
        if !self.active[slot]
            .as_ref()
            .is_some_and(|g| g.layout.covers(request))
        {
            self.denied[slot] = Some((request, revision));
        }
    }

    fn pending_growth(&self) -> u64 {
        [Role::Point, Role::DirectionalSpot]
            .into_iter()
            .filter_map(|role| {
                let (layout, _) = self.denied[role as usize]?;
                let active = self.active[role as usize].as_ref();
                // An optional mirror copy capability alone must not evict stock shading coverage.
                (!active
                    .is_some_and(|g| g.layout.maps >= layout.maps && g.layout.edge >= layout.edge))
                .then(|| role.bytes(layout))
            })
            .min()
            .unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Role {
    Point,
    DirectionalSpot,
}

impl Role {
    fn bytes(self, layout: Layout) -> u64 {
        let (_, layers, _) = self.layout();
        u64::from(layout.edge).pow(2) * u64::from(layout.maps.max(1)) * u64::from(layers) * 4
    }

    fn layout(self) -> (&'static str, u32, TextureViewDimension) {
        match self {
            Self::Point => (
                "mundus.lighting/shadow/stock_point_depth",
                6,
                if cfg!(any(
                    target_abi = "sim",
                    all(
                        target_arch = "wasm32",
                        feature = "webgl",
                        not(feature = "webgpu")
                    )
                )) {
                    TextureViewDimension::Cube
                } else {
                    TextureViewDimension::CubeArray
                },
            ),
            Self::DirectionalSpot => (
                "mundus.lighting/shadow/stock_directional_spot_depth",
                1,
                if cfg!(all(
                    target_arch = "wasm32",
                    feature = "webgl",
                    not(feature = "webgpu")
                )) {
                    TextureViewDimension::D2
                } else {
                    TextureViewDimension::D2Array
                },
            ),
        }
    }

    fn allocate(
        self,
        layout: Layout,
        budget: Option<&StockShadowBudget>,
        device: &RenderDevice,
    ) -> Option<Generation<CachedTexture>> {
        let (label, layers, dimension) = self.layout();
        let size = super::light::stock_shadow_extent(layout.edge, layout.maps as usize, layers);
        let mut charge = match budget {
            Some(budget) => Some(budget.policy.reserve(self.bytes(layout))?),
            None => None,
        };
        if let Some(charge) = &mut charge {
            charge.begin_allocation();
        }
        let mut usage = TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING;
        if layout.copy {
            usage |= TextureUsages::COPY_SRC | TextureUsages::COPY_DST;
        }
        let texture = device.create_texture(&TextureDescriptor {
            label: Some(label),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: CORE_3D_SHADOW_MAP_FORMAT,
            usage,
            view_formats: &[],
        });
        tracing::debug!(target:"mundus::stock_shadow", role=?self, ?layout, texture=?texture.id(), bytes=self.bytes(layout), "allocated stock shadow backing");
        let default_view = texture.create_view(&TextureViewDescriptor {
            label: Some(match self {
                Self::Point => "point_light_shadow_map_array_texture_view",
                Self::DirectionalSpot => "directional_light_shadow_map_array_texture_view",
            }),
            dimension: Some(dimension),
            aspect: TextureAspect::DepthOnly,
            ..Default::default()
        });
        if let Some(charge) = &mut charge {
            let retired = texture.clone();
            charge.destroy_after_use(move || retired.destroy());
            charge.confirm();
        }
        Some(Generation {
            layout,
            image: CachedTexture {
                texture,
                default_view,
            },
            charge,
        })
    }
}

/// Device-generation scoped stock shadow targets.
#[derive(Resource, Default)]
pub struct StockShadowTargets {
    generations: Generations<CachedTexture>,
    published_growth: Option<u64>,
}

impl StockShadowTargets {
    /// Full-resolution physical capacity of the currently pinned directional/spot array.
    /// A request of the same edge fitting these layers retains that edge even on
    /// allocation denial. Cleanup retires only inactive targets.
    pub fn directional_capacity(&self) -> Option<(u32, u32)> {
        let layout = self.generations.active[Role::DirectionalSpot as usize]
            .as_ref()?
            .layout;
        (layout.maps > 0).then_some((layout.edge, layout.maps))
    }

    pub(super) fn withdraw_bindings(&mut self) -> bool {
        let had_bindings = self.generations.active.iter().any(Option::is_some);
        for role in [Role::Point, Role::DirectionalSpot] {
            self.generations.withdraw(role);
        }
        had_bindings
    }

    pub(super) fn clear_requests(&mut self) {
        self.generations.denied = [None, None];
    }

    pub(super) fn prepare(
        &mut self,
        budget: Option<&StockShadowBudget>,
        device: &RenderDevice,
        role: Role,
        edge: u32,
        maps: usize,
        copy: bool,
    ) -> Option<(CachedTexture, usize)> {
        let request = Layout {
            edge: if maps == 0 {
                1
            } else {
                edge.clamp(1, device.limits().max_texture_dimension_2d)
            },
            maps: maps as u32,
            copy,
        };
        self.generations.select(
            role,
            request,
            budget.map_or(0, |b| (b.revision)()),
            || budget.map_or(0, |b| b.policy.pressure()),
            |layout| role.allocate(layout, budget, device),
        );
        self.generations.active[role as usize]
            .as_ref()
            .map(|g| (g.image.clone(), maps.min(g.layout.maps as usize)))
    }

    /// Reserve both mandatory sampled bindings before a large real array can exhaust startup headroom.
    pub(super) fn ensure_bindings(
        &mut self,
        budget: Option<&StockShadowBudget>,
        device: &RenderDevice,
    ) -> bool {
        for role in [Role::Point, Role::DirectionalSpot] {
            if self.generations.active[role as usize].is_some() {
                continue;
            }
            if !self.generations.last_bound[role as usize]
                .is_some_and(|layout| self.generations.reuse(role, layout))
                && self.prepare(budget, device, role, 1, 0, false).is_none()
            {
                return false;
            }
        }
        true
    }
}

pub(crate) fn cleanup_stock_shadows(
    mut targets: ResMut<StockShadowTargets>,
    budget: Option<Res<StockShadowBudget>>,
    queue: Res<RenderQueue>,
) {
    if let Some(budget) = budget {
        let growth = targets.generations.pending_growth();
        if Some(growth) != targets.published_growth {
            (budget.request_growth)(growth);
            targets.published_growth = Some(growth);
        }
        if !targets.generations.inactive.is_empty() {
            let mut shortage = budget.policy.pressure();
            while shortage > 0 {
                let released = targets.generations.evict_oldest();
                if released == 0 {
                    break;
                }
                shortage = shortage.saturating_sub(released);
            }
        }
        budget.policy.fence_retired(&queue);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_render::dedicated_memory::DedicatedGpuLease;
    use std::sync::{Arc, Mutex};

    struct Charge(Arc<Mutex<Vec<&'static str>>>);
    impl DedicatedGpuLease for Charge {
        fn set_pinned(&mut self, pinned: bool) {
            self.0
                .lock()
                .unwrap()
                .push(if pinned { "pin" } else { "unpin" });
        }
        fn confirm(&mut self) {
            self.0.lock().unwrap().push("confirm");
        }
        fn retire(&mut self) {
            self.0.lock().unwrap().push("retire");
        }
    }

    #[test]
    fn reuses_exact_inactive_backing_and_reclaims_only_withdrawn_targets() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let callback = Arc::clone(&events);
        let budget =
            DedicatedGpuBudget::new(move |_| Some(Box::new(Charge(callback.clone()))), || 0);
        let low = Layout {
            edge: 16,
            maps: 1,
            copy: false,
        };
        let high = Layout { edge: 32, ..low };
        let mut stock = Generations::<u32>::default();
        let mut allocated = 0;
        let role = Role::DirectionalSpot;
        let mut allocate = |layout| {
            let mut charge = budget.reserve(role.bytes(layout)).unwrap();
            charge.begin_allocation();
            charge.confirm();
            allocated += 1;
            Some(Generation {
                layout,
                image: allocated,
                charge: Some(charge),
            })
        };
        stock.select(role, low, 0, || 0, &mut allocate);
        stock.select(role, high, 0, || 0, &mut allocate);
        stock.select(
            role,
            low,
            0,
            || 0,
            |_| panic!("exact dormant backing must be reused"),
        );
        assert_eq!(stock.active[role as usize].as_ref().unwrap().image, 1);
        // The final camera can withdraw both bindings before the queue fence.
        stock.withdraw(role);
        assert!(stock.active[role as usize].is_none());
        let prior = stock.last_bound[role as usize].unwrap();
        assert!(stock.reuse(role, prior));
        assert_eq!(stock.active[role as usize].as_ref().unwrap().image, 1);
        assert_eq!(allocated, 2);
        assert_eq!(stock.evict_oldest(), role.bytes(high));
        assert_eq!(stock.evict_oldest(), 0);
        assert_eq!(stock.active[role as usize].as_ref().unwrap().image, 1);
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|&&s| s == "retire")
                .count(),
            1
        );
    }

    #[test]
    fn active_directional_capacity_keeps_its_edge_for_any_fitting_request_under_pressure() {
        let role = Role::DirectionalSpot;
        let layout = Layout {
            edge: 2048,
            maps: 6,
            copy: false,
        };
        for maps in 4..=layout.maps {
            for copy in [false, true] {
                let mut stock = Generations::default();
                stock.activate(
                    role,
                    Generation {
                        layout,
                        image: (),
                        charge: None,
                    },
                );
                stock.select(
                    role,
                    Layout {
                        maps,
                        copy,
                        ..layout
                    },
                    2,
                    || u64::MAX,
                    |_| None,
                );
                let kept = stock.active[role as usize].as_ref().unwrap().layout;
                assert_eq!(kept.edge, layout.edge);
                assert!(kept.maps >= maps);
            }
        }
    }

    #[test]
    fn unavailable_optional_copy_preserves_full_resolution_stock_maps() {
        let mut stock = Generations::default();
        let role = Role::DirectionalSpot;
        let original = Layout {
            edge: 1024,
            maps: 4,
            copy: false,
        };
        stock.select(
            role,
            original,
            0,
            || 0,
            |layout| {
                Some(Generation {
                    layout,
                    image: 1,
                    charge: None,
                })
            },
        );
        let mut attempts = 0;
        stock.select(
            role,
            Layout {
                copy: true,
                ..original
            },
            1,
            || 0,
            |_| {
                attempts += 1;
                None
            },
        );
        assert_eq!(attempts, 1);
        assert_eq!(
            stock.active[role as usize].as_ref().unwrap().layout,
            original
        );
        assert_eq!(stock.pending_growth(), 0);
    }

    #[test]
    fn native_denial_preserves_layout_and_retries_only_after_capacity_changes() {
        let mut stock = Generations::default();
        let role = Role::Point;
        let desired = Layout {
            edge: 1024,
            maps: 3,
            copy: false,
        };
        let allocate = |layout| {
            Some(Generation {
                layout,
                image: (),
                charge: None,
            })
        };
        stock.select(
            role,
            desired,
            0,
            || 0,
            |layout| {
                if layout.edge <= 512 {
                    allocate(layout)
                } else {
                    None
                }
            },
        );
        let incumbent = stock.active[role as usize].as_ref().unwrap().layout;
        assert_eq!((incumbent.maps, incumbent.edge), (3, 512));
        assert_eq!(stock.pending_growth(), role.bytes(desired));
        stock.select(
            role,
            desired,
            0,
            || 0,
            |_| panic!("physical capacity did not change"),
        );
        stock.select(role, incumbent, 0, || 0, |_| unreachable!());
        assert_eq!(stock.pending_growth(), 0);
        stock.select(role, desired, 1, || 0, allocate);
        assert_eq!(
            stock.active[role as usize].as_ref().unwrap().layout,
            desired
        );
        let extra = Layout { maps: 5, ..desired };
        stock.select(role, extra, 2, || 0, |_| None);
        assert_eq!(
            stock.active[role as usize].as_ref().unwrap().layout,
            desired
        );
    }
}
