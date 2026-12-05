use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::PathBuf;

use mundus_world::{
    CookProduct, WORLD_FORMAT_VERSION, WorldError, WorldProductBuild, WorldProductCache,
};

#[derive(Default)]
pub struct ProductStats {
    pub built: usize,
    pub reused: usize,
    pub payload_bytes_written: u64,
    pub checksum_bytes_written: u64,
}

pub struct ProductCache {
    directory: PathBuf,
    seed: Option<PathBuf>,
    pub scenes: ProductStats,
    pub terrain_pages: ProductStats,
    pub terrain_tiles: ProductStats,
    pub terrain_geometry: ProductStats,
    pub terrain_paint: ProductStats,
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
            terrain_geometry: ProductStats::default(),
            terrain_paint: ProductStats::default(),
            vegetation_lods: ProductStats::default(),
        })
    }

    /// Read matching verified entries from an existing cook without writing there.
    pub fn with_seed(mut self, source: PathBuf) -> Self {
        self.seed = Some(source);
        self
    }

    fn stats(&mut self, product: CookProduct) -> &mut ProductStats {
        match product {
            CookProduct::Scene => &mut self.scenes,
            CookProduct::TerrainPage { .. } => &mut self.terrain_pages,
            CookProduct::TerrainTile { .. } => &mut self.terrain_tiles,
            CookProduct::TerrainGeometry { .. } => &mut self.terrain_geometry,
            CookProduct::TerrainPaint { .. } => &mut self.terrain_paint,
        }
    }

    pub(crate) fn vegetation_lod(
        &mut self,
        key: [u8; 32],
        build: &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
    ) -> Result<Vec<u8>, WorldError> {
        let entry = CacheEntry::new(&self.directory, key, None);
        if let Some(bytes) = entry.read(self.seed.as_deref())? {
            self.vegetation_lods.reused += 1;
            return Ok(bytes);
        }
        let bytes = build()?;
        entry.store(&bytes, &mut self.vegetation_lods)?;
        Ok(bytes)
    }
}

impl WorldProductCache for ProductCache {
    fn product(
        &mut self,
        product: CookProduct,
        key: [u8; 32],
        build: &mut WorldProductBuild<'_>,
    ) -> Result<Vec<u8>, WorldError> {
        let expected_len = match product {
            CookProduct::Scene => None,
            CookProduct::TerrainPage { byte_len }
            | CookProduct::TerrainTile { byte_len }
            | CookProduct::TerrainGeometry { byte_len }
            | CookProduct::TerrainPaint { byte_len } => Some(byte_len),
        };
        let entry = CacheEntry::new(&self.directory, key, expected_len);
        if let Some(bytes) = entry.read(None)? {
            self.stats(product).reused += 1;
            return Ok(bytes);
        }
        let bytes = build(self)?;
        entry.store(&bytes, self.stats(product))?;
        Ok(bytes)
    }
}

struct CacheEntry {
    path: PathBuf,
    hash: blake3::Hash,
    expected_len: Option<u64>,
}

impl CacheEntry {
    fn new(directory: &std::path::Path, key: [u8; 32], expected_len: Option<u64>) -> Self {
        let hash = blake3::Hasher::new()
            .update(b"mundus-cook:world-product\0")
            .update(&WORLD_FORMAT_VERSION.to_le_bytes())
            .update(&key)
            .finalize();
        let path = directory.join(hash.to_hex().as_str());
        Self {
            path,
            hash,
            expected_len,
        }
    }

    fn io(&self, source: io::Error) -> WorldError {
        WorldError::Io {
            key: self.path.display().to_string(),
            source,
        }
    }

    fn read(&self, seed: Option<&std::path::Path>) -> Result<Option<Vec<u8>>, WorldError> {
        let key = self.hash.as_bytes();
        if let Some(bytes) = read_product(File::open(&self.path), key, self.expected_len)
            .map_err(|error| self.io(error))?
        {
            return Ok(Some(bytes));
        }
        if let Some(seed) = seed {
            let path = seed.join(self.path.file_name().expect("product hash filename"));
            return read_product(File::open(&path), key, self.expected_len).map_err(|source| {
                WorldError::Io {
                    key: path.display().to_string(),
                    source,
                }
            });
        }
        Ok(None)
    }

    fn store(&self, bytes: &[u8], stats: &mut ProductStats) -> Result<(), WorldError> {
        if self
            .expected_len
            .is_some_and(|expected| bytes.len() as u64 != expected)
        {
            return Err(self.io(io::Error::new(
                io::ErrorKind::InvalidData,
                "product has the wrong byte length",
            )));
        }
        let checksum = checksum(self.hash.as_bytes(), bytes);
        let directory = self.path.parent().expect("product cache directory");
        let mut temp =
            tempfile::NamedTempFile::new_in(directory).map_err(|error| self.io(error))?;
        temp.write_all(checksum.as_bytes())
            .and_then(|()| temp.write_all(bytes))
            .map_err(|error| self.io(error))?;
        temp.as_file().sync_all().map_err(|error| self.io(error))?;
        temp.persist(&self.path)
            .map_err(|error| self.io(error.error))?;
        stats.built += 1;
        stats.payload_bytes_written += bytes.len() as u64;
        stats.checksum_bytes_written += checksum.as_bytes().len() as u64;
        Ok(())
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
