use mundus_vfs::{RangeRead, Vfs};
use std::{io, ops::Range};

#[derive(Clone, Copy)]
pub struct Budgets {
    pub gpu_bytes: u64,
    pub read_bytes: u64,
}
impl Default for Budgets {
    fn default() -> Self {
        Self {
            gpu_bytes: 64 << 20,
            read_bytes: 16 << 20,
        }
    }
}

/// Execute only the admitted logical range, measuring all physical VFS
/// integrity reads against the reservation made before the task was started.
pub fn read_range(
    vfs: &Vfs,
    key: &str,
    range: Range<u64>,
    len: u64,
    read_bound: u64,
) -> io::Result<RangeRead> {
    if vfs.resource_len(key)? != len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{key}: unexpected payload size"),
        ));
    }
    let bytes = range.end - range.start;
    let read = vfs.read_range_measured(key, range)?;
    if read.bytes.len() as u64 != bytes || read.payload_bytes_read > read_bound {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{key}: invalid range accounting"),
        ));
    }
    Ok(read)
}
