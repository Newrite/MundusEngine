//! Distance-band selection for one consumer's spatial HLOD coverage.
//!
//! Traverse from roots to leaves. A selected proxy ends traversal of its covered
//! members. A selected child frontier uses the complete current choice for each subtree.

use serde::{Deserialize, Serialize};

use super::{HlodLevel, HlodNode, HlodRequest};
use crate::{Bounds, Record, WorldError, decode, invalid};

/// Distance to conservative group bounds, in meters. Use the same bounds convention
/// as the profile's authored distances and the cook's near-edge quality checks.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub struct HlodDistance(f64);

impl HlodDistance {
    pub const fn meters(self) -> f64 {
        self.0
    }

    pub fn from_meters(meters: f64) -> Result<Self, WorldError> {
        if !meters.is_finite() || meters < 0.0 {
            return Err(invalid("HLOD distance must be finite and nonnegative"));
        }
        Ok(Self(meters))
    }

    /// Euclidean distance to the nearest point of the group's world-space bounds.
    pub fn to_bounds(position: [f32; 3], bounds: Bounds) -> Result<Self, WorldError> {
        let mut squared_meters = 0.0;
        for ((position, min), max) in position.into_iter().zip(bounds.min).zip(bounds.max) {
            if !position.is_finite() || !min.is_finite() || !max.is_finite() || min > max {
                return Err(invalid("invalid view position or HLOD group bounds"));
            }
            let position = f64::from(position);
            let meters = (f64::from(min) - position)
                .max(position - f64::from(max))
                .max(0.0);
            squared_meters += meters * meters;
        }
        Ok(Self(squared_meters.sqrt()))
    }
}

/// A transition from finer coverage to the proxy of one spatial group. Entering
/// uses `>= enter_meters`, and leaving uses `<= exit_meters`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(transparent)]
pub struct HlodDistanceBand(DistanceBandRecord);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct DistanceBandRecord {
    enter_meters: f64,
    exit_meters: f64,
    prefetch_enter_meters: f64,
    prefetch_exit_meters: f64,
}

impl HlodDistanceBand {
    pub fn new(
        enter_meters: f64,
        exit_meters: f64,
        prefetch_enter_meters: f64,
        prefetch_exit_meters: f64,
    ) -> Result<Self, WorldError> {
        Self::from_record(DistanceBandRecord {
            enter_meters,
            exit_meters,
            prefetch_enter_meters,
            prefetch_exit_meters,
        })
    }

    fn from_record(record: DistanceBandRecord) -> Result<Self, WorldError> {
        let distances = [
            record.enter_meters,
            record.exit_meters,
            record.prefetch_enter_meters,
            record.prefetch_exit_meters,
        ];
        if distances
            .into_iter()
            .any(|meters| !meters.is_finite() || meters < 0.0)
            || record.exit_meters >= record.enter_meters
            || record.prefetch_enter_meters > record.enter_meters
            || record.prefetch_exit_meters < record.exit_meters
        {
            return Err(invalid(
                "invalid HLOD band: expected finite nonnegative distances, exit < enter, \
                 prefetch_enter <= enter, and exit <= prefetch_exit",
            ));
        }
        Ok(Self(record))
    }

    pub fn enter_meters(self) -> f64 {
        self.0.enter_meters
    }

    /// Authored near edge for validating the proxy's quality, in meters.
    pub fn exit_meters(self) -> f64 {
        self.0.exit_meters
    }

    /// Geometric admission of this proxy before checking its readiness.
    pub fn wants_proxy(self, distance: HlodDistance, was_proxy: bool) -> bool {
        if was_proxy {
            distance.0 > self.0.exit_meters
        } else {
            distance.0 >= self.0.enter_meters
        }
    }
}

/// Authored distance bands for a single HLOD profile. The owner resolves the record
/// through its VFS and applies its own profile and consumer eligibility.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HlodDistanceBands {
    bands: [HlodDistanceBand; 4],
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DistanceBandsRecord {
    version: u32,
    cell_128: DistanceBandRecord,
    cell_256: DistanceBandRecord,
    cell_512: DistanceBandRecord,
    cell_1024: DistanceBandRecord,
}

