use mundus_vfs::{
    DeltaPublication, Mount, ResourceFingerprint, Vfs, publish_delta,
    publish_delta_growth_if_current,
};
use std::{fs, io, path::Path};

const MARKER: &str = "manifest";

fn patch<'a>(
    expected_marker: Option<ResourceFingerprint>,
    changed: &'a [&'a str],
    removed: &'a [&'a str],
    max_written_bytes: u64,
) -> DeltaPublication<'a> {
    DeltaPublication {
        marker: MARKER,
        expected_marker,
        changed,
        removed,
        aliases: &[],
        max_written_bytes,
    }
}

fn snapshot(path: &Path) -> io::Result<Vfs> {
    Ok(Vfs::new(vec![Mount::packed(path)?]))
}

fn marker(vfs: &Vfs) -> io::Result<Option<ResourceFingerprint>> {
    Ok(Some(vfs.resource_fingerprint(MARKER, 0)?.fingerprint))
}

#[test]
fn offline_delta_funds_retained_catalog_but_still_bounds_new_payloads() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let staged = root.path().join("source");
    let output = root.path().join("derived");
    fs::create_dir(&staged)?;
    fs::write(staged.join(MARKER), b"g0")?;
    for id in 0..16 {
        fs::write(staged.join(format!("existing-{id}")), b"kept")?;
    }
    let source = Vfs::new(vec![Mount::loose(&staged)?]);
    mundus_vfs::publish(&source, &output)?;
    let prior = marker(&snapshot(&output)?)?;
    fs::write(staged.join(MARKER), b"g1")?;
    fs::write(staged.join("added"), b"new")?;
    assert!(publish_delta(&source, &output, patch(prior, &[MARKER, "added"], &[], 512)).is_err());
    let added = publish_delta_growth_if_current(
        &source,
        &output,
        patch(prior, &[MARKER, "added"], &[], 512),
        || true,
    )?;
    assert!(added.catalog_bytes > 512);
    let current = snapshot(&output)?;
    assert_eq!(current.read("existing-15")?, b"kept");
    fs::write(staged.join(MARKER), b"g2")?;
    fs::write(staged.join("too-big"), vec![0; 1024])?;
    assert!(
        publish_delta_growth_if_current(
            &source,
            &output,
            patch(marker(&current)?, &[MARKER, "too-big"], &[], 512),
            || true,
        )
        .is_err()
    );
    assert_eq!(marker(&snapshot(&output)?)?, marker(&current)?);
    Ok(())
}

#[test]
fn delta_aliases_share_written_bytes_and_allow_independent_replacement() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let staged = root.path().join("source");
    let output = root.path().join("derived");
    fs::create_dir(&staged)?;
    let source = Vfs::new(vec![Mount::loose(&staged)?]);
    let payload = b"canonical placement body";
    fs::write(staged.join(MARKER), b"g0")?;
    fs::write(staged.join("canonical"), payload)?;
    let first = publish_delta(
        &source,
        &output,
        DeltaPublication {
            aliases: &[("effective", "canonical")],
            ..patch(None, &[MARKER, "canonical"], &[], 4096)
        },
    )?;
    assert_eq!(first.entries.written_entries, 3);
    assert_eq!(first.entries.written_bytes, payload.len() as u64 + 2);
    let old = snapshot(&output)?;
    assert_eq!(old.read("effective")?, payload);
    assert_eq!(
        old.resource_fingerprint("effective", 0)?.fingerprint,
        old.resource_fingerprint("canonical", 0)?.fingerprint,
    );

    fs::write(staged.join(MARKER), b"g1")?;
    fs::write(staged.join("effective"), b"replacement")?;
    for aliases in [
        [("other", "canonical")], // An alias cannot refer to a retained key.
        [("effective/child", "effective")], // The normal namespace rules apply.
    ] {
        let failure = publish_delta(
            &source,
            &output,
            DeltaPublication {
                aliases: &aliases,
                ..patch(marker(&old)?, &[MARKER, "effective"], &[], 4096)
            },
        )
        .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(marker(&snapshot(&output)?)?, marker(&old)?);
    }
    publish_delta(
        &source,
        &output,
        patch(marker(&old)?, &[MARKER, "effective"], &[], 4096),
    )?;
    let new = snapshot(&output)?;
    assert_eq!(new.read("canonical")?, payload);
    assert_eq!(new.read("effective")?, b"replacement");
    assert_eq!(old.read("effective")?, payload);
    Ok(())
}

