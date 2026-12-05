//! Ledger requests from fixture generators. Record bodies use ordinary KDL.

use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use mundus_records::{
    authoring,
    storage::{AUTHORING_KEY, RecordStore, check_publication_history, publish_package_file},
};
use mundus_vfs::ResourceFingerprint;
use mundus_world::records_native::authoring::{AllocationRequest, NativeAuthoring};

fn read_source(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn predecessor(text: Option<&str>) -> Option<ResourceFingerprint> {
    text.map(|text| ResourceFingerprint::from_bytes(text.as_bytes()))
}

fn predecessor_label(version: Option<ResourceFingerprint>) -> String {
    version.map_or_else(
        || "missing".into(),
        |version| {
            blake3::Hash::from_bytes(version.digest)
                .to_hex()
                .to_string()
        },
    )
}

pub fn run(args: &[PathBuf]) -> Result<(), Box<dyn Error>> {
    let [world, origin] = args else {
        return Err(
            "usage: mundus-cook records-allocate <authoring-dir> <origin-package-id>".into(),
        );
    };
    let origin = origin
        .to_str()
        .ok_or("origin package ID must be UTF-8")?
        .parse()?;
    let requests: Vec<AllocationRequest> = serde_json::from_reader(io::stdin().lock())?;
    let source = read_source(&world.join(AUTHORING_KEY))?;
    let previous = source.as_deref().map(authoring::parse).transpose()?;
    let mut writer = NativeAuthoring::new(origin, previous)?;
    let keys = writer.allocate_batch(&requests)?;
    let package = writer.allocation_package();
    println!(
        "{}",
        serde_json::json!({
            "keys": keys,
            "packageKdl": authoring::render(&package),
            "predecessor": predecessor_label(predecessor(source.as_deref())),
        })
    );
    Ok(())
}

pub fn write(args: &[PathBuf]) -> Result<(), Box<dyn Error>> {
    let [world, expected] = args else {
        return Err(
            "usage: mundus-cook records-write <authoring-dir> <records-allocate predecessor>"
                .into(),
        );
    };
    let mut text = String::new();
    io::stdin().lock().read_to_string(&mut text)?;
    write_candidate(world, expected, &text)
}

fn write_candidate(world: &Path, expected: &Path, text: &str) -> Result<(), Box<dyn Error>> {
    let output = world.join(AUTHORING_KEY);
    let previous = read_source(&output)?;
    let version = predecessor(previous.as_deref());
    let actual = predecessor_label(version);
    if expected.to_str() != Some(actual.as_str()) {
        return Err(format!("{} changed after key allocation", output.display()).into());
    }
    let candidate = authoring::parse(text)?;
    if let Some(previous) = previous.as_deref() {
        let previous = authoring::parse(previous)?;
        check_publication_history(&previous, &candidate)?;
        if candidate.release < previous.release {
            return Err("a published records package cannot decrease its release".into());
        }
    }
    let canonical = authoring::render(&candidate);
    RecordStore::validate_authoring(&canonical, &super::registry()?)?;
    publish_package_file(&output, version, canonical.as_bytes(), || Ok(()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_write_rejects_invalid_values_and_changed_predecessors() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = r#"
// Fixture does not need a WorldIndex or asset payloads.
package "test.fixture" version=1 release=1 next="0x2" {
    requires "mundus.core" 1
    put "test.fixture:0x1" "mundus.native.material" version=1 {
        list "color" {
            item 0.1
            item 0.2
            item 0.3
        }
    }
}
"#;
        write_candidate(root, Path::new("missing"), source).unwrap();
        let path = root.join(AUTHORING_KEY);
        let canonical = fs::read_to_string(&path).unwrap();
        assert_eq!(
            canonical,
            authoring::render(&authoring::parse(source).unwrap())
        );
        let current = predecessor_label(predecessor(Some(&canonical)));
        let invalid = source.replace("item 0.1", "item 2.0");
        assert!(write_candidate(root, Path::new(&current), &invalid).is_err());
        let unresolved = source
            .replace("next=\"0x2\"", "next=\"0x3\"")
            .trim_end()
            .strip_suffix('}')
            .unwrap()
            .to_owned()
            + r#"
    put "test.fixture:0x2" "mundus.native.base-object" version=3 {
        struct "visual" {
            struct "geometry" {
                field "kind" "sphere"
                field "radiusMeters" 1.0
            }
            field "material" "test.fixture:0x9"
        }
    }
}
"#;
        assert!(write_candidate(root, Path::new(&current), &unresolved).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), canonical);

        let changed = source.replace("item 0.1", "item 0.4");
        write_candidate(root, Path::new(&current), &changed).unwrap();
        let published = fs::read_to_string(&path).unwrap();
        assert_ne!(published, canonical);
        assert!(write_candidate(root, Path::new(&current), source).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), published);
    }
}