impl Record for DistanceBandsRecord {
    const CURRENT_VERSION: u32 = 2;
    const NAME: &'static str = "HLOD distance bands";

    fn version(&self) -> u32 {
        self.version
    }
}

impl HlodDistanceBands {
    /// Bands in [`HlodLevel::ALL`] order. Each coarser transition must be at
    /// least as far as the corresponding finer transition.
    pub fn new(bands: [HlodDistanceBand; 4]) -> Result<Self, WorldError> {
        if bands.windows(2).any(|pair| {
            let [finer, coarser] = [pair[0], pair[1]];
            coarser.0.enter_meters < finer.0.enter_meters
                || coarser.exit_meters() < finer.exit_meters()
        }) {
            return Err(invalid(
                "HLOD enter and exit distances must each be nondecreasing from finer to coarser levels",
            ));
        }
        Ok(Self { bands })
    }

    pub fn band(&self, level: HlodLevel) -> HlodDistanceBand {
        self.bands[level.index()]
    }

    /// Decode an authored version 2 record with `cell_128`, `cell_256`,
    /// `cell_512`, and `cell_1024` bands.
    /// Each band gives `enter_meters`, `exit_meters`, `prefetch_enter_meters`,
    /// and `prefetch_exit_meters` as absolute distances from its group's bounds.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WorldError> {
        let record: DistanceBandsRecord = decode(bytes)?;
        Self::new([
            HlodDistanceBand::from_record(record.cell_128)?,
            HlodDistanceBand::from_record(record.cell_256)?,
            HlodDistanceBand::from_record(record.cell_512)?,
            HlodDistanceBand::from_record(record.cell_1024)?,
        ])
    }

    /// Select one complete representation of `node`. Pass the coverage last
    /// applied to this node, profile and consumer, or `Source` on first use.
    /// The owner supplies readiness from one snapshot and keeps the current coherent
    /// frontier until the selected receipts and source suppression can swap together.
    /// `Source` requires the owner's current ordinary source fallback for the node.
    pub fn select(
        &self,
        node: HlodNode,
        distance: HlodDistance,
        previous: HlodCoverage,
        mut readiness: impl FnMut(HlodCoverageCheck) -> HlodCoverageReadiness,
    ) -> HlodSelection {
        let level = node.level();
        let band = self.band(level);
        let finer = match level {
            HlodLevel::Cell128 => HlodCoverage::Source,
            _ => HlodCoverage::Children,
        };
        let meters = distance.0;
        let proxy_active = previous == HlodCoverage::Proxy;
        let wants_proxy = band.wants_proxy(distance, proxy_active);
        let band = band.0;

        if wants_proxy && let Some(proxy) = current_proxy(node, &mut readiness) {
            return HlodSelection {
                frontier: proxy,
                prefetch: (meters <= band.prefetch_exit_meters).then_some(finer),
            };
        }

        let finer_frontier = if finer == HlodCoverage::Children {
            current_children(node, &mut readiness)
        } else {
            // A leaf checks source readiness before replacing an applied proxy.
            let ready = !proxy_active
                || wants_proxy
                || readiness(HlodCoverageCheck::Source(node))
                    .current_receipt()
                    .is_some();
            ready.then_some(HlodFrontier::Source)
        };
        if !wants_proxy && proxy_active && finer_frontier.is_none() {
            return HlodSelection {
                frontier: current_proxy(node, &mut readiness).unwrap_or(HlodFrontier::Source),
                prefetch: Some(finer),
            };
        }

        HlodSelection {
            frontier: finer_frontier.unwrap_or(HlodFrontier::Source),
            prefetch: if wants_proxy || meters >= band.prefetch_enter_meters {
                Some(HlodCoverage::Proxy)
            } else {
                finer_frontier.is_none().then_some(finer)
            },
        }
    }
}

