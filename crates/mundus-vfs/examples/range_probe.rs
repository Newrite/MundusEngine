//! Warm VFS subresource A/B. See the crate README for the measurement protocol.
use mundus_vfs::{Mount, RangeRead, Vfs, publish};
use std::{
    env, fs,
    hint::black_box,
    io,
    ops::Range,
    path::Path,
    thread,
    time::{Duration, Instant},
};

const KEYS: usize = 4096;
const RESOURCE_BYTES: u64 = 192 * 1024;
const ROUNDS: usize = 4;
const CHANGED_ASSET: usize = KEYS / 2;

#[derive(Clone, Copy)]
struct Request {
    asset: usize,
    kind: usize,
}

impl Request {
    fn range(self) -> Range<u64> {
        let jitter = (self.asset as u64 * 467) % 1024;
        let (offset, length) = [(52 * 1024, 24 * 1024), (136 * 1024, 8 * 1024)][self.kind];
        offset + jitter..offset + jitter + length
    }

    fn check(self, vfs: &Vfs, keys: &[String], packed: bool, revision: u8) -> io::Result<()> {
        let range = self.range();
        let expected = if packed {
            [128, 64][self.kind] * 1024
        } else {
            range.end - range.start
        };
        let read = vfs.read_range_measured(&keys[self.asset], range.clone())?;
        let payload = payload(self.asset, revision);
        if read.payload_bytes_read != expected
            || read.bytes != payload[range.start as usize..range.end as usize]
        {
            return Err(io::Error::other(format!(
                "range or payload count mismatch for {}",
                keys[self.asset]
            )));
        }
        Ok(())
    }
}

fn keys() -> Vec<String> {
    (0..KEYS)
        .map(|asset| {
            let extension = if asset % 2 == 0 { "texture" } else { "mesh" };
            format!("assets/{:03}/asset-{asset:04}.{extension}", asset / 64)
        })
        .collect()
}

fn payload(asset: usize, revision: u8) -> Vec<u8> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mundus-vfs-range-probe-v1");
    hasher.update(&(asset as u64).to_le_bytes());
    hasher.update(&[revision]);
    let mut bytes = vec![0; RESOURCE_BYTES as usize];
    hasher.finalize_xof().fill(&mut bytes);
    bytes
}

fn write_asset(root: &Path, key: &str, asset: usize, revision: u8) -> io::Result<()> {
    let path = root.join(key);
    fs::create_dir_all(path.parent().expect("asset key has a directory"))?;
    fs::write(path, payload(asset, revision))
}

fn prepare(root: &Path) -> io::Result<()> {
    fs::create_dir(root)?;
    let loose = root.join("loose");
    let raw = root.join("raw");
    let start = Instant::now();
    for (asset, key) in keys().iter().enumerate() {
        write_asset(&loose, key, asset, 0)?;
    }
    println!(
        "source_bytes={} generate_ms={:.3}",
        RESOURCE_BYTES * KEYS as u64,
        ms(start.elapsed())
    );

    let source = Vfs::new(vec![Mount::loose(&loose)?]);
    let start = Instant::now();
    let stats = publish(&source, &raw)?;
    println!("raw_publish_ms={:.3} {stats:?}", ms(start.elapsed()));
    assert_eq!(stats.written_entries, KEYS);
    assert_eq!(stats.written_bytes, RESOURCE_BYTES * KEYS as u64);

    let start = Instant::now();
    let stats = publish(&source, &raw)?;
    println!("raw_no_change_ms={:.3} {stats:?}", ms(start.elapsed()));
    assert_eq!(stats.reused_entries, KEYS);
    assert_eq!(stats.written_bytes, 0);
    assert_eq!(stats.new_shards, 0);
    Ok(())
}

fn repack(root: &Path) -> io::Result<()> {
    let loose = root.join("loose");
    let raw = root.join("raw");
    let overlay = root.join("changed");
    let keys = keys();
    let asset = CHANGED_ASSET;
    let old = Vfs::new(vec![Mount::packed(&raw)?]);
    for kind in 0..2 {
        Request { asset, kind }.check(&old, &keys, true, 0)?;
    }

    fs::create_dir(&overlay)?;
    write_asset(&overlay, &keys[asset], asset, 1)?;
    let source = Vfs::new(vec![Mount::loose(&loose)?, Mount::loose(&overlay)?]);
    let start = Instant::now();
    let stats = publish(&source, &raw)?;
    println!("raw_one_change_ms={:.3} {stats:?}", ms(start.elapsed()));
    assert_eq!(stats.reused_entries, KEYS - 1);
    assert_eq!(stats.written_entries, 1);
    assert_eq!(stats.written_bytes, RESOURCE_BYTES);

    let new = Vfs::new(vec![Mount::packed(&raw)?]);
    for kind in 0..2 {
        let changed = Request { asset, kind };
        changed.check(&old, &keys, true, 0)?;
        changed.check(&new, &keys, true, 1)?;
        changed.check(&source, &keys, false, 1)?;
        Request {
            asset: asset + 1,
            kind,
        }
        .check(&new, &keys, true, 0)?;
    }
    println!("checked_old_snapshot_new_snapshot_and_loose_override=true");
    Ok(())
}

