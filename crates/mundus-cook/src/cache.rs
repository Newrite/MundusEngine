use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::PathBuf;

use mundus_world::WorldError;

pub struct SceneCache {
    directory: PathBuf,
    pub built: usize,
    pub reused: usize,
}

impl SceneCache {
    pub fn open(directory: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&directory)?;
        Ok(Self {
            directory,
            built: 0,
            reused: 0,
        })
    }

    pub fn product(
        &mut self,
        key: [u8; 32],
        build: &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
    ) -> Result<Vec<u8>, WorldError> {
        let hash = blake3::Hash::from_bytes(key);
        let path = self.directory.join(hash.to_hex().as_str());
        let with_path = |source| WorldError::Io {
            key: path.display().to_string(),
            source,
        };
        if let Some(bytes) = read_product(File::open(&path), &key).map_err(with_path)? {
            self.reused += 1;
            return Ok(bytes);
        }

        let bytes = build()?;
        let mut temp = tempfile::NamedTempFile::new_in(&self.directory).map_err(with_path)?;
        temp.write_all(checksum(&key, &bytes).as_bytes())
            .and_then(|()| temp.write_all(&bytes))
            .map_err(with_path)?;
        temp.as_file().sync_all().map_err(with_path)?;
        temp.persist(&path)
            .map_err(|error| with_path(error.error))?;
        self.built += 1;
        Ok(bytes)
    }
}

fn read_product(file: io::Result<File>, key: &[u8; 32]) -> io::Result<Option<Vec<u8>>> {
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
    file.read_to_end(&mut bytes)?;
    Ok((checksum(key, &bytes).as_bytes() == &stored).then_some(bytes))
}

fn checksum(key: &[u8; 32], bytes: &[u8]) -> blake3::Hash {
    blake3::Hasher::new().update(key).update(bytes).finalize()
}