/// Which representation the consumer last applied or should prefetch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HlodCoverage {
    Source,
    Children,
    Proxy,
}

/// One exact, complete choice covering the node's footprint for this profile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HlodFrontier {
    /// Use the owner's current ordinary fallback for the whole footprint.
    Source,
    /// Receipts for the entire child subtrees, in [`HlodNode::children`] order.
    Children([HlodCoverageReceipt; 4]),
    /// A coherent proxy covering the profile's source members for this node.
    Proxy(HlodRequest),
}

impl HlodFrontier {
    pub fn coverage(&self) -> HlodCoverage {
        match self {
            Self::Source => HlodCoverage::Source,
            Self::Children(_) => HlodCoverage::Children,
            Self::Proxy(_) => HlodCoverage::Proxy,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HlodSelection {
    pub frontier: HlodFrontier,
    /// Advisory demand for at most one adjacent frontier. Reconcile this with
    /// previous demand through the existing residency and upload budgets.
    pub prefetch: Option<HlodCoverage>,
}

/// Selection reads readiness at the current node or an immediate child.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HlodCoverageCheck {
    Proxy(HlodNode),
    /// A complete current child subtree, whether drawn by its proxy or finer coverage.
    Child(HlodNode),
    /// All source resources required to replace a leaf proxy.
    Source(HlodNode),
}

/// Coverage of one footprint, including the explicit absence of member geometry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HlodCoverageReceipt {
    /// All geometry, materials and GPU resources for this coverage are ready to draw.
    Complete(HlodRequest),
    /// The owner proved this footprint empty in the current generation.
    Empty(HlodRequest),
}

/// The owner supplies the current request and a complete receipt if available.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HlodCoverageReadiness {
    pub current: HlodRequest,
    pub receipt: Option<HlodCoverageReceipt>,
}

impl HlodCoverageReadiness {
    fn current_receipt(self) -> Option<HlodCoverageReceipt> {
        let receipt = self.receipt?;
        let (HlodCoverageReceipt::Complete(request) | HlodCoverageReceipt::Empty(request)) =
            receipt;
        (request == self.current).then_some(receipt)
    }
}

fn current_proxy(
    node: HlodNode,
    readiness: &mut impl FnMut(HlodCoverageCheck) -> HlodCoverageReadiness,
) -> Option<HlodFrontier> {
    match readiness(HlodCoverageCheck::Proxy(node)).current_receipt()? {
        HlodCoverageReceipt::Complete(request) => Some(HlodFrontier::Proxy(request)),
        HlodCoverageReceipt::Empty(_) => None,
    }
}

