use std::{fs, process::Command};

#[test]
fn invalid_config_fails_before_opening_the_world() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("viewer.json");
    let missing_pack = temp.path().join("missing-pack");
    let run = || {
        let result = Command::new(env!("CARGO_BIN_EXE_mundus-viewer"))
            .arg("--pack")
            .arg(&missing_pack)
            .arg("--config")
            .arg(&config)
            .output()
            .unwrap();
        assert!(!result.status.success());
        String::from_utf8(result.stderr).unwrap()
    };

    let missing = run();
    assert!(
        missing.contains("read") && missing.contains("viewer.json"),
        "{missing}"
    );
    for (json, diagnostic) in [
        (r#"{"path":"missing-pack"}"#, "unknown field"),
        (r#"{"mesh":{"gpu_byte":4}}"#, "unknown field"),
        (r#"{"profiling":{"typo":true}}"#, "unknown field"),
        (r#"{"static_mesh_batch_cell_meters":0}"#, "nonzero"),
        (r#"{"static_mesh_batch_cell_meters":null}"#, "invalid type"),
        (r#"{"static_mesh_batch_cell_meters":256.5}"#, "invalid type"),
        (r#"{"window":{"resolution":[0,600]}}"#, "nonzero"),
        (
            r#"{"window":{"resolution":[960,600,3]}}"#,
            "trailing characters",
        ),
        (r#"{"window":{"present_mode":"fifo"}}"#, "auto_vsync"),
        (r#"{"window":{"resolution":null}}"#, "invalid type"),
        (r#"{"load_delay_ms":null}"#, "invalid type"),
        (r#"{"texture":[]}"#, "JSON object"),
        (r#"[]"#, "JSON object"),
        (r#"{} {}"#, "trailing characters"),
    ] {
        fs::write(&config, json).unwrap();
        let stderr = run();
        assert!(stderr.contains("viewer.json"), "{json}: {stderr}");
        assert!(stderr.contains(diagnostic), "{json}: {stderr}");
    }
}

#[cfg(not(feature = "tracy"))]
#[test]
fn tracy_request_fails_before_opening_the_world_without_the_feature() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("viewer.json");
    let missing_pack = temp.path().join("missing-pack");
    let run = |flags: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_mundus-viewer"))
            .arg("--pack")
            .arg(&missing_pack)
            .arg("--config")
            .arg(&config)
            .args(flags)
            .output()
            .unwrap();
        assert!(!result.status.success());
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(
            stderr.contains("cargo build --locked -p mundus-viewer --features tracy"),
            "{stderr}"
        );
    };

    fs::write(&config, r#"{"profiling":{"tracy":true}}"#).unwrap();
    run(&[]);
    fs::write(&config, r#"{"profiling":{"tracy":false}}"#).unwrap();
    run(&["--tracy"]);
}
