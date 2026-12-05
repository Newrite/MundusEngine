use mundus_vfs::{Mount, RangeReadMemoryBound, ResourceFingerprint, Vfs, publish};
use std::{
    fs, io,
    path::Path,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

fn loose(root: &Path) -> io::Result<Vfs> {
    Ok(Vfs::new(vec![Mount::loose(root)?]))
}

fn packed(root: &Path) -> io::Result<Vfs> {
    Ok(Vfs::new(vec![Mount::packed(root)?]))
}

#[test]
fn derivative_stamp_binds_content_and_order_but_ignores_only_the_derivative_namespace()
-> io::Result<()> {
    let temp = tempdir()?;
    let pack = |name: &str, key: &str, data: &[u8]| -> io::Result<Mount> {
        let src = temp.path().join(format!("{name}-source"));
        let output = temp.path().join(name);
        let path = src.join(key);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, data)?;
        publish(&loose(&src)?, &output)?;
        Mount::packed(&output)
    };
    let base = pack("base", "geometry/source", b"original")?;
    let altered = pack("changed", "geometry/source", b"modified")?;
    let derived = pack("result", "sun-horizon/tile", b"derived")?;
    let stamp = |mounts| Vfs::new(mounts).packed_input_digest("sun-horizon/");
    let original = stamp(vec![base.clone()]);
    assert!(original.is_some());
    assert_eq!(original, stamp(vec![base.clone(), derived.clone()]));
    assert_ne!(
        original,
        stamp(vec![base.clone(), altered.clone(), derived])
    );
    assert_ne!(
        stamp(vec![base.clone(), altered.clone()]),
        stamp(vec![altered, base])
    );
    assert_eq!(None, stamp(vec![Mount::loose(temp.path())?]));
    Ok(())
}

#[test]
fn private_forest_pack_changes_only_its_profile_without_changing_authored_identity()
-> io::Result<()> {
    const MARKER: &str = "forest-geometry/grove/far/index.json";
    const MESH: &str = "forest-geometry/grove/far/oak.mesh";
    const OUTSIDE: &str = "forest-geometry/grove/near/oak.mesh";
    let temp = tempdir()?;
    let pack = |name: &str, entries: &[(&str, &[u8])]| -> io::Result<Mount> {
        let source = temp.path().join(format!("{name}-source"));
        let output = temp.path().join(name);
        for (key, body) in entries {
            let path = source.join(key);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, body)?;
        }
        publish(&loose(&source)?, &output)?;
        Mount::packed(&output)
    };
    let authored = pack(
        "authored",
        &[
            (MARKER, b"authored"),
            (OUTSIDE, b"near"),
            ("world.json", b"world"),
        ],
    )?;
    let world = Vfs::new(vec![authored.clone()]);
    let foreign = pack("foreign", &[(MARKER, b"private"), (OUTSIDE, b"foreign")])?;
    assert_eq!(
        world
            .with_private_forest_geometry(foreign, "grove", "far")
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::InvalidInput
    );

    let private = pack("private", &[(MARKER, b"private"), (MESH, b"mesh")])?;
    let effective = world.with_private_forest_geometry(private.clone(), "grove", "far")?;
    assert_eq!(effective.read(MARKER)?, b"private");
    assert_eq!(effective.read(MESH)?, b"mesh");
    assert_eq!(effective.read(OUTSIDE)?, b"near");
    assert_eq!(world.read(MARKER)?, b"authored");
    assert!(effective.matches_authored_mounts(std::slice::from_ref(&authored)));
    let source_digest = world.packed_input_digest("sun-horizon/");
    assert!(source_digest.is_some());
    assert_eq!(effective.packed_input_digest("sun-horizon/"), source_digest);
    let image = "native-resources/image/stone.rgba8";
    let resources = pack("resources", &[(image, b"mip")])?;
    let foreign = pack("overreach", &[(image, b"mip"), ("world.json", b"modified")])?;
    assert!(world.with_private_native_resources(foreign).is_err());
    let with_resources = world.with_private_native_resources(resources.clone())?;
    assert!(
        with_resources
            .with_private_native_resources(resources)
            .is_err()
    );
    let both = with_resources.with_private_forest_geometry(private.clone(), "grove", "far")?;
    assert_eq!(both.packed_input_digest("sun-horizon/"), source_digest);
    assert_eq!(both.read(image)?, b"mip");
    assert_eq!(both.read(MESH)?, b"mesh");
    assert_eq!(both.winning_authored_mount(image, 0..1)?, None);
    let loose_overlay = Mount::loose(&temp.path().join("foreign-source"))?;
    let mixed = both.with_authored_mount(loose_overlay);
    let pinned = mixed.packed_resource_snapshot(image)?.unwrap();
    assert!(pinned.is_packed_snapshot());
    assert_eq!(pinned.read(image)?, b"mip");
    assert!(mixed.packed_resource_snapshot(OUTSIDE)?.is_none());
    assert_ne!(
        Vfs::new(vec![authored, private]).packed_input_digest("sun-horizon/"),
        source_digest
    );
    assert!(effective.shares_packed_snapshot(&effective.clone()));
    assert!(!effective.shares_packed_snapshot(&world));
    Ok(())
}

