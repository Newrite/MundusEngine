use std::{
    any::TypeId,
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    time::Duration,
};

use bevy::{camera::visibility::VisibleEntities, ecs::system::SystemParam, prelude::*};
use bevy_wilderness::streamed::SurfaceMaterial;
use mundus_world::TerrainLod;

use crate::{render::Surface, terrain::TerrainStream};

pub(super) const PAGES: [[u32; 2]; 6] = [[0, 0], [1, 0], [2, 0], [0, 1], [1, 1], [2, 1]];
pub(super) const SHARED_EDGE: [[u32; 2]; 2] = [[1, 0], [1, 1]];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TerrainView {
    StartupReady,
    StartupReadback,
    Mixed,
    Fine,
    Downgrade,
}

impl TerrainView {
    pub(super) fn camera() -> Transform {
        Transform::from_xyz(4.8, 3.4, 10.8).looking_at(Vec3::new(5.55, 0.5, 4.8), Vec3::Y)
    }

    pub(super) fn radius(self) -> f32 {
        match self {
            Self::Mixed | Self::Downgrade => 4.0,
            Self::Fine => 12.0,
            Self::StartupReady | Self::StartupReadback => -1.0,
        }
    }

    fn wants_fine(self, coord: [u32; 2]) -> bool {
        match self {
            Self::StartupReady | Self::StartupReadback => false,
            Self::Mixed | Self::Downgrade => matches!(coord, [0, 1] | [1, 1]),
            Self::Fine => true,
        }
    }

