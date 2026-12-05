use std::collections::{BTreeMap, BTreeSet};

use crate::{TerrainEdit, TerrainSample, TerrainSampleChange};

/// Channel values authored by the writable layer. Omitted coordinates inherit
/// the corresponding channel from the next lower layer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TerrainOverrides {
    pub heights: BTreeMap<[u32; 2], f32>,
    pub paint: BTreeMap<[u32; 2], u16>,
}

impl TerrainOverrides {
    pub fn is_empty(&self) -> bool {
        self.heights.is_empty() && self.paint.is_empty()
    }

    pub(super) fn coordinates(&self) -> BTreeSet<[u32; 2]> {
        self.heights
            .keys()
            .chain(self.paint.keys())
            .copied()
            .collect()
    }

    pub(super) fn at(&self, coordinate: [u32; 2]) -> Channels {
        Channels {
            height: self.heights.get(&coordinate).copied(),
            paint: self.paint.get(&coordinate).copied(),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Channels {
    pub height: Option<f32>,
    pub paint: Option<u16>,
}

impl Channels {
    pub fn apply(self, lower: TerrainSample) -> TerrainSample {
        TerrainSample {
            height: self.height.unwrap_or(lower.height),
            material: self.paint.unwrap_or(lower.material),
        }
    }
}

struct Channel<T> {
    lower: T,
    local: Option<T>,
    history: usize,
}

impl<T: Copy> Channel<T> {
    fn new(lower: T, local: Option<T>) -> Self {
        Self {
            lower,
            local,
            history: 0,
        }
    }

    fn retain_history(&mut self) -> Option<T> {
        self.history += 1;
        self.local
    }

    fn release_history(&mut self) -> bool {
        self.history -= 1;
        self.history == 0 && self.local.is_none()
    }

    fn apply(&mut self, local: Option<T>) -> T {
        self.local = local;
        local.unwrap_or(self.lower)
    }
}

#[derive(Default)]
pub(super) struct Journal {
    height: BTreeMap<[u32; 2], Channel<f32>>,
    paint: BTreeMap<[u32; 2], Channel<u16>>,
}

impl Journal {
    pub fn is_empty(&self) -> bool {
        self.height.is_empty() && self.paint.is_empty()
    }

    pub fn has_effective_changes(&self) -> bool {
        self.height.values().any(|entry| {
            entry
                .local
                .is_some_and(|local| local.to_bits() != entry.lower.to_bits())
        }) || self
            .paint
            .values()
            .any(|entry| entry.local.is_some_and(|local| local != entry.lower))
    }

    pub fn inherited(&mut self, coordinate: [u32; 2], lower: TerrainSample, local: Channels) {
        if local.height.is_some() {
            self.height
                .insert(coordinate, Channel::new(lower.height, local.height));
        }
        if local.paint.is_some() {
            self.paint
                .insert(coordinate, Channel::new(lower.material, local.paint));
        }
    }

    pub fn local_values(&self) -> TerrainOverrides {
        TerrainOverrides {
            heights: local_values(&self.height),
            paint: local_values(&self.paint),
        }
    }

    pub fn stroke(&mut self, edit: TerrainEdit, samples: Vec<TerrainSampleChange>) -> Stroke {
        let channel = match edit {
            TerrainEdit::Height { .. } | TerrainEdit::Smooth { .. } => StrokeChannel::Height,
            TerrainEdit::Paint { .. } => StrokeChannel::Paint,
        };
        let samples = samples
            .into_iter()
            .map(|sample| {
                let local = match channel {
                    StrokeChannel::Height => Previous::Height(
                        self.height
                            .entry(sample.coordinate)
                            .or_insert_with(|| Channel::new(sample.before.height, None))
                            .retain_history(),
                    ),
                    StrokeChannel::Paint => Previous::Paint(
                        self.paint
                            .entry(sample.coordinate)
                            .or_insert_with(|| Channel::new(sample.before.material, None))
                            .retain_history(),
                    ),
                };
                StrokeSample {
                    effective: sample,
                    local,
                }
            })
            .collect();
        Stroke { samples }
    }

    pub fn discard(&mut self, stroke: Stroke) {
        for sample in stroke.samples {
            let coordinate = sample.effective.coordinate;
            match sample.local {
                Previous::Height(_) => release_history(&mut self.height, coordinate),
                Previous::Paint(_) => release_history(&mut self.paint, coordinate),
            }
        }
    }

    pub fn apply(
        &mut self,
        stroke: &Stroke,
        forward: bool,
    ) -> impl Iterator<Item = TerrainSampleChange> {
        stroke.samples.iter().map(move |sample| {
            let mut effective = sample.effective;
            let coordinate = effective.coordinate;
            if !forward {
                std::mem::swap(&mut effective.before, &mut effective.after);
            }
            match sample.local {
                Previous::Height(before) => {
                    let local = if forward {
                        Some(effective.after.height)
                    } else {
                        before
                    };
                    effective.after.height = self
                        .height
                        .get_mut(&coordinate)
                        .expect("height history")
                        .apply(local);
                }
                Previous::Paint(before) => {
                    let local = if forward {
                        Some(effective.after.material)
                    } else {
                        before
                    };
                    effective.after.material = self
                        .paint
                        .get_mut(&coordinate)
                        .expect("paint history")
                        .apply(local);
                }
            }
            effective
        })
    }
}

fn local_values<T: Copy>(channels: &BTreeMap<[u32; 2], Channel<T>>) -> BTreeMap<[u32; 2], T> {
    channels
        .iter()
        .filter_map(|(&coordinate, entry)| Some((coordinate, entry.local?)))
        .collect()
}

fn release_history<T: Copy>(channels: &mut BTreeMap<[u32; 2], Channel<T>>, coordinate: [u32; 2]) {
    if channels
        .get_mut(&coordinate)
        .expect("terrain history")
        .release_history()
    {
        channels.remove(&coordinate);
    }
}

enum StrokeChannel {
    Height,
    Paint,
}

enum Previous {
    Height(Option<f32>),
    Paint(Option<u16>),
}

struct StrokeSample {
    effective: TerrainSampleChange,
    local: Previous,
}

pub(super) struct Stroke {
    samples: Vec<StrokeSample>,
}
