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

/// Read the admitted logical range and check VFS payload bytes, including packed
/// integrity blocks, against the reservation made before starting the task.
pub fn read_range(
    vfs: &Vfs,
    key: &str,
    range: Range<u64>,
    len: u64,
    read_bound: u64,
) -> io::Result<RangeRead> {
    let read = vfs.read_range_exact_measured(key, range.clone(), len)?;
    let bytes = range.end - range.start;
    if read.bytes.len() as u64 != bytes || read.payload_bytes_read > read_bound {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{key}: invalid range accounting"),
        ));
    }
    Ok(read)
}
