use std::{io, path::Path};

use crate::bounded_io;
use crate::large_read_counts::{allow_whole, record_whole, Site};

pub fn read_source(path: &Path) -> io::Result<String> {
    #[cfg(any(test, feature = "test-support"))]
    super::work_counters::SOURCE_READS.with(|count| count.set(count.get() + 1));
    if super::downloaded::is_hdl_path(path) {
        return super::downloaded::read_source(path);
    }
    if !bounded_io::skip_disclosure_active() {
        return bounded_io::read_to_string(path);
    }
    let mut reader = bounded_io::reader(path, None)?;
    allow_whole(Site::ParseSource, path, reader.size_at_open())?;
    let bytes = reader.append(Vec::new(), reader.size_at_open() as usize)?;
    let source = String::from_utf8(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    record_whole(Site::ParseSource, source.len());
    Ok(source)
}