    pub(super) fn screenshot(self, observed: Observation) -> Option<&'static str> {
        let fine = observed.fine_count();
        match (self, observed.held, fine) {
            (Self::Mixed, 0, _) => Some("20-terrain-mixed"),
            (Self::Mixed, _, 0) => Some("20-terrain-coarse-held"),
            (Self::Mixed, _, _) => Some("20-terrain-mixed-held"),
            (Self::Fine, 0, _) => Some("21-terrain-fine"),
            (Self::Fine, _, 0) => Some("21-terrain-coarse-held"),
            (Self::Fine, _, _) => Some("21-terrain-mixed-held"),
            (Self::StartupReadback, _, _) => Some("00-terrain-startup-coarse"),
            (Self::StartupReady | Self::Downgrade, _, _) => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Binding {
    lod: TerrainLod,
    material: AssetId<SurfaceMaterial>,
}

#[derive(Clone, Copy)]
pub(super) struct Observation {
    pages: [Binding; PAGES.len()],
    held: usize,
    grass: crate::grass::PageStats,
}

impl Observation {
    fn fine_count(self) -> usize {
        self.pages
            .iter()
            .filter(|page| page.lod == TerrainLod::Fine)
            .count()
    }
}

#[derive(SystemParam)]
pub(crate) struct Terrain<'w, 's> {
    stream: Option<ResMut<'w, TerrainStream>>,
    surface: Option<Res<'w, Surface>>,
    materials: Query<'w, 's, &'static MeshMaterial3d<SurfaceMaterial>>,
    visibility: Query<'w, 's, &'static VisibleEntities>,
}

impl Terrain<'_, '_> {
    pub(super) fn settled(&self) -> bool {
        self.stream.as_deref().is_some_and(TerrainStream::settled)
    }

    pub(super) fn set_view(&mut self, view: Option<TerrainView>) -> Result<(), String> {
        let stream = self
            .stream
            .as_deref_mut()
            .ok_or("missing terrain streaming resource")?;
        stream.radius_override = view.map(TerrainView::radius);
        Ok(())
    }

    pub(super) fn observe(
        &self,
        space: &str,
        view: TerrainView,
    ) -> Result<Option<Observation>, String> {
        let stream = self
            .stream
            .as_deref()
            .ok_or("missing terrain streaming resource")?;
        let (coarse, fine) = stream.counts(space);
        let startup = matches!(
            view,
            TerrainView::StartupReady | TerrainView::StartupReadback
        );
        if coarse != PAGES.len() || (startup && fine != 0) {
            return Err(format!(
                "{view:?}: expected {} pinned coarse pages, got {coarse} coarse and {fine} fine",
                PAGES.len()
            ));
        }
        let visible = if view == TerrainView::StartupReady {
            None
        } else {
            if !stream.settled() {
                return Ok(None);
            }
            let camera = self
                .surface
                .as_deref()
                .ok_or("missing camera surface")?
                .main_camera;
            Some(
                self.visibility
                    .get(camera)
                    .map_err(|error| error.to_string())?,
            )
        };

        let mut pages = [None; PAGES.len()];
        let mut held = 0;
        for (index, coord) in PAGES.into_iter().enumerate() {
            let Some(lod) = stream.level(space, coord) else {
                return Ok(None);
            };
            match (view.wants_fine(coord), lod) {
                (true, TerrainLod::Coarse) if stream.held_page(space, coord) => held += 1,
                (false, TerrainLod::Coarse) | (true, TerrainLod::Fine) => {}
                _ => return Ok(None),
            }
            let Some((entity, material)) = stream.binding(space, coord) else {
                return Ok(None);
            };
            if !self
                .materials
                .get(entity)
                .is_ok_and(|bound| bound.id() == material)
            {
                return Err(format!(
                    "{view:?}: wrong terrain material binding for page {coord:?}"
                ));
            }
            if SHARED_EDGE.contains(&coord)
                && visible.is_some_and(|items| !items.get(TypeId::of::<Mesh3d>()).contains(&entity))
            {
                return Ok(None);
            }
            pages[index] = Some(Binding { lod, material });
        }
        let grass = stream.grass(space);
        if (fine == 0 && grass != default())
            || (fine != 0
                && (grass.fields == 0 || grass.map_bytes == 0 || grass.covered_texels == 0))
        {
            return Err(format!(
                "{view:?}: {fine} fine pages have grass counts {grass:?}"
            ));
        }
        Ok(Some(Observation {
            pages: pages.map(|page| page.expect("every page was observed")),
            held,
            grass,
        }))
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        if let Some(stream) = self.stream.as_deref_mut() {
            stream.flush()?;
        }
        Ok(())
    }
}

pub(super) struct TerrainProof {
    pub(super) started: bool,
    trace: BufWriter<File>,
    mixed: Option<Observation>,
}

impl TerrainProof {
    pub(super) fn new(directory: &Path) -> io::Result<Self> {
        let mut trace = BufWriter::new(File::create(directory.join("terrain-route.csv"))?);
        writeln!(
            trace,
            "elapsed_ms,view,coarse,fine,held,grass_fields,grass_map_bytes,grass_covered_texels,0-0,1-0,2-0,0-1,1-1,2-1"
        )?;
        Ok(Self {
            started: false,
            trace,
            mixed: None,
        })
    }

    pub(super) fn record(
        &mut self,
        view: TerrainView,
        observed: Observation,
        elapsed: Duration,
    ) -> Result<(), String> {
        match view {
            TerrainView::StartupReady => self.started = true,
            TerrainView::StartupReadback => {}
            TerrainView::Mixed => self.mixed = Some(observed),
            TerrainView::Fine | TerrainView::Downgrade => {
                let mixed = self.mixed.ok_or("missing mixed terrain observation")?;
                if mixed.held == 0 && observed.held == 0 {
                    for (index, (before, after)) in
                        mixed.pages.iter().zip(observed.pages).enumerate()
                    {
                        if (before.lod == after.lod) != (before.material == after.material) {
                            return Err(format!(
                                "{view:?}: wrong mesh swap on terrain page {:?}",
                                PAGES[index]
                            ));
                        }
                    }
                }
            }
        }
        let fine = observed.fine_count();
        let grass = observed.grass;
        let mut line = format!(
            "{:.3},{view:?},{},{fine},{},{},{},{}",
            elapsed.as_secs_f64() * 1000.,
            PAGES.len() - fine,
            observed.held,
            grass.fields,
            grass.map_bytes,
            grass.covered_texels,
        );
        for page in observed.pages {
            line.push_str(match page.lod {
                TerrainLod::Coarse => ",coarse",
                TerrainLod::Fine => ",fine",
            });
        }
        writeln!(self.trace, "{line}").map_err(|error| error.to_string())
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        self.trace.flush()
    }
}