#[test]
fn additions_move_and_delete_keep_each_pinned_snapshot() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let staged = root.path().join("source");
    let output = root.path().join("derived");
    fs::create_dir(&staged)?;
    let source = Vfs::new(vec![Mount::loose(&staged)?]);
    fs::write(staged.join(MARKER), b"g0")?;
    fs::write(staged.join("west"), b"west-geometry")?;
    fs::write(staged.join("other"), b"other-geometry")?;
    fs::write(staged.join("unlisted"), b"unused")?;
    let first = publish_delta(
        &source,
        &output,
        patch(None, &[MARKER, "west", "other"], &[], 4096),
    )?;
    assert_eq!(first.entries.written_entries, 3);
    assert_eq!(
        first.catalog_bytes,
        fs::metadata(output.join("active.idx"))?.len()
    );
    let old = snapshot(&output)?;
    assert!(old.read("unlisted").is_err());
    let predecessor = marker(&old)?;
    let warm = publish_delta(&source, &output, patch(predecessor, &[], &[], 0))?;
    assert_eq!(
        (
            warm.entries.reused_entries,
            warm.entries.written_bytes,
            warm.catalog_bytes
        ),
        (3, 0, 0)
    );

    // Temporarily withhold every byte of the previous generation. The marker
    // comparison and the untouched 'other' entry need only its catalog.
    let old_shard = fs::read_dir(&output)?
        .map(|entry| entry.map(|file| file.path()))
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .find(|file| file.extension().is_some_and(|ext| ext == "raw"))
        .unwrap();
    let saved = old_shard.with_extension("saved");
    fs::rename(&old_shard, &saved)?;
    fs::write(staged.join(MARKER), b"g1")?;
    fs::write(staged.join("east"), b"east-geometry")?;
    let moved = publish_delta(
        &source,
        &output,
        patch(predecessor, &[MARKER, "east"], &["west"], 4096),
    )?;
    assert_eq!(
        (
            moved.entries.reused_entries,
            moved.removed_entries,
            moved.entries.written_entries
        ),
        (1, 1, 2)
    );
    assert_eq!(moved.entries.written_bytes, 15);
    let east = snapshot(&output)?;
    assert_eq!(east.read("east")?, b"east-geometry");
    assert!(east.read("west").is_err());
    assert!(east.read("other").is_err());
    fs::rename(&saved, &old_shard)?;
    assert_eq!(old.read("west")?, b"west-geometry");
    assert_eq!(east.read("other")?, old.read("other")?);

    let before = fs::read(output.join("active.idx"))?;
    let files = fs::read_dir(&output)?.count();
    for stale in [None, predecessor] {
        let error = publish_delta(
            &source,
            &output,
            patch(stale, &[MARKER, "missing"], &[], 4096),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    }
    assert_eq!(before, fs::read(output.join("active.idx"))?);
    assert_eq!(files, fs::read_dir(&output)?.count());
    fs::write(staged.join(MARKER), b"g2")?;
    publish_delta(
        &source,
        &output,
        patch(marker(&east)?, &[MARKER], &["east"], 4096),
    )?;
    let last = snapshot(&output)?;
    assert_eq!(last.read(MARKER)?, b"g2");
    assert!(last.read("east").is_err());
    assert_eq!(last.read("other")?, b"other-geometry");
    assert_eq!(east.read("east")?, b"east-geometry");
    assert_eq!(old.read(MARKER)?, b"g0");
    Ok(())
}

#[test]
fn failed_or_conflicting_delta_never_replaces_the_active_catalog() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let staged = root.path().join("stage");
    let output = root.path().join("derived");
    fs::create_dir(&staged)?;
    let source = Vfs::new(vec![Mount::loose(&staged)?]);
    fs::write(staged.join(MARKER), b"first")?;
    fs::write(staged.join("occupied"), b"old")?;
    publish_delta(
        &source,
        &output,
        patch(None, &[MARKER, "occupied"], &[], 4096),
    )?;
    let old = snapshot(&output)?;
    let expected = marker(&old)?;
    let active = fs::read(output.join("active.idx"))?;
    assert!(
        publish_delta(
            &source,
            &output,
            patch(expected, &[MARKER], &["occupied"], 4096)
        )
        .is_err()
    );

    fs::remove_file(staged.join("occupied"))?;
    fs::create_dir(staged.join("occupied"))?;
    fs::write(staged.join("occupied/child"), b"new")?;
    fs::write(staged.join(MARKER), b"second")?;
    for invalid in [
        patch(expected, &[MARKER, "occupied/child"], &[], 4096),
        patch(expected, &[MARKER, MARKER], &[], 4096),
        patch(expected, &[MARKER], &[MARKER], 4096),
        patch(expected, &[], &["occupied"], 4096),
        patch(expected, &[MARKER, "absent"], &[], 4096),
        // Payload grant is sufficient and the immutable shard completes.
        // Catalog metadata has no remaining grant.
        patch(expected, &[MARKER], &[], 6),
    ] {
        assert!(publish_delta(&source, &output, invalid).is_err());
        assert_eq!(fs::read(output.join("active.idx"))?, active);
        assert_eq!(snapshot(&output)?.read("occupied")?, b"old");
    }
    let required = 6 + active.len() as u64;
    assert!(
        publish_delta(
            &source,
            &output,
            patch(expected, &[MARKER], &[], required - 1)
        )
        .is_err()
    );
    let exact = publish_delta(&source, &output, patch(expected, &[MARKER], &[], required))?;
    assert_eq!(exact.entries.written_bytes + exact.catalog_bytes, required);
    assert_eq!(snapshot(&output)?.read(MARKER)?, b"second");
    assert_eq!(old.read(MARKER)?, b"first");
    Ok(())
}

