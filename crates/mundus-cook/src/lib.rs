//! Native cook entry points shared by command-line and application owners.

pub mod cache;
pub mod hlod;
pub mod mesh;
pub mod source_provenance;
pub mod texture;

#[doc(hidden)]
pub fn staged_file(directory: &std::path::Path, key: &str) -> std::io::Result<std::fs::File> {
    mundus_vfs::validate_key(key)?;
    let path = directory.join(key);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}
