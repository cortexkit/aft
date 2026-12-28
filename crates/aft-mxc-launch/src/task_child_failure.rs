use std::io::{self, Read};

pub(crate) const UNAVAILABLE_EXIT: i32 = 78;

// Version 1: the shell could not be created, followed by its Win32 error.
const SHELL_START: u8 = 1;

pub(crate) fn report(error: &io::Error) -> [u8; 5] {
    let [a, b, c, d] = error.raw_os_error().unwrap_or_default().to_le_bytes();
    [SHELL_START, a, b, c, d]
}

pub(crate) fn reported_failure(code: i32, source: Option<impl Read>) -> Option<[u8; 5]> {
    if code != UNAVAILABLE_EXIT {
        return None;
    }
    let mut record = Vec::new();
    source?.take(6).read_to_end(&mut record).ok()?;
    let &[SHELL_START, a, b, c, d] = record.as_slice() else {
        return None;
    };
    Some([SHELL_START, a, b, c, d])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_child_failure_requires_exact_record_and_unavailable_exit() {
        let denied = report(&io::Error::from_raw_os_error(5));
        assert_eq!(denied, [1, 5, 0, 0, 0]);
        assert_eq!(reported_failure(78, Some(denied.as_slice())), Some(denied));
        assert_eq!(reported_failure(78, Some(b"".as_slice())), None);
        assert_eq!(reported_failure(78, Option::<&[u8]>::None), None);
        assert_eq!(reported_failure(0, Some(denied.as_slice())), None);
        assert_eq!(reported_failure(78, Some(&denied[..4])), None);
        assert_eq!(reported_failure(78, Some(&[1, 5, 0, 0, 0, 0][..])), None);
        assert_eq!(reported_failure(78, Some(&[2, 5, 0, 0, 0][..])), None);
        assert_eq!(
            reported_failure(78, Some(b"Access denied\x1b[31m".as_slice())),
            None
        );
    }
}