#[test]
fn resource_fingerprint_tracks_the_effective_content_and_measures_loose_reads() -> io::Result<()> {
    let temp = tempdir()?;
    let src = temp.path().join("source");
    let base = temp.path().join("base");
    let overlay = temp.path().join("overlay");
    let key = "geometry/source";
    let body = src.join(key);
    fs::create_dir_all(body.parent().unwrap())?;
    let mut bytes = vec![7u8; 140_000];
    let len = bytes.len() as u64;
    fs::write(&body, &bytes)?;
    let input = loose(&src)?;
    publish(&input, &base)?;
    fs::write(src.join("geometry/unrelated"), b"added companion entry")?;
    publish(&input, &overlay)?;
    let base = Mount::packed(&base)?;
    let overlay = Mount::packed(&overlay)?;
    let loose_layer = Mount::loose(&src)?;

    let expected = input.resource_fingerprint(key, len)?;
    assert_eq!(expected.fingerprint.len, len);
    assert_eq!(
        expected.fingerprint.digest,
        *blake3::hash(&bytes).as_bytes()
    );
    assert_eq!(
        ResourceFingerprint::from_bytes(&bytes),
        expected.fingerprint
    );
    assert_eq!(expected.payload_bytes_read, len);
    assert_eq!(
        input.resource_fingerprint(key, len - 1).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    for mounts in [
        vec![base.clone(), overlay.clone()],
        vec![overlay, base.clone()],
    ] {
        let current = Vfs::new(mounts).resource_fingerprint(key, 0)?;
        assert_eq!(current.fingerprint, expected.fingerprint);
        assert_eq!(current.payload_bytes_read, 0);
    }
    let loose_winner = Vfs::new(vec![base.clone(), loose_layer.clone()]);
    let same_content = loose_winner.resource_fingerprint(key, len)?;
    assert_eq!(same_content.fingerprint, expected.fingerprint);
    assert_eq!(same_content.payload_bytes_read, len);

    *bytes.last_mut().unwrap() = 8;
    fs::write(body, &bytes)?;
    let winner_changed = loose_winner.resource_fingerprint(key, len)?;
    assert_eq!(winner_changed.fingerprint.len, len);
    assert_ne!(winner_changed.fingerprint, expected.fingerprint);
    assert_eq!(
        winner_changed.fingerprint.digest,
        *blake3::hash(&bytes).as_bytes()
    );
    assert_eq!(
        ResourceFingerprint::from_bytes(&bytes),
        winner_changed.fingerprint
    );
    assert_eq!(
        loose_winner
            .resource_fingerprint(key, 0)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let packed_winner = Vfs::new(vec![loose_layer, base]).resource_fingerprint(key, 0)?;
    assert_eq!(packed_winner.fingerprint, expected.fingerprint);
    assert_eq!(packed_winner.payload_bytes_read, 0);
    Ok(())
}

fn shards(root: &Path) -> io::Result<Vec<std::path::PathBuf>> {
    let mut paths = Vec::new();
    for item in fs::read_dir(root)? {
        let path = item?.path();
        if path.extension().is_some_and(|s| s == "raw") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

#[test]
fn cli_publishes_independent_snapshots_and_reuses_unchanged_bytes() -> io::Result<()> {
    let temp = tempdir()?;
    let src = temp.path().join("src");
    let out = temp.path().join("out");
    fs::create_dir_all(src.join("lod"))?;
    fs::write(src.join("lod/0"), b"original")?;
    fs::write(src.join("lod/1"), b"coarse")?;
    let run = |cmd| {
        Command::new(env!("CARGO_BIN_EXE_mundus-pack"))
            .arg(cmd)
            .arg(&src)
            .arg(&out)
            .status()
    };
    assert!(run("pack")?.success());
    let old = packed(&out)?;
    let catalog = fs::read(out.join("active.idx"))?;
    assert!(run("repack")?.success());
    assert_eq!(catalog, fs::read(out.join("active.idx"))?);
    fs::write(src.join("lod/0"), b"edited")?;
    let stats = publish(&loose(&src)?, &out)?;
    assert_eq!((stats.reused_entries, stats.written_bytes), (1, 6));
    let new = packed(&out)?;
    assert_eq!(old.read("lod/0")?, b"original");
    assert_eq!(new.read("lod/0")?, b"edited");
    assert_eq!(new.read_range("lod/1", 2..5)?, b"ars");
    Ok(())
}

#[test]
fn independent_namespace_is_batch_size_invariant_and_mount_order_is_explicit() -> io::Result<()> {
    let temp = tempdir()?;
    let src = temp.path().join("source");
    fs::create_dir_all(src.join("tex/mip"))?;
    let out = temp.path().join("pack");
    let overlay = temp.path().join("overlay");
    fs::create_dir_all(overlay.join("tex/mip"))?;
    fs::write(overlay.join("tex/mip/4"), b"override")?;
    let source = loose(&src)?;
    let mut prev_count = 0;
    for count in [64u32, 65, 257] {
        for n in prev_count..count {
            fs::write(src.join(format!("tex/mip/{n}")), n.to_le_bytes())?;
        }
        let stats = publish(&source, &out)?;
        assert_eq!(stats.reused_entries, prev_count as usize);
        let base = packed(&out)?;
        assert_eq!(base.keys()?, source.keys()?);
        for key in base.keys()? {
            assert_eq!(base.read(&key)?, source.read(&key)?);
        }
        let mounted = Vfs::new(vec![Mount::packed(&out)?, Mount::loose(&overlay)?]);
        assert_eq!(mounted.keys()?.len(), count as usize);
        assert_eq!(mounted.read("tex/mip/4")?, b"override");
        let reverse = Vfs::new(vec![Mount::loose(&overlay)?, Mount::packed(&out)?]);
        assert_eq!(reverse.read("tex/mip/4")?, 4u32.to_le_bytes());
        prev_count = count;
    }
    fs::remove_file(src.join("tex/mip/4"))?;
    let independent = packed(&out)?;
    let stats = publish(&source, &out)?;
    assert_eq!(stats.written_bytes, 0);
    assert_eq!(
        packed(&out)?.read("tex/mip/4").unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(independent.read("tex/mip/4")?, 4u32.to_le_bytes());
    Ok(())
}

#[test]
fn range_checks_only_intersecting_integrity_blocks_and_no_corrupt_fallback() -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let temp = tempdir()?;
    let src = temp.path().join("source");
    fs::create_dir(&src)?;
    let bytes: Vec<u8> = (0..140_000).map(|i| (i % 251) as u8).collect();
    fs::write(src.join("a"), &bytes)?;
    fs::write(src.join("z"), b"independent")?;
    fs::write(src.join("empty"), [])?;
    let out = temp.path().join("pack");
    publish(&loose(&src)?, &out)?;
    let vfs = Vfs::new(vec![Mount::loose(&src)?, Mount::packed(&out)?]);
    let loose_mount = loose(&src)?;
    for (range, packed_bytes, scratch_bytes) in [
        (65_534..65_539, 131_072, 65_536),
        (60_000..140_000, 140_000, 65_536),
        (139_999..140_000, 8_928, 8_928),
        (140_000..140_000, 0, 0),
    ] {
        let loose = loose_mount.read_range_measured("a", range.clone())?;
        let packed = vfs.read_range_measured("a", range.clone())?;
        let checked_loose = loose_mount.read_range_exact_measured("a", range.clone(), 140_000)?;
        let checked_pack = vfs.read_range_exact_measured("a", range.clone(), 140_000)?;
        assert_eq!(
            checked_loose.bytes,
            bytes[range.start as usize..range.end as usize]
        );
        assert_eq!(checked_pack.bytes, checked_loose.bytes);
        assert_eq!(checked_loose.payload_bytes_read, loose.payload_bytes_read);
        assert_eq!(checked_pack.payload_bytes_read, packed.payload_bytes_read);
        assert_eq!(loose.bytes, packed.bytes);
        assert_eq!(loose.payload_bytes_read, range.end - range.start);
        assert_eq!(packed.payload_bytes_read, packed_bytes);
        assert_eq!(
            Vfs::range_read_memory_bound(range.clone(), 140_000),
            Some(RangeReadMemoryBound {
                output_bytes: range.end - range.start,
                verification_scratch_bytes: scratch_bytes,
            })
        );
        assert_eq!(Vfs::range_read_bound(range, 140_000), Some(packed_bytes));
    }
    assert_eq!(Vfs::range_read_bound(139_999..140_001, 140_000), None);
    assert_eq!(vfs.resource_len("a")?, 140_000);
    let mut sink = Vec::new();
    assert!(vfs.copy_exact_to("a", 139_999, &mut sink).is_err());
    assert!(sink.is_empty());
    vfs.copy_exact_to("a", 140_000, &mut sink)?;
    assert_eq!(sink, bytes);
    assert_eq!(vfs.read("empty")?, b"");
    assert_eq!(vfs.read_range("a", 65534..65539)?, bytes[65534..65539]);
    assert_eq!(vfs.read_range("a", 140000..140000)?, b"");
    for range in [
        139999..140001,
        std::ops::Range { start: 3, end: 2 },
        u64::MAX..u64::MAX,
    ] {
        assert_eq!(Vfs::range_read_memory_bound(range.clone(), 140_000), None);
        for mount in [&vfs, &loose_mount] {
            assert_eq!(
                mount
                    .read_range_exact_measured("a", range.clone(), 140_000)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            vfs.read_range("a", range).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    let shard = &shards(&out)?[0];
    let fingerprint = vfs.resource_fingerprint("a", 0)?.fingerprint;
    let mut file = fs::OpenOptions::new().write(true).open(shard)?;
    file.seek(SeekFrom::Start(65_537))?;
    file.write_all(&[42])?;
    assert_eq!(vfs.read_range("a", 123..124)?, bytes[123..124]);
    assert!(vfs.read_range("a", 65539..65540).is_err());
    assert_eq!(
        vfs.read_range_exact_measured("a", 65539..65540, 140_000)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert!(vfs.read("a").is_err());
    assert_eq!(vfs.read("z")?, b"independent");
    file.set_len(0)?;
    assert!(vfs.read("a").is_err());
    drop(file);
    fs::remove_file(shard)?;
    // The immutable catalog remains available without accessing the shard.
    let damaged = vfs.resource_fingerprint("a", 0)?;
    assert_eq!(damaged.fingerprint, fingerprint);
    assert_eq!(damaged.payload_bytes_read, 0);
    assert_eq!(
        vfs.read("a").unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    Ok(())
}

#[test]
fn range_read_memory_bound_handles_the_u64_endpoint() {
    assert_eq!(
        Vfs::range_read_memory_bound(u64::MAX - 1..u64::MAX, u64::MAX),
        Some(RangeReadMemoryBound {
            output_bytes: 1,
            verification_scratch_bytes: 65_535,
        })
    );
}

#[test]
fn exact_range_validates_the_winning_resources_full_length() -> io::Result<()> {
    let temp = tempdir()?;
    let src = temp.path().join("source");
    fs::create_dir(&src)?;
    fs::write(src.join("a"), b"archive")?;
    let out = temp.path().join("pack");
    publish(&loose(&src)?, &out)?;
    fs::write(src.join("a"), b"live")?;
    let pack = Mount::packed(&out)?;
    let live = Mount::loose(&src)?;
    for (vfs, lower_len, winner_len, expected) in [
        (Vfs::new(vec![pack.clone(), live.clone()]), 7, 4, &b"li"[..]),
        (Vfs::new(vec![live, pack]), 4, 7, &b"ar"[..]),
    ] {
        // Both files contain the requested range. Only the winning length is valid.
        assert_eq!(
            vfs.read_range_exact_measured("a", 0..2, lower_len)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            vfs.read_range_exact_measured("a", 0..2, winner_len)?.bytes,
            expected
        );
    }
    Ok(())
}

#[test]
fn failed_repack_keeps_published_snapshot() -> io::Result<()> {
    let temp = tempdir()?;
    let src = temp.path().join("source");
    fs::create_dir(&src)?;
    fs::write(src.join("a"), b"one")?;
    let out = temp.path().join("out");
    publish(&loose(&src)?, &out)?;
    let old = packed(&out)?;
    let index = fs::read(out.join("active.idx"))?;
    // A missing referenced shard makes this source unusable *after* key enumeration.
    let bad_src = temp.path().join("bad-source");
    fs::create_dir(&bad_src)?;
    fs::write(bad_src.join("z"), b"missing")?;
    let bad_out = temp.path().join("bad-pack");
    publish(&loose(&bad_src)?, &bad_out)?;
    let mounts = Vfs::new(vec![Mount::loose(&src)?, Mount::packed(&bad_out)?]);
    fs::remove_file(&shards(&bad_out)?[0])?;
    fs::write(src.join("a"), b"edited")?;
    assert!(publish(&mounts, &out).is_err());
    assert_eq!(index, fs::read(out.join("active.idx"))?);
    assert_eq!(packed(&out)?.read("a")?, b"one");
    assert_eq!(old.read("a")?, b"one");
    Ok(())
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn interrupted_repack_keeps_published_snapshot() -> io::Result<()> {
    let temp = tempdir()?;
    let src = temp.path().join("source");
    let out = temp.path().join("pack");
    let control = temp.path().join("control");
    fs::create_dir(&src)?;
    let before: [(&str, &[u8]); 3] = [
        ("changed", b"original"),
        ("dropped", b"retired"),
        ("retained", b"unchanged"),
    ];
    let after: [(&str, &[u8]); 3] = [
        ("added", b"introduced"),
        ("changed", b"edited"),
        ("retained", b"unchanged"),
    ];
    let cli = |command: &str, destination: &Path| {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_mundus-pack"));
        cli.arg(command).arg(&src).arg(destination);
        cli
    };
    let assert_snapshot = |vfs: &Vfs, files: &[(&str, &[u8])]| -> io::Result<()> {
        let keys: Vec<_> = files.iter().map(|(key, _)| *key).collect();
        assert_eq!(vfs.keys()?, keys);
        for &(key, bytes) in files {
            assert_eq!(vfs.read(key)?, bytes, "{key}");
        }
        Ok(())
    };

    for (key, bytes) in before {
        fs::write(src.join(key), bytes)?;
    }
    assert!(cli("pack", &out).status()?.success());
    assert!(cli("pack", &control).status()?.success());
    let old = packed(&out)?;
    let active = out.join("active.idx");
    let old_catalog = fs::read(&active)?;
    let original_shards = shards(&out)?;
    assert_eq!(original_shards.len(), 1);

    fs::remove_file(src.join("dropped"))?;
    for (key, bytes) in after {
        fs::write(src.join(key), bytes)?;
    }
    assert!(cli("repack", &control).status()?.success());
    let expected_catalog = fs::read(control.join("active.idx"))?;
    assert_ne!(old_catalog, expected_catalog);
    let expected_shards = shards(&control)?;
    assert_eq!(expected_shards.len(), 2);
    let new_shard = expected_shards
        .iter()
        .find(|path| path.file_name() != original_shards[0].file_name())
        .expect("control repack produced a new shard");
    let candidate_shard = out.join(new_shard.file_name().unwrap());
    // The candidate shard contains only the added and changed payloads.
    let expected_payload = b"introducededited";
    assert_eq!(fs::read(new_shard)?, expected_payload);

    let gate = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(out.join("catalog.lock"))?;
    gate.lock()?;
    // Drop the child before the gate on an early return or panic.
    let mut repack = KillOnDrop(cli("repack", &out).spawn()?);
    // The publisher promotes the shard before writing its temporary catalog.
    // Match the complete catalog from the control run before terminating it.
    let catalog_ready = || -> io::Result<bool> {
        if !candidate_shard.try_exists()? {
            return Ok(false);
        }
        for entry in fs::read_dir(&out)? {
            let entry = entry?;
            if entry.file_name() != "active.idx"
                && entry.metadata()?.len() == expected_catalog.len() as u64
                && fs::read(entry.path())? == expected_catalog
            {
                return Ok(true);
            }
        }
        Ok(false)
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !catalog_ready()? {
        assert_eq!(repack.0.try_wait()?, None, "repack exited before staging");
        assert!(
            Instant::now() < deadline,
            "repack did not stage its catalog"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fs::read(&candidate_shard)?, expected_payload);
    assert_eq!(
        fs::read(&active)?,
        old_catalog,
        "active catalog changed while the publish gate was held"
    );
    assert_snapshot(&old, &before)?;
    assert_eq!(
        repack.0.try_wait()?,
        None,
        "repack exited before interruption"
    );
    repack.0.kill()?;
    assert!(!repack.0.wait()?.success());
    drop(gate);

    assert_eq!(fs::read(&active)?, old_catalog);
    let after_interruption = packed(&out)?;
    assert_snapshot(&after_interruption, &before)?;
    let staged_shards = shards(&out)?;

    assert!(cli("repack", &out).status()?.success());
    assert_eq!(fs::read(&active)?, expected_catalog);
    assert_eq!(shards(&out)?, staged_shards);
    assert_snapshot(&packed(&out)?, &after)?;
    assert_snapshot(&old, &before)?;
    assert_snapshot(&after_interruption, &before)?;
    Ok(())
}

#[test]
fn rejects_alias_keys_and_invalid_catalogs() -> io::Result<()> {
    let temp = tempdir()?;
    let src = temp.path().join("source");
    fs::create_dir(&src)?;
    fs::write(src.join("a"), b"synthetic")?;
    let source = loose(&src)?;
    for key in [
        "", ".", "..", "/a", "a/", "a//b", "x/../a", r"x\a", "c:a", "CON", "nul.b", "com1.txt",
        "x.", "x ", "a:stream", "ALIAS~1", "a\0b",
    ] {
        assert_eq!(
            source.read(key).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{key}"
        );
    }
    let out = temp.path().join("pack");
    publish(&source, &out)?;
    let path = out.join("active.idx");
    let good = fs::read(&path)?;
    for mode in 0..6 {
        let mut bytes = good.clone();
        match mode {
            0 => {
                bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
                resign(&mut bytes);
            }
            1 => {
                bytes[22] = b'/';
                resign(&mut bytes);
            }
            2 => {
                bytes[24] ^= 1;
            }
            3 => {
                bytes.pop();
            }
            4 => {
                bytes.push(0);
            }
            5 => {
                bytes[55..63].fill(255);
                resign(&mut bytes);
            }
            _ => unreachable!(),
        }
        fs::write(&path, bytes)?;
        assert!(Mount::packed(&out).is_err(), "accepted corruption {mode}");
    }
    Ok(())
}

fn resign(bytes: &mut [u8]) {
    let n = bytes.len() - 32;
    let digest = blake3::hash(&bytes[..n]);
    bytes[n..].copy_from_slice(digest.as_bytes());
}

#[test]
fn addresses_beyond_four_gibibytes() -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let temp = tempdir()?;
    let src = temp.path().join("source");
    fs::create_dir(&src)?;
    fs::write(src.join("a"), b"payload")?;
    let out = temp.path().join("pack");
    publish(&loose(&src)?, &out)?;
    let address = (1u64 << 32) + 19;
    let path = out.join("active.idx");
    let mut bytes = fs::read(&path)?;
    // Move the indexed extent within a handcrafted sparse shard.
    bytes[55..63].copy_from_slice(&address.to_le_bytes());
    resign(&mut bytes);
    fs::write(path, bytes)?;
    let path = &shards(&out)?[0];
    #[cfg(windows)]
    assert!(
        Command::new("fsutil")
            .args(["sparse", "setflag"])
            .arg(path)
            .status()?
            .success()
    );
    let mut file = fs::OpenOptions::new().write(true).open(path)?;
    file.seek(SeekFrom::Start(address))?;
    file.write_all(b"payload")?;
    assert_eq!(packed(&out)?.read_range("a", 2..5)?, b"ylo");
    Ok(())
}

#[test]
fn conflicting_override_shape_is_an_error_on_both_backends() -> io::Result<()> {
    let temp = tempdir()?;
    let tree = temp.path().join("tree");
    let file = temp.path().join("file");
    let out = temp.path().join("pack");
    fs::create_dir_all(tree.join("mesh"))?;
    fs::create_dir(&file)?;
    fs::write(tree.join("mesh/0"), b"nested")?;
    fs::write(file.join("mesh"), b"file")?;
    for (low, high, key) in [(&tree, &file, "mesh/0"), (&file, &tree, "mesh")] {
        publish(&loose(high)?, &out)?;
        for top in [Mount::packed(&out)?, Mount::loose(high)?] {
            let vfs = Vfs::new(vec![Mount::loose(low)?, top]);
            assert_eq!(vfs.keys().unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                vfs.read(key).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(
                vfs.resource_fingerprint(key, u64::MAX).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(
                vfs.read("absent").unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
            assert_eq!(
                vfs.resource_fingerprint("absent", 0).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
    }
    #[cfg(windows)]
    {
        fs::write(file.join("UPPER"), b"unrepresentable")?;
        assert!(loose(&file)?.keys().is_err());
        assert!(loose(&file)?.read("upper").is_err());
        assert!(
            loose(&file)?
                .resource_fingerprint("upper", u64::MAX)
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn empty_subtrees_are_absent_for_loose_and_packed_overlays() -> io::Result<()> {
    let temp = tempdir()?;
    let low = temp.path().join("low");
    let high = temp.path().join("high");
    let out = temp.path().join("pack");
    fs::create_dir(&low)?;
    fs::write(low.join("mesh"), b"lower file")?;
    fs::create_dir_all(high.join("mesh/nested/empty"))?;
    fs::create_dir_all(high.join("invisible/also-empty"))?;
    publish(&loose(&high)?, &out)?;
    for top in [Mount::loose(&high)?, Mount::packed(&out)?] {
        let vfs = Vfs::new(vec![Mount::loose(&low)?, top]);
        assert_eq!(vfs.read("mesh")?, b"lower file");
        assert_eq!(vfs.resource_fingerprint("mesh", 10)?.fingerprint.len, 10);
        assert_eq!(vfs.keys()?, ["mesh"]);
        assert_eq!(
            vfs.read("invisible").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
    Ok(())
}

#[test]
fn simultaneous_publishers_replace_complete_catalogs() -> io::Result<()> {
    let temp = tempdir()?;
    let out = temp.path().join("pack");
    let mut generations = Vec::new();
    for name in ["first", "second", "third"] {
        let dir = temp.path().join(name);
        fs::create_dir(&dir)?;
        fs::write(dir.join("a"), name)?;
        fs::write(dir.join("b"), name)?;
        generations.push(loose(&dir)?);
    }
    publish(&generations[0], &out)?;
    let old = packed(&out)?;
    let gate = std::sync::Barrier::new(3);
    std::thread::scope(|scope| -> io::Result<()> {
        let mut writers = Vec::new();
        for src in &generations[1..] {
            let gate = &gate;
            let out = &out;
            writers.push(scope.spawn(move || {
                gate.wait();
                publish(src, out)
            }));
        }
        gate.wait();
        while writers.iter().any(|w| !w.is_finished()) {
            let view = packed(&out)
                .map_err(|e| io::Error::other(format!("open concurrent reader: {e}")))?;
            assert_eq!(view.read("a")?, view.read("b")?);
        }
        for writer in writers {
            writer
                .join()
                .unwrap()
                .map_err(|e| io::Error::other(format!("publish concurrent writer: {e}")))?;
        }
        Ok(())
    })?;
    assert_eq!(old.read("a")?, b"first");
    let new = packed(&out)?;
    assert!([b"second".as_slice(), b"third"].contains(&new.read("a")?.as_slice()));
    assert_eq!(new.read("a")?, new.read("b")?);
    Ok(())
}

#[test]
fn rejects_symlink_or_junction_and_loose_output_overlap() -> io::Result<()> {
    let temp = tempdir()?;
    let src = temp.path().join("source");
    let foreign = temp.path().join("foreign");
    fs::create_dir(&src)?;
    fs::create_dir(&foreign)?;
    fs::write(foreign.join("secret"), b"foreign")?;
    #[cfg(windows)]
    assert!(
        Command::new("cmd")
            .args(["/d", "/c", "mklink", "/j"])
            .arg(src.join("escape"))
            .arg(&foreign)
            .status()?
            .success()
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(&foreign, src.join("escape"))?;
    let source = loose(&src)?;
    assert!(source.read("escape/secret").is_err());
    assert!(source.keys().is_err());
    assert_eq!(
        publish(&source, &src.join("output/deep"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(!src.join("output").exists());
    let indirect = temp
        .path()
        .join("new")
        .join("..")
        .join("source")
        .join("output");
    assert_eq!(
        publish(&source, &indirect).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(!src.join("output").exists());
    assert!(!temp.path().join("new").exists());
    assert_eq!(
        publish(&loose(&foreign)?, &src.join("escape/new/output"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(!foreign.join("new").exists());
    Ok(())
}
