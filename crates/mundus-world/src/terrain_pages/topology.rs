use super::{TerrainLayout, TerrainLod, VERTEX_BYTES};

const COARSE_STRIDE: u32 = 4;
const PAGE_SAMPLES: usize = (TerrainLayout::PAGE_CELLS + 1) as usize;

pub(super) struct Topology {
    cells: [u32; 2],
    interior: Option<Grid>,
}

#[derive(Clone, Copy)]
struct Grid {
    start: [u32; 2],
    step: [u32; 2],
    cells: [u32; 2],
}

impl Topology {
    pub(super) fn new(cells: [u32; 2], lod: TerrainLod) -> Self {
        let interior = (lod == TerrainLod::Coarse
            && cells.into_iter().all(|count| count > COARSE_STRIDE))
        .then(|| {
            let [[x, step_x, width], [z, step_z, depth]] = cells.map(interior_axis);
            Grid {
                start: [x, z],
                step: [step_x, step_z],
                cells: [width, depth],
            }
        });
        Self { cells, interior }
    }

    pub(super) fn vertex_count(&self) -> usize {
        let [width, depth] = self.cells;
        match self.interior {
            Some(grid) => (2 * (width + depth) + grid.vertex_count()) as usize,
            None => ((width + 1) * (depth + 1)) as usize,
        }
    }

    pub(super) fn byte_len(&self) -> usize {
        self.vertex_count() * VERTEX_BYTES
    }

    pub(super) fn samples(&self) -> impl Iterator<Item = [u32; 2]> + '_ {
        let [width, depth] = self.cells;
        (0..=depth).flat_map(move |z| {
            (0..=width).filter_map(move |x| {
                (x == 0
                    || z == 0
                    || x == width
                    || z == depth
                    || self.interior.is_none_or(|grid| grid.contains([x, z])))
                .then_some([x, z])
            })
        })
    }

    pub(super) fn indices(&self) -> Vec<u32> {
        let [width, depth] = self.cells;
        let perimeter = (2 * (width + depth)) as usize;
        // A triangulated disc with V vertices and B boundary edges has 2V - B - 2 faces.
        let mut indices = Vec::with_capacity(3 * (2 * self.vertex_count() - perimeter - 2));
        let outer = Grid {
            start: [0; 2],
            step: [1; 2],
            cells: self.cells,
        };
        if let Some(inner) = self.interior {
            let mut lookup = [[u32::MAX; PAGE_SAMPLES]; PAGE_SAMPLES];
            for (index, [x, z]) in self.samples().enumerate() {
                lookup[z as usize][x as usize] = index as u32;
            }
            let index = |[x, z]: [u32; 2]| {
                let index = lookup[z as usize][x as usize];
                debug_assert_ne!(index, u32::MAX);
                index
            };
            inner.append_indices(&mut indices, index);
            let outer_corners = outer.corners();
            let inner_corners = inner.corners();
            // Joining corresponding corners divides the ring into four convex strips.
            for (side, axis) in [1, 0, 1, 0].into_iter().enumerate() {
                let next = (side + 1) % 4;
                let outer_edge = [outer_corners[side], outer_corners[next]];
                let inner_edge = [inner_corners[side], inner_corners[next]];
                stitch_strip(
                    &mut indices,
                    outer_edge,
                    inner_edge,
                    axis,
                    inner.step[axis],
                    index,
                );
            }
        } else {
            outer.append_indices(&mut indices, |[x, z]| z * (width + 1) + x);
        }
        indices
    }
}

fn interior_axis(cells: u32) -> [u32; 3] {
    if cells > 2 * COARSE_STRIDE {
        // Regular interior lattice at multiples of the coarse stride.
        [
            COARSE_STRIDE,
            COARSE_STRIDE,
            (cells - 1) / COARSE_STRIDE - 1,
        ]
    } else {
        // A partial page needs two distinct interior samples to enclose a strip on each side.
        [1, (cells - 2).min(COARSE_STRIDE), 1]
    }
}

impl Grid {
    fn vertex_count(self) -> u32 {
        (self.cells[0] + 1) * (self.cells[1] + 1)
    }

    fn end(self) -> [u32; 2] {
        std::array::from_fn(|axis| self.start[axis] + self.cells[axis] * self.step[axis])
    }

    fn contains(self, coordinate: [u32; 2]) -> bool {
        let end = self.end();
        (0..2).all(|axis| {
            (self.start[axis]..=end[axis]).contains(&coordinate[axis])
                && (coordinate[axis] - self.start[axis]).is_multiple_of(self.step[axis])
        })
    }

    fn corners(self) -> [[u32; 2]; 4] {
        let [x, z] = self.start;
        let [end_x, end_z] = self.end();
        [[x, z], [x, end_z], [end_x, end_z], [end_x, z]]
    }

    fn append_indices(self, indices: &mut Vec<u32>, index: impl Fn([u32; 2]) -> u32) {
        let [step_x, step_z] = self.step;
        for row in 0..self.cells[1] {
            let z = self.start[1] + row * step_z;
            for column in 0..self.cells[0] {
                let x = self.start[0] + column * step_x;
                let [north_west, south_west, north_east, south_east] = [
                    [x, z],
                    [x, z + step_z],
                    [x + step_x, z],
                    [x + step_x, z + step_z],
                ]
                .map(&index);
                indices.extend([
                    north_west, south_west, north_east, north_east, south_west, south_east,
                ]);
            }
        }
    }
}

fn stitch_strip(
    indices: &mut Vec<u32>,
    [outer_start, outer_end]: [[u32; 2]; 2],
    [inner_start, inner_end]: [[u32; 2]; 2],
    axis: usize,
    inner_step: u32,
    index: impl Fn([u32; 2]) -> u32,
) {
    let direction = (outer_end[axis] as i32 - outer_start[axis] as i32).signum();
    let distance = |coordinate: [u32; 2]| direction * coordinate[axis] as i32;
    let edge = |start, end, step: u32| {
        let length = (distance(end) - distance(start)) as u32;
        (1..=length / step).map(move |offset| {
            let mut coordinate = start;
            coordinate[axis] = (start[axis] as i32 + direction * (offset * step) as i32) as u32;
            coordinate
        })
    };
    let mut outer = edge(outer_start, outer_end, 1).peekable();
    let mut inner = edge(inner_start, inner_end, inner_step).peekable();
    let mut outside = index(outer_start);
    let mut inside = index(inner_start);
    // Advance one edge at a time, maintaining an increasing chord through the strip.
    while outer.peek().is_some() || inner.peek().is_some() {
        if outer.peek().is_some_and(|&sample| {
            inner
                .peek()
                .is_none_or(|&next| distance(sample) <= distance(next))
        }) {
            let next = index(outer.next().expect("outer edge has another sample"));
            indices.extend([outside, next, inside]);
            outside = next;
        } else {
            let next = index(inner.next().expect("inner edge has another sample"));
            indices.extend([outside, next, inside]);
            inside = next;
        }
    }
}
