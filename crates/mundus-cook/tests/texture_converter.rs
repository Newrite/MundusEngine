use std::{fs, path::Path, process::Command};

use image::{Rgba, RgbaImage};

#[test]
fn converter_preserves_mip_zero_and_filters_the_full_odd_extent() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("sample.png");
    let output = scratch.path().join("sample.rgba8");
    let mip_zero = RgbaImage::from_fn(3, 1, |x, _| {
        Rgba(match x {
            0 => [0, 0, 0, 255],
            1 => [255, 255, 255, 255],
            _ => [255, 0, 0, 0],
        })
    });
    mip_zero.save(&source).unwrap();

    let result = convert(&source, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let bytes = fs::read(&output).unwrap();
    assert_eq!(&bytes[..12], mip_zero.as_raw());
    assert_eq!(&bytes[12..], &[188, 188, 188, 170]);

    fs::write(&source, b"incomplete PNG").unwrap();
    assert!(!convert(&source, &output).status.success());
    assert_eq!(fs::read(&output).unwrap(), bytes);
}

#[test]
fn portal_lab_texture_sources_reproduce_the_authored_payloads() {
    let scratch = tempfile::tempdir().unwrap();
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    for id in ["mosaic", "solar"] {
        let source = data.join(format!("portal-lab-texture-sources/{id}.png"));
        let output = scratch.path().join(format!("{id}.rgba8"));
        let result = convert(&source, &output);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let fixture = data.join(format!("portal-lab/world/portal-lab/textures/{id}.rgba8"));
        assert_eq!(
            fs::read(output).unwrap(),
            fs::read(fixture).unwrap(),
            "{id}"
        );
    }
}

fn convert(source: &Path, output: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mundus-cook"))
        .arg("texture")
        .arg(source)
        .arg(output)
        .output()
        .unwrap()
}