fn current_children(
    node: HlodNode,
    readiness: &mut impl FnMut(HlodCoverageCheck) -> HlodCoverageReadiness,
) -> Option<HlodFrontier> {
    let [first, second, third, fourth] = node.children()?;
    let mut child = |node| readiness(HlodCoverageCheck::Child(node)).current_receipt();
    Some(HlodFrontier::Children([
        child(first)?,
        child(second)?,
        child(third)?,
        child(fourth)?,
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use HlodCoverage::{Children, Proxy, Source};
    use HlodCoverageReceipt::{Complete, Empty};

    const CURRENT: HlodRequest = HlodRequest {
        source_generation: 8,
        sequence: 4,
    };
    const OLD_GENERATION: HlodRequest = HlodRequest {
        source_generation: 7,
        ..CURRENT
    };
    const OLD_REQUEST: HlodRequest = HlodRequest {
        sequence: 3,
        ..CURRENT
    };
    const READY_CHILDREN: HlodFrontier = HlodFrontier::Children([Complete(CURRENT); 4]);
    const READY_PROXY: HlodFrontier = HlodFrontier::Proxy(CURRENT);

    fn policy() -> HlodDistanceBands {
        HlodDistanceBands::new(
            [
                [250., 220., 235., 235.],
                [600., 550., 575., 575.],
                [1500., 1400., 1450., 1450.],
                [4000., 3800., 3900., 3900.],
            ]
            .map(|[enter, exit, before_enter, before_exit]| {
                HlodDistanceBand::new(enter, exit, before_enter, before_exit).unwrap()
            }),
        )
        .unwrap()
    }

    fn readiness(receipt: Option<HlodCoverageReceipt>) -> HlodCoverageReadiness {
        HlodCoverageReadiness {
            current: CURRENT,
            receipt,
        }
    }

    fn ready(_: HlodCoverageCheck) -> HlodCoverageReadiness {
        readiness(Some(Complete(CURRENT)))
    }

    fn root() -> HlodNode {
        HlodNode::new(HlodLevel::Cell1024, [-2, 3]).unwrap()
    }

    fn select(
        node: HlodNode,
        meters: f64,
        prior: HlodCoverage,
        readiness: impl FnMut(HlodCoverageCheck) -> HlodCoverageReadiness,
    ) -> HlodSelection {
        policy().select(
            node,
            HlodDistance::from_meters(meters).unwrap(),
            prior,
            readiness,
        )
    }

    #[test]
    fn authored_policy_decodes_all_levels_and_rejects_the_old_version() {
        let bytes = br#"{
            "version": 2,
            "cell_128": {"enter_meters": 250, "exit_meters": 220,
                         "prefetch_enter_meters": 235, "prefetch_exit_meters": 235},
            "cell_256": {"enter_meters": 600, "exit_meters": 550,
                         "prefetch_enter_meters": 575, "prefetch_exit_meters": 575},
            "cell_512": {"enter_meters": 1500, "exit_meters": 1400,
                         "prefetch_enter_meters": 1450, "prefetch_exit_meters": 1450},
            "cell_1024": {"enter_meters": 4000, "exit_meters": 3800,
                          "prefetch_enter_meters": 3900, "prefetch_exit_meters": 3900}
        }"#;
        assert_eq!(HlodDistanceBands::from_bytes(bytes).unwrap(), policy());
        assert!(matches!(
            HlodDistanceBands::from_bytes(br#"{"version":1}"#),
            Err(WorldError::Version {
                found: 1,
                expected: 2,
                ..
            })
        ));
        for [enter, exit, before_enter, before_exit] in [
            [f64::NAN, 2., 3., 3.],
            [4., f64::INFINITY, 3., 3.],
            [4., -1., 3., 3.],
            [4., 4., 3., 5.],
            [4., 2., 5., 3.],
            [4., 2., 3., 1.],
        ] {
            assert!(HlodDistanceBand::new(enter, exit, before_enter, before_exit).is_err());
        }
        for meters in [-1., f64::NAN, f64::INFINITY] {
            assert!(HlodDistance::from_meters(meters).is_err());
        }
    }

    #[test]
    fn every_coarser_level_must_transition_at_least_as_far_as_the_finer_level() {
        let finer = HlodDistanceBand::new(700., 550., 600., 600.).unwrap();
        let nearer_enter = HlodDistanceBand::new(699., 551., 600., 600.).unwrap();
        let nearer_exit = HlodDistanceBand::new(710., 549., 600., 600.).unwrap();
        let root_band = policy().band(HlodLevel::Cell1024);
        for invalid in [nearer_enter, nearer_exit] {
            assert!(HlodDistanceBands::new([finer, finer, invalid, root_band]).is_err());
        }
        assert!(HlodDistanceBands::new([finer; 4]).is_ok());
    }

    #[test]
    fn measures_from_the_nearest_point_of_the_group_bounds() {
        let bounds = Bounds {
            min: [0.; 3],
            max: [256., 10., 256.],
        };
        for (point, expected) in [
            ([100., 5., 100.], 0.),
            ([-3., 5., 260.], 5.),
            ([0., 12., 0.], 2.),
        ] {
            assert_eq!(HlodDistance::to_bounds(point, bounds).unwrap().0, expected);
        }
        assert!(HlodDistance::to_bounds([f32::NAN, 0., 0.], bounds).is_err());
        assert!(
            HlodDistance::to_bounds(
                [0.; 3],
                Bounds {
                    min: [1.; 3],
                    max: [0.; 3]
                }
            )
            .is_err()
        );
    }

    #[test]
    fn every_level_applies_its_own_inclusive_enter_and_exit() {
        for (level, enter, exit) in [
            (HlodLevel::Cell128, 250., 220.),
            (HlodLevel::Cell256, 600., 550.),
            (HlodLevel::Cell512, 1500., 1400.),
            (HlodLevel::Cell1024, 4000., 3800.),
        ] {
            let node = HlodNode::new(level, [-1, 1]).unwrap();
            let finer = if level == HlodLevel::Cell128 {
                HlodFrontier::Source
            } else {
                READY_CHILDREN
            };
            assert_eq!(select(node, enter - 1., Source, ready).frontier, finer);
            assert_eq!(select(node, enter, Source, ready).frontier, READY_PROXY);
            assert_eq!(select(node, exit + 1., Proxy, ready).frontier, READY_PROXY);
            assert_eq!(select(node, exit, Proxy, ready).frontier, finer);
        }
    }

    #[test]
    fn holding_the_root_uses_one_proxy_check_even_when_detail_has_become_available() {
        let node = root();
        let mut visits = Vec::new();
        let mut held = |meters| {
            select(node, meters, Proxy, |check| {
                visits.push(check);
                assert_eq!(check, HlodCoverageCheck::Proxy(node));
                ready(check)
            })
        };
        assert_eq!(
            held(4500.),
            HlodSelection {
                frontier: READY_PROXY,
                prefetch: None
            }
        );
        assert_eq!(
            held(3901.),
            HlodSelection {
                frontier: READY_PROXY,
                prefetch: None
            }
        );
        assert_eq!(
            held(3900.),
            HlodSelection {
                frontier: READY_PROXY,
                prefetch: Some(Children)
            }
        );
        assert_eq!(visits, [HlodCoverageCheck::Proxy(node); 3]);

        // A second consumer's finer frontier remains selected in the same distance gap.
        assert_eq!(
            select(node, 3950., Children, |check| {
                assert!(matches!(check, HlodCoverageCheck::Child(_)));
                ready(check)
            }),
            HlodSelection {
                frontier: READY_CHILDREN,
                prefetch: Some(Proxy)
            }
        );
        assert_eq!(
            select(node, 3950., Proxy, |check| {
                assert_eq!(check, HlodCoverageCheck::Proxy(node));
                ready(check)
            })
            .frontier,
            READY_PROXY
        );
    }

    #[test]
    fn pending_or_empty_proxy_does_not_replace_ready_children() {
        for pending in [
            None,
            Some(Complete(OLD_GENERATION)),
            Some(Complete(OLD_REQUEST)),
            Some(Empty(CURRENT)),
        ] {
            let selection = select(root(), 4000., Children, |check| match check {
                HlodCoverageCheck::Proxy(_) => readiness(pending),
                HlodCoverageCheck::Child(_) => ready(check),
                HlodCoverageCheck::Source(_) => unreachable!(),
            });
            assert_eq!(
                selection,
                HlodSelection {
                    frontier: READY_CHILDREN,
                    prefetch: Some(Proxy)
                }
            );
        }
        assert_eq!(select(root(), 3900., Children, ready).prefetch, Some(Proxy));
        assert_eq!(
            select(root(), 3899., Children, |check| {
                assert!(matches!(check, HlodCoverageCheck::Child(_)));
                ready(check)
            })
            .prefetch,
            None
        );
    }

    #[test]
    fn root_replacement_requires_every_aligned_child_including_current_empty_children() {
        let node = root();
        let children = node.children().unwrap();
        assert_eq!(
            children.map(HlodNode::xz),
            [[-4, 6], [-4, 7], [-3, 6], [-3, 7]]
        );
        // The first child draws its own finer frontier, so the owner stamps the
        // complete subtree together without waiting for a child-level proxy.
        assert_eq!(
            select(children[0], 1400., Proxy, |check| {
                assert!(matches!(check, HlodCoverageCheck::Child(_)));
                ready(check)
            })
            .frontier,
            READY_CHILDREN
        );
        let subtree = HlodRequest {
            sequence: 5,
            ..CURRENT
        };
        let full = HlodFrontier::Children([
            Complete(subtree),
            Complete(CURRENT),
            Empty(CURRENT),
            Complete(CURRENT),
        ]);

        for (third, expected) in [
            (None, READY_PROXY),
            (Some(Empty(OLD_GENERATION)), READY_PROXY),
            (Some(Complete(OLD_REQUEST)), READY_PROXY),
            (Some(Empty(CURRENT)), full),
        ] {
            let mut visited = Vec::new();
            let result = select(node, 3800., Proxy, |check| match check {
                HlodCoverageCheck::Child(child) => {
                    visited.push(child);
                    if child == children[0] {
                        HlodCoverageReadiness {
                            current: subtree,
                            receipt: Some(Complete(subtree)),
                        }
                    } else if child == children[2] {
                        readiness(third)
                    } else {
                        ready(check)
                    }
                }
                HlodCoverageCheck::Proxy(parent) => {
                    assert_eq!(parent, node);
                    assert_eq!(expected, READY_PROXY);
                    ready(check)
                }
                HlodCoverageCheck::Source(_) => unreachable!(),
            });
            let count = if expected == full { 4 } else { 3 };
            assert_eq!(visited, children[..count]);
            assert_eq!(
                result,
                HlodSelection {
                    frontier: expected,
                    prefetch: (expected == READY_PROXY).then_some(Children),
                }
            );
        }
    }

    #[test]
    fn stale_parent_withdraws_to_a_current_frontier_or_ordinary_source() {
        for (child, expected) in [
            (Some(Complete(CURRENT)), READY_CHILDREN),
            (None, HlodFrontier::Source),
        ] {
            let result = select(root(), 4100., Proxy, |check| match check {
                HlodCoverageCheck::Proxy(_) => readiness(Some(Complete(OLD_GENERATION))),
                HlodCoverageCheck::Child(_) => readiness(child),
                HlodCoverageCheck::Source(_) => unreachable!(),
            });
            assert_eq!(
                result,
                HlodSelection {
                    frontier: expected,
                    prefetch: Some(Proxy)
                }
            );
        }
        let fallback = select(root(), 3800., Proxy, |_| {
            readiness(Some(Complete(OLD_GENERATION)))
        });
        assert_eq!(
            fallback,
            HlodSelection {
                frontier: HlodFrontier::Source,
                prefetch: Some(Children)
            }
        );
        assert_eq!(
            select(root(), 3800., fallback.frontier.coverage(), |check| {
                assert!(matches!(check, HlodCoverageCheck::Child(_)));
                readiness(None)
            }),
            fallback
        );
        assert_eq!(
            select(root(), 3800., Source, ready).frontier,
            READY_CHILDREN
        );
    }

    #[test]
    fn leaf_waits_for_complete_source_at_exit() {
        let leaf = HlodNode::new(HlodLevel::Cell128, [-1, 0]).unwrap();
        let visit = |check| match check {
            HlodCoverageCheck::Proxy(node) if node == leaf => ready(check),
            HlodCoverageCheck::Source(node) if node == leaf => readiness(None),
            other => panic!("unexpected leaf readiness check {other:?}"),
        };
        assert_eq!(select(leaf, 250., Source, visit).frontier, READY_PROXY);
        assert_eq!(select(leaf, 235., Proxy, visit).prefetch, Some(Source));
        assert_eq!(
            select(leaf, 220., Proxy, visit),
            HlodSelection {
                frontier: READY_PROXY,
                prefetch: Some(Source)
            }
        );
        assert_eq!(
            select(leaf, 220., Proxy, |check| {
                assert_eq!(check, HlodCoverageCheck::Source(leaf));
                ready(check)
            }),
            HlodSelection {
                frontier: HlodFrontier::Source,
                prefetch: None
            }
        );
    }
}
