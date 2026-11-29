//! Rusqlite 0.43 dropped implicit `u64` and `usize` conversions. Convert through
//! SQLite's signed INTEGER with range checks so values cannot silently wrap.

use rusqlite::{Error, Result, Row};

pub fn bind_u64(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|err| Error::ToSqlConversionFailure(Box::new(err)))
}

pub fn bind_usize(value: usize) -> Result<i64> {
    i64::try_from(value).map_err(|err| Error::ToSqlConversionFailure(Box::new(err)))
}

pub fn read_u64(row: &Row<'_>, index: usize) -> Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| Error::IntegralValueOutOfRange(index, value))
}

pub fn read_usize(row: &Row<'_>, index: usize) -> Result<usize> {
    let value: i64 = row.get(index)?;
    usize::try_from(value).map_err(|_| Error::IntegralValueOutOfRange(index, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn rejects_unsigned_values_outside_sqlite_integer_range() {
        let max = u64::try_from(i64::MAX).unwrap();
        assert_eq!(bind_u64(max).unwrap(), i64::MAX);
        assert!(matches!(
            bind_u64(max + 1),
            Err(Error::ToSqlConversionFailure(_))
        ));
        if let Ok(overflow) = usize::try_from(max + 1) {
            assert!(matches!(
                bind_usize(overflow),
                Err(Error::ToSqlConversionFailure(_))
            ));
        }

        let conn = Connection::open_in_memory().unwrap();
        conn.query_row("SELECT 0, -1", [], |row| {
            assert_eq!(read_u64(row, 0)?, 0);
            assert_eq!(read_usize(row, 0)?, 0);
            assert_eq!(read_u64(row, 1), Err(Error::IntegralValueOutOfRange(1, -1)));
            assert_eq!(
                read_usize(row, 1),
                Err(Error::IntegralValueOutOfRange(1, -1))
            );
            Ok(())
        })
        .unwrap();
        if usize::try_from(i64::MAX).is_err() {
            assert_eq!(
                conn.query_row("SELECT ?1", [i64::MAX], |row| read_usize(row, 0)),
                Err(Error::IntegralValueOutOfRange(0, i64::MAX))
            );
        }
    }

    #[test]
    fn bundled_sqlite_has_wal_reset_fix() {
        let conn = Connection::open_in_memory().unwrap();
        let version: String = conn
            .query_row("SELECT sqlite_version()", [], |row| row.get(0))
            .unwrap();
        let parts: Vec<u32> = version
            .split('.')
            .map(|part| part.parse().unwrap())
            .collect();
        assert!(
            parts.len() == 3 && parts.as_slice() >= &[3, 51, 3],
            "SQLite {version} predates the WAL-reset fix"
        );
    }
}
