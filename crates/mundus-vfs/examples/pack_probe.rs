//! Reproducible warm independent mip/LOD reads. See README.md for commands.
use mundus_vfs::{Mount, Vfs, publish};
use std::{
    cell::Cell,
    env,
    fs::{self, File},
    hint::black_box,
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    rc::Rc,
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::FileOptions};

const KEYS: usize = 257;
const ROUNDS: usize = 16;

fn key(i: usize) -> String {
    let kind = if i.is_multiple_of(2) {
        "texture/mip"
    } else {
        "mesh/lod"
    };
    format!("assets/item-{}/{kind}/{}", i / 8, i % 8)
}

fn payload(i: usize) -> Vec<u8> {
    (0..(4096 << (i % 5)))
        .map(|j| ((i * 29 + j * 13) % 251) as u8)
        .collect()
}

fn prepare(root: &Path) -> io::Result<()> {
    fs::create_dir(root)?;
    let src = root.join("loose");
    for i in 0..KEYS {
        let path = src.join(key(i));
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, payload(i))?;
    }
    let vfs = Vfs::new(vec![Mount::loose(&src)?]);
    let start = Instant::now();
    let stats = publish(&vfs, &root.join("raw"))?;
    println!(
        "raw_publish_ms={:.3} {:?}",
        start.elapsed().as_secs_f64() * 1000.0,
        stats
    );
    let start = Instant::now();
    let mut zip = ZipWriter::new(BufWriter::new(File::create_new(root.join("store.zip"))?));
    let options = FileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .large_file(true);
    for key in vfs.keys()? {
        zip.start_file(&key, options)?;
        vfs.copy_to(&key, &mut zip)?;
    }
    let mut writer = zip.finish()?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    println!(
        "zip_publish_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.0
    );
    let start = Instant::now();
    let stats = publish(&vfs, &root.join("raw"))?;
    println!(
        "raw_no_change_ms={:.3} {stats:?}",
        start.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}

// Counts bytes returned by the OS file handle before buffering in the ZIP reader.
struct Counted {
    file: File,
    bytes: Rc<Cell<u64>>,
}
impl Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.bytes.set(self.bytes.get() + n as u64);
        Ok(n)
    }
}
impl Seek for Counted {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

enum Reader {
    Vfs(Vfs),
    Zip(ZipArchive<BufReader<Counted>>, Rc<Cell<u64>>),
}

impl Reader {
    fn open(mode: &str, root: &Path) -> io::Result<Self> {
        match mode {
            "raw" => Ok(Self::Vfs(Vfs::new(vec![Mount::packed(&root.join("raw"))?]))),
            "loose" => Ok(Self::Vfs(Vfs::new(vec![Mount::loose(
                &root.join("loose"),
            )?]))),
            "zip" => {
                let bytes = Rc::new(Cell::new(0));
                let file = Counted {
                    file: File::open(root.join("store.zip"))?,
                    bytes: bytes.clone(),
                };
                Ok(Self::Zip(ZipArchive::new(BufReader::new(file))?, bytes))
            }
            _ => Err(io::Error::other("expected loose, raw, or zip")),
        }
    }
    fn read(&mut self, key: &str) -> io::Result<(Vec<u8>, u64)> {
        match self {
            Self::Vfs(vfs) => {
                let data = vfs.read(key)?;
                // Full independent resource requests perform a read_exact of each byte.
                let size = data.len() as u64;
                Ok((data, size))
            }
            Self::Zip(zip, bytes) => {
                let before = bytes.get();
                let mut file = zip.by_name(key)?;
                let mut data = Vec::with_capacity(file.size() as usize);
                file.read_to_end(&mut data)?;
                Ok((data, bytes.get() - before))
            }
        }
    }
}

#[derive(Default)]
struct Sample {
    mount: Duration,
    elapsed: Duration,
    reads: Vec<Duration>,
    wanted: u64,
    io_bytes: u64,
}

fn probe(mode: &str, root: &Path, workers: usize) -> io::Result<()> {
    let keys: Vec<_> = (0..KEYS).map(key).collect();
    // Detect invalid input before spawning any barrier participants.
    let mut preflight = Reader::open(mode, root)?;
    for (i, key) in keys.iter().enumerate() {
        if preflight.read(key)?.0 != payload(i) {
            return Err(io::Error::other("corpus mismatch"));
        }
    }
    drop(preflight);
    let barrier = Barrier::new(workers);
    let mut samples = thread::scope(|scope| {
        let mut threads = Vec::new();
        for worker in 0..workers {
            let barrier = &barrier;
            let keys = &keys;
            threads.push(scope.spawn(move || -> io::Result<Sample> {
                let start = Instant::now();
                let mut reader = Reader::open(mode, root);
                let mount = start.elapsed();
                // Every worker must arrive, including one whose mount failed.
                barrier.wait();
                let reader = reader
                    .as_mut()
                    .map_err(|e| io::Error::new(e.kind(), e.to_string()))?;
                let start = Instant::now();
                let mut sample = Sample {
                    mount,
                    ..Sample::default()
                };
                for seq in (worker..KEYS * ROUNDS).step_by(workers) {
                    let key = &keys[(seq * 131 + 17) % KEYS];
                    let now = Instant::now();
                    let (data, io_bytes) = reader.read(key)?;
                    sample.reads.push(now.elapsed());
                    sample.wanted += data.len() as u64;
                    sample.io_bytes += io_bytes;
                    black_box(data);
                }
                sample.elapsed = start.elapsed();
                Ok(sample)
            }));
        }
        threads
            .into_iter()
            .map(|t| t.join().expect("probe worker panicked"))
            .collect::<io::Result<Vec<_>>>()
    })?;
    let elapsed = samples.iter().map(|s| s.elapsed).max().unwrap();
    let mount = samples.iter().map(|s| s.mount).max().unwrap();
    let wanted: u64 = samples.iter().map(|s| s.wanted).sum();
    let io_bytes: u64 = samples.iter().map(|s| s.io_bytes).sum();
    let mut reads: Vec<_> = samples.iter_mut().flat_map(|s| s.reads.drain(..)).collect();
    reads.sort_unstable();
    let us = |p: usize| reads[(reads.len() * p).div_ceil(100) - 1].as_secs_f64() * 1e6;
    println!(
        "mode={mode} workers={workers} requests={} mount_max_us={:.1} p50_us={:.1} p95_us={:.1} p99_us={:.1} requested_bytes={wanted} file_read_bytes={io_bytes} mib_s={:.1}",
        reads.len(),
        mount.as_secs_f64() * 1e6,
        us(50),
        us(95),
        us(99),
        wanted as f64 / 1048576.0 / elapsed.as_secs_f64()
    );
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage =
        || io::Error::other("usage: pack_probe prepare <new-dir> | loose|raw|zip <dir> <workers>");
    let mode = args.first().and_then(|s| s.to_str()).ok_or_else(usage)?;
    let root = Path::new(args.get(1).ok_or_else(usage)?);
    if mode == "prepare" && args.len() == 2 {
        return prepare(root);
    }
    let workers = args
        .get(2)
        .and_then(|s| s.to_str())
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0 && n <= KEYS)
        .ok_or_else(usage)?;
    if args.len() != 3 {
        return Err(usage());
    }
    probe(mode, root, workers)
}
