//! Immutable snapshots of installed package asset directories.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use mundus_vfs::{Mount, PublishStats, Vfs, publish_private_mirror};

use crate::records::installation::GameRoot;

pub(crate) fn open(root: &GameRoot, path: &Path) -> io::Result<Mount> {
    let (mount, stats) = open_with_stats(root, path)?;
    if let Some(stats) = stats {
        eprintln!(
            "Installed loose assets {}: {} source bytes read, {} retained bytes verified, {} bytes written, {} entries reused, {} shards repaired",
            path.display(),
            stats.source_payload_bytes_read,
            stats.retained_payload_bytes_read,
            stats.written_bytes,
            stats.reused_entries,
            stats.restored_shards
        );
    }
    Ok(mount)
}

/// Open only the installed source. Receipt checks should read the named
/// inputs without refreshing the private runtime mirror of a loose mount.
pub(crate) fn open_source(root: &GameRoot, path: &Path) -> io::Result<Mount> {
    source_mount(&root.checked_path(path)?)
}

fn source_mount(path: &Path) -> io::Result<Mount> {
    for key in ["active.idx", "catalog.lock", "publish.lock"] {
        match fs::symlink_metadata(path.join(key)) {
            Ok(_) => return Mount::packed(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Mount::loose(path)
}

fn open_with_stats(root: &GameRoot, path: &Path) -> io::Result<(Mount, Option<PublishStats>)> {
    let path = root.checked_path(path)?;
    let source = source_mount(&path)?;
    if source.catalog_digest().is_some() {
        return Ok((source, None));
    }
    let cache = mirror_path(root, &path)?;
    let stats = publish_private_mirror(&Vfs::new(vec![source]), &cache)?;
    Ok((Mount::packed(&cache)?, Some(stats)))
}

fn mirror_path(root: &GameRoot, path: &Path) -> io::Result<PathBuf> {
    let relative = path.strip_prefix(root.path()).map_err(io::Error::other)?;
    let identity = blake3::derive_key(
        "mundus-cook/installed-loose-asset-mount/v1",
        relative.as_os_str().as_encoded_bytes(),
    );
    root.checked_path(
        &Path::new("Cache/LooseAssetMounts")
            .join(blake3::Hash::from_bytes(identity).to_hex().as_str()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loose_snapshot_reuses_the_pack_and_pins_previous_readers() {
        let directory = tempfile::tempdir().unwrap();
        let root = GameRoot::resolve(Some(directory.path())).unwrap();
        let source = root.path().join("Data/Props/Assets");
        fs::create_dir_all(&source).unwrap();
        let path = source.join("props/model.glb");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"ABC").unwrap();

        let (first, stats) = open_with_stats(&root, &source).unwrap();
        let stats = stats.unwrap();
        assert_eq!(stats.written_bytes, 3);
        assert_eq!(stats.source_payload_bytes_read, 3);
        let (warm, stats) = open_with_stats(&root, &source).unwrap();
        let stats = stats.unwrap();
        assert_eq!(stats.reused_entries, 1);
        assert_eq!(stats.written_bytes, 0);
        assert_eq!(stats.source_payload_bytes_read, 3);
        assert_eq!(stats.retained_payload_bytes_read, 0);
        assert_eq!(warm.catalog_digest(), first.catalog_digest());

        fs::write(path, b"XYZ").unwrap();
        let next = open(&root, &source).unwrap();
        assert_ne!(next.catalog_digest(), first.catalog_digest());
        assert_eq!(
            Vfs::new(vec![first]).read("props/model.glb").unwrap(),
            b"ABC"
        );
        assert_eq!(
            Vfs::new(vec![next]).read("props/model.glb").unwrap(),
            b"XYZ"
        );
    }

    #[test]
    fn loose_snapshot_repairs_a_damaged_private_shard() {
        let directory = tempfile::tempdir().unwrap();
        let root = GameRoot::resolve(Some(directory.path())).unwrap();
        let source = root.path().join("Data/Props/Assets");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("item"), b"verified source").unwrap();
        let first = open(&root, &source).unwrap();
        let shard = fs::read_dir(mirror_path(&root, &source).unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "raw"))
            .unwrap();
        let mut bytes = fs::read(&shard).unwrap();
        bytes[0] ^= 0xFF;
        fs::write(&shard, bytes).unwrap();
        let altered = fs::File::options().write(true).open(shard).unwrap();
        altered.set_modified(std::time::UNIX_EPOCH).unwrap();
        drop(altered);

        let (repaired, stats) = open_with_stats(&root, &source).unwrap();
        assert_eq!(stats.unwrap().restored_shards, 1);
        assert_eq!(repaired.catalog_digest(), first.catalog_digest());
        assert_eq!(
            Vfs::new(vec![repaired]).read("item").unwrap(),
            b"verified source"
        );
    }
}
