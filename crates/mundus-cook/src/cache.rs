use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::PathBuf;

use mundus_world::{CookProduct, WORLD_FORMAT_VERSION, WorldError};

#[derive(Default)]
pub struct ProductStats {
    pub built: usize,
    pub reused: usize,
}

pub struct ProductCache {
    directory: PathBuf,
    seed: Option<PathBuf>,
    pub scenes: ProductStats,
    pub terrain_pages: ProductStats,
    pub terrain_tiles: ProductStats,
    pub vegetation_lods: ProductStats,
}

impl ProductCache {
    pub fn open(directory: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&directory)?;
        Ok(Self {
            directory,
            seed: None,
            scenes: ProductStats::default(),
            terrain_pages: ProductStats::default(),
            terrain_tiles: ProductStats::default(),
            vegetation_lods: ProductStats::default(),
        })
    }

    /// Read matching verified entries from an existing cook without writing there.
    pub fn with_seed(mut self, source: PathBuf) -> Self {
        self.seed = Some(source);
        self
    }

    pub fn product(
        &mut self,
        product: CookProduct,
        key: [u8; 32],
        build: &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
    ) -> Result<Vec<u8>, WorldError> {
        let (stats, expected_len) = match product {
            CookProduct::Scene => (&mut self.scenes, None),
            CookProduct::TerrainPage { byte_len } => (&mut self.terrain_pages, Some(byte_len)),
            CookProduct::TerrainTile { byte_len } => (&mut self.terrain_tiles, Some(byte_len)),
        };
        Self::read_or_build(&self.directory, None, stats, key, expected_len, build)
    }

    pub(crate) fn vegetation_lod(
        &mut self,
        key: [u8; 32],
        build: &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
    ) -> Result<Vec<u8>, WorldError> {
        Self::read_or_build(
            &self.directory,
            self.seed.as_deref(),
            &mut self.vegetation_lods,
            key,
            None,
            build,
        )
    }

    fn read_or_build(
        directory: &std::path::Path,
        seed: Option<&std::path::Path>,
        stats: &mut ProductStats,
        key: [u8; 32],
        expected_len: Option<u64>,
        build: &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
    ) -> Result<Vec<u8>, WorldError> {
        let hash = blake3::Hasher::new()
            .update(b"mundus-cook:world-product\0")
            .update(&WORLD_FORMAT_VERSION.to_le_bytes())
            .update(&key)
            .finalize();
        let key = hash.as_bytes();
        let path = directory.join(hash.to_hex().as_str());
        let with_path = |source| WorldError::Io {
            key: path.display().to_string(),
            source,
        };
        if let Some(bytes) =
            read_product(File::open(&path), key, expected_len).map_err(with_path)?
        {
            stats.reused += 1;
            return Ok(bytes);
        }
        if let Some(seed) = seed {
            let seed_path = seed.join(path.file_name().expect("product hash filename"));
            if let Some(bytes) =
                read_product(File::open(&seed_path), key, expected_len).map_err(|source| {
                    WorldError::Io {
                        key: seed_path.display().to_string(),
                        source,
                    }
                })?
            {
                stats.reused += 1;
                return Ok(bytes);
            }
        }

        let bytes = build()?;
        let mut temp = tempfile::NamedTempFile::new_in(directory).map_err(with_path)?;
        temp.write_all(checksum(key, &bytes).as_bytes())
            .and_then(|()| temp.write_all(&bytes))
            .map_err(with_path)?;
        temp.as_file().sync_all().map_err(with_path)?;
        temp.persist(&path)
            .map_err(|error| with_path(error.error))?;
        stats.built += 1;
        Ok(bytes)
    }
}

fn read_product(
    file: io::Result<File>,
    key: &[u8; 32],
    expected_len: Option<u64>,
) -> io::Result<Option<Vec<u8>>> {
    let mut file = match file {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut stored = [0; 32];
    match file.read_exact(&mut stored) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut bytes = Vec::new();
    if let Some(len) = expected_len {
        if file.take(len + 1).read_to_end(&mut bytes)? as u64 != len {
            return Ok(None);
        }
    } else {
        file.read_to_end(&mut bytes)?;
    }
    Ok((checksum(key, &bytes).as_bytes() == &stored).then_some(bytes))
}

fn checksum(key: &[u8; 32], bytes: &[u8]) -> blake3::Hash {
    blake3::Hasher::new().update(key).update(bytes).finalize()
}
