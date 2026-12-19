use std::io::{self, Read, Write};

const ACCESS_VIOLATION: i32 = 0xc000_0005u32 as i32;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Output {
    Unobserved,
    Empty,
    Bytes,
    Started,
}

pub(crate) struct Attempt {
    pub(crate) code: i32,
    // Recorded only when both pipes were captured and no stdin was forwarded.
    pub(crate) output: Option<(Output, Output)>,
}

pub(crate) fn once<E>(
    marked_bash: bool,
    mut launch: impl FnMut() -> Result<Attempt, E>,
    cancellation_possible: impl FnOnce() -> bool,
    on_retry: impl FnOnce(),
) -> Result<i32, E> {
    let first = launch()?;
    if marked_bash
        && first.code == ACCESS_VIOLATION
        && first.output == Some((Output::Empty, Output::Empty))
        && !cancellation_possible()
    {
        on_retry();
        return Ok(launch()?.code);
    }
    Ok(first.code)
}

pub(crate) fn copy_output(
    source: Option<impl Read>,
    mut destination: impl Write,
    marker: Option<&str>,
) -> io::Result<Output> {
    let Some(mut source) = source else {
        return Ok(Output::Unobserved);
    };
    let mut marker = marker.map(str::as_bytes).filter(|bytes| !bytes.is_empty());
    let mut output = Output::Empty;
    let mut pending = 0;
    let mut buffer = vec![0; 8192 + marker.map_or(0, <[u8]>::len)];
    loop {
        let count = match source.read(&mut buffer[pending..]) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if output == Output::Empty {
            output = Output::Bytes;
        }
        let bytes = &buffer[..pending + count];
        if let Some(frame) = marker {
            if let Some(start) = bytes
                .windows(frame.len())
                .position(|window| window == frame)
            {
                destination.write_all(&bytes[..start])?;
                destination.write_all(&bytes[start + frame.len()..])?;
                marker = None;
                pending = 0;
                output = Output::Started;
            } else {
                // Keep only a suffix that could complete a frame on the next
                // read. Startup diagnostics and false matches pass through.
                pending = (1..frame.len().min(bytes.len() + 1))
                    .rev()
                    .find(|&len| bytes.ends_with(&frame[..len]))
                    .unwrap_or(0);
                let end = bytes.len();
                destination.write_all(&bytes[..end - pending])?;
                buffer.copy_within(end - pending..end, 0);
            }
        } else {
            destination.write_all(bytes)?;
        }
        destination.flush()?;
    }
    if pending > 0 {
        destination.write_all(&buffer[..pending])?;
        destination.flush()?;
    }
    Ok(output)
}

#[cfg(test)]
#[path = "startup_retry_tests.rs"]
mod tests;
