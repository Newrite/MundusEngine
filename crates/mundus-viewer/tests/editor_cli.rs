use mundus_world::USER_LAYER_KEY;
use std::{fs, process::Command};

#[test]
fn editor_rejects_ambiguous_baselines_before_touching_saved_edits() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let another_source = temp.path().join("another-source");
    let user = temp.path().join("user");
    let output = user.join(USER_LAYER_KEY);
    let claimed_base = source.join(USER_LAYER_KEY);
    fs::create_dir_all(output.parent().unwrap()).unwrap();
    fs::create_dir_all(claimed_base.parent().unwrap()).unwrap();
    fs::write(&output, b"retained edits").unwrap();
    fs::write(&claimed_base, b"misplaced user layer").unwrap();
    for (sources, diagnostic) in [
        (&[][..], "exactly one --loose"),
        (&[("--pack", &source)][..], "exactly one --loose"),
        (
            &[("--loose", &source), ("--loose", &another_source)][..],
            "exactly one --loose",
        ),
        (&[("--loose", &source)][..], "already contains a user layer"),
    ] {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_mundus-viewer"));
        for (flag, source) in sources {
            cli.arg(flag).arg(source);
        }
        let result = cli.arg("--editor").arg(&user).output().unwrap();
        assert!(!result.status.success());
        let reason = String::from_utf8_lossy(&result.stderr);
        assert!(reason.contains(diagnostic), "{reason}");
        assert_eq!(fs::read(&output).unwrap(), b"retained edits");
    }
}

#[test]
fn fresh_loose_editor_can_open_definitions_before_world_initialization() {
    let output = tempfile::tempdir().unwrap();
    let user = output.path().join("edits");
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let result = Command::new(env!("CARGO_BIN_EXE_mundus-viewer"))
        .arg("--loose")
        .arg(source)
        .arg("--editor")
        .arg(&user)
        .args(["--lookup-object", "mundus.base:0x10"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(stdout.contains("OBJECT_RECEIPT ") && stdout.contains("sculpture"));
    assert!(user.is_dir());
}

#[test]
fn terrain_edit_route_requires_an_editor_and_a_single_route() {
    let temp = tempfile::tempdir().unwrap();
    let evidence = temp.path().join("evidence");
    let run = |flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mundus-viewer"))
            .args(flags)
            .arg("--terrain-edit-route")
            .arg(&evidence)
            .output()
            .unwrap()
    };
    for (flags, diagnostic) in [
        (&[][..], "requires --editor"),
        (&["--route", "portal-output"][..], "choose one route"),
    ] {
        let result = run(flags);
        assert!(!result.status.success());
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!evidence.exists());
    }
}

#[test]
fn authoring_residency_flags_require_their_matching_route_and_editor() {
    for (args, diagnostic) in [
        (
            &["--authoring-residency-reopen"][..],
            "requires --authoring-residency-route",
        ),
        (
            &["--authoring-residency-route", "output"][..],
            "requires --editor",
        ),
        (
            &["--authoring-residency-route", "one", "--route", "two"][..],
            "choose one route",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_mundus-viewer"))
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(diagnostic));
    }
}
