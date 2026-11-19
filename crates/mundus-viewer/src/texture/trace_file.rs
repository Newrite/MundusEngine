use bevy::prelude::info_span;
use std::{
    fs::File,
    io::{self, IoSlice, Write},
    path::Path,
};

/// Sits beneath the CSV buffer so a zone represents a call to the file.
pub(super) struct TraceFile(File);

impl TraceFile {
    pub(super) fn create(path: impl AsRef<Path>) -> io::Result<Self> {
        File::create(path).map(Self)
    }
}

impl Write for TraceFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _zone =
            info_span!("streaming.texture.csv.write", requested_bytes = buf.len()).entered();
        self.0.write(buf)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let _zone = info_span!(
            "streaming.texture.csv.write_all",
            requested_bytes = buf.len()
        )
        .entered();
        self.0.write_all(buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        let _zone = info_span!(
            "streaming.texture.csv.write_vectored",
            requested_bytes = bufs.iter().fold(0usize, |n, b| n.saturating_add(b.len()))
        )
        .entered();
        self.0.write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        let _zone = info_span!("streaming.texture.csv.flush").entered();
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufWriter;

    fn fixture(file: &mut impl Write) -> io::Result<(usize, usize)> {
        let first = file.write(b"header")?;
        let second = file.write_vectored(&[IoSlice::new(b",id"), IoSlice::new(b",mip")])?;
        file.write_all(b"\n")?;
        let mut csv = BufWriter::new(file);
        for i in 0..1024 {
            writeln!(csv, "{i},paint-000006,1")?;
        }
        csv.flush()?;
        Ok((first, second))
    }

    #[test]
    fn csv_file_forwards_writes_and_errors() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let plain = dir.path().join("plain");
        let traced = dir.path().join("traced");
        assert_eq!(
            fixture(&mut File::create(&plain)?)?,
            fixture(&mut TraceFile::create(&traced)?)?
        );
        assert_eq!(std::fs::read(&plain)?, std::fs::read(&traced)?);
        let expected = File::open(&plain)?.write_all(b"x").unwrap_err();
        let actual = TraceFile(File::open(traced)?).write_all(b"x").unwrap_err();
        assert_eq!(actual.kind(), expected.kind());
        Ok(())
    }
}