#[test]
fn private_repair_restores_exact_shard_only_after_marker_cas() -> io::Result<()> {
    use mundus_vfs::{repair_private_delta, repair_private_delta_if_current};
    let root = tempfile::tempdir()?;
    let stage = root.path().join("stage");
    let output = root.path().join("derived");
    fs::create_dir(&stage)?;
    fs::write(stage.join(MARKER), b"same marker")?;
    fs::write(stage.join("body"), b"verified body")?;
    let staged = Vfs::new(vec![Mount::loose(&stage)?]);
    let keys = [MARKER, "body"];
    publish_delta(&staged, &output, patch(None, &keys, &[], 4096))?;
    let pinned = snapshot(&output)?;
    let expected = marker(&pinned)?;
    let shard = fs::read_dir(&output)?
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .map(|entry| entry.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "raw"))
        .unwrap();
    let original = fs::read(&shard)?;
    let mut damaged = original.clone();
    damaged[0] ^= 1;
    fs::write(&shard, &damaged)?;
    let active = fs::read(output.join("active.idx"))?;
    assert_eq!(
        repair_private_delta_if_current(
            &staged,
            &output,
            patch(expected, &keys, &[], 4096),
            || false
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(fs::read(&shard)?, damaged);
    assert_eq!(fs::read(output.join("active.idx"))?, active);
    assert_eq!(
        repair_private_delta(&staged, &output, patch(None, &keys, &[], 4096))
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(fs::read(&shard)?, damaged);
    assert_eq!(
        publish_delta(&staged, &output, patch(expected, &keys, &[], 4096))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(fs::read(&shard)?, damaged);
    let repaired = repair_private_delta_if_current(
        &staged,
        &output,
        patch(expected, &keys, &[], 4096),
        || true,
    )?;
    assert_eq!(repaired.entries.restored_shards, 1);
    assert_eq!(fs::read(&shard)?, original);
    assert_eq!(pinned.read("body")?, b"verified body");
    assert_eq!(snapshot(&output)?.read(MARKER)?, b"same marker");
    Ok(())
}

#[test]
fn private_scrub_discards_damaged_shards_and_fences_old_writers() -> io::Result<()> {
    use mundus_vfs::{repair_private_delta_growth_if_current, scrub_private_pack_if_current};

    let temp = tempfile::tempdir()?;
    let input = temp.path().join("input");
    let output = temp.path().join("cache");
    fs::create_dir(&input)?;
    let body = b"independently generated body";
    fs::write(input.join(MARKER), b"prior inventory")?;
    fs::write(input.join("body"), body)?;
    let staged = Vfs::new(vec![Mount::loose(&input)?]);
    publish_delta(&staged, &output, patch(None, &[MARKER, "body"], &[], 4096))?;
    let damaged = fs::read_dir(&output)?
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "raw"))
        .unwrap();

    let previous = marker(&snapshot(&output)?)?;
    fs::write(input.join(MARKER), b"live inventory")?;
    fs::write(input.join("healthy"), b"another shard")?;
    publish_delta(
        &staged,
        &output,
        patch(previous, &[MARKER, "healthy"], &[], 4096),
    )?;
    let prior = Mount::packed(&output)?;
    let expected_catalog = prior.catalog_digest();
    let prior = Vfs::new(vec![prior]);
    let expected_marker = marker(&prior)?;
    let healthy = prior.resource_fingerprint("healthy", 0)?.fingerprint;
    let mut bytes = fs::read(&damaged)?;
    bytes[0] ^= 1;
    fs::write(&damaged, &bytes)?;

    let scrub = scrub_private_pack_if_current(&staged, &output, || true)?;
    assert_eq!(
        (
            scrub.checked_shards,
            scrub.damaged_shards,
            scrub.invalidated_entries
        ),
        (2, 1, 1)
    );
    let scrubbed = snapshot(&output)?;
    assert_eq!(
        scrubbed.resource_fingerprint("healthy", 0)?.fingerprint,
        healthy
    );
    assert_eq!(
        scrubbed.read("body").unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(marker(&scrubbed)?, expected_marker);
    fs::write(input.join(MARKER), b"repaired inventory")?;
    let delta = || patch(expected_marker, &[MARKER, "body"], &[], 4096);
    assert_eq!(
        repair_private_delta_growth_if_current(&staged, &output, delta(), expected_catalog, || {
            true
        })
        .unwrap_err()
        .kind(),
        io::ErrorKind::WouldBlock
    );
    let checked = Mount::packed(&output)?.catalog_digest();
    repair_private_delta_growth_if_current(&staged, &output, delta(), checked, || true)?;
    assert_eq!(snapshot(&output)?.read("body")?, body);
    assert_eq!(
        scrub_private_pack_if_current(&staged, &output, || true)?.damaged_shards,
        0
    );
    Ok(())
}