fn plan() -> Vec<Request> {
    let per_round = KEYS * 2;
    let mut requests = Vec::with_capacity(per_round * ROUNDS);
    let mut seed = 0x5f47_4bca_1234_1029u64;
    for round in 0..ROUNDS {
        requests.extend((0..per_round).map(|id| Request {
            asset: id / 2,
            kind: id % 2,
        }));
        let current = &mut requests[round * per_round..];
        for i in (1..current.len()).rev() {
            // Xorshift64, deterministically permuted anew each round.
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            current.swap(i, (seed % (i as u64 + 1)) as usize);
        }
    }
    requests
}

#[derive(Default)]
struct Samples {
    latencies: Vec<Duration>,
    requested: u64,
    payload_read: u64,
}

fn run_worker(vfs: &Vfs, keys: &[String], requests: &[Request]) -> io::Result<[Samples; 2]> {
    let mut samples: [Samples; 2] = std::array::from_fn(|_| Samples::default());
    for request in requests {
        let start = Instant::now();
        let RangeRead {
            bytes,
            payload_bytes_read,
        } = vfs.read_range_measured(&keys[request.asset], request.range())?;
        let sample = &mut samples[request.kind];
        sample.latencies.push(start.elapsed());
        sample.requested += bytes.len() as u64;
        sample.payload_read += payload_bytes_read;
        black_box(bytes);
    }
    Ok(samples)
}

fn probe(mode: &str, root: &Path, workers: usize) -> io::Result<()> {
    let start = Instant::now();
    let mount = match mode {
        "raw" => Mount::packed(&root.join("raw"))?,
        "loose" => Mount::loose(&root.join("loose"))?,
        _ => return Err(io::Error::other("expected loose or raw")),
    };
    let vfs = Vfs::new(vec![mount]);
    let mount_time = start.elapsed();
    let start = Instant::now();
    let keys = keys();
    let requests = plan();
    let planning = start.elapsed();
    let start = Instant::now();
    let mut verified = 0;
    for request in &requests[..KEYS * 2] {
        if request.asset.is_multiple_of(257) || request.asset == CHANGED_ASSET {
            request.check(&vfs, &keys, mode == "raw", 0)?;
            verified += 1;
        } else {
            black_box(vfs.read_range_measured(&keys[request.asset], request.range())?);
        }
    }
    let warmup = start.elapsed();

    let start = Instant::now();
    let (samples, launch) = thread::scope(|scope| {
        let mut threads = Vec::with_capacity(workers);
        for worker in 0..workers {
            let first = worker * requests.len() / workers;
            let end = (worker + 1) * requests.len() / workers;
            let (vfs, keys, requests) = (&vfs, keys.as_slice(), &requests[first..end]);
            threads.push(scope.spawn(move || run_worker(vfs, keys, requests)));
        }
        let launch = start.elapsed();
        let samples = threads
            .into_iter()
            .map(|worker| worker.join().expect("VFS range probe worker panicked"))
            .collect::<io::Result<Vec<_>>>()?;
        Ok::<_, io::Error>((samples, launch))
    })?;
    let elapsed = start.elapsed();
    println!(
        "mode={mode} workers={workers} keys={KEYS} rounds={ROUNDS} verified={verified} mount_us={:.1} plan_us={:.1} warmup_ms={:.3} launch_us={:.1} timed_wall_ms={:.3}",
        us(mount_time),
        us(planning),
        ms(warmup),
        us(launch),
        ms(elapsed)
    );

    let mut sizes: [Samples; 2] = std::array::from_fn(|_| Samples::default());
    for worker in samples {
        for (size, mut sample) in sizes.iter_mut().zip(worker) {
            size.latencies.append(&mut sample.latencies);
            size.requested += sample.requested;
            size.payload_read += sample.payload_read;
        }
    }
    let total = Samples {
        latencies: sizes
            .iter()
            .flat_map(|s| s.latencies.iter().copied())
            .collect(),
        requested: sizes.iter().map(|s| s.requested).sum(),
        payload_read: sizes.iter().map(|s| s.payload_read).sum(),
    };
    report("all", total, elapsed);
    for (label, sample) in ["24kib_straddling", "8kib_contained"]
        .into_iter()
        .zip(sizes)
    {
        report(label, sample, elapsed);
    }
    Ok(())
}

fn us(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

fn report(label: &str, mut samples: Samples, elapsed: Duration) {
    samples.latencies.sort_unstable();
    let count = samples.latencies.len();
    let percentile = |p: usize| us(samples.latencies[(count * p).div_ceil(100) - 1]);
    println!(
        "range={label} requests={count} p50_us={:.1} p95_us={:.1} p99_us={:.1} requested_bytes={} file_read_bytes={} mib_s={:.1}",
        percentile(50),
        percentile(95),
        percentile(99),
        samples.requested,
        samples.payload_read,
        samples.requested as f64 / 1048576.0 / elapsed.as_secs_f64()
    );
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage =
        || io::Error::other("usage: range_probe prepare|repack <dir> | loose|raw <dir> <workers>");
    let mode = args
        .first()
        .and_then(|value| value.to_str())
        .ok_or_else(usage)?;
    let root = Path::new(args.get(1).ok_or_else(usage)?);
    match (mode, args.len()) {
        ("prepare", 2) => prepare(root),
        ("repack", 2) => repack(root),
        ("loose" | "raw", 3) => {
            let workers = args[2]
                .to_str()
                .and_then(|value| value.parse().ok())
                .filter(|workers| {
                    (1..=thread::available_parallelism().map_or(1, usize::from)).contains(workers)
                })
                .ok_or_else(usage)?;
            probe(mode, root, workers)
        }
        _ => Err(usage()),
    }
}
