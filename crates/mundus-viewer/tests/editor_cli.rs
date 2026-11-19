use mundus_world::USER_LAYER_KEY;
use std::{fs, process::Command};

#[test]
fn editor_rejects_ambiguous_baselines_before_touching_saved_edits() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let user = temp.path().join("user");
    let output = user.join(USER_LAYER_KEY);
    let claimed_base = source.join(USER_LAYER_KEY);
    fs::create_dir_all(output.parent().unwrap()).unwrap();
    fs::create_dir_all(claimed_base.parent().unwrap()).unwrap();
    fs::write(&output, b"retained edits").unwrap();
    fs::write(&claimed_base, b"misplaced user layer").unwrap();
    for flag in [None, Some("--pack"), Some("--loose")] {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_mundus-viewer"));
        if let Some(flag) = flag {
            cli.arg(flag).arg(&source);
        }
        let result = cli.arg("--editor").arg(&user).output().unwrap();
        assert!(!result.status.success());
        let reason = String::from_utf8_lossy(&result.stderr);
        assert!(
            reason.contains("baseline") || reason.contains("already contains a user layer"),
            "{reason}"
        );
        assert_eq!(fs::read(&output).unwrap(), b"retained edits");
    }
}
