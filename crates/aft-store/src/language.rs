//! Language names as small ids.
//!
//! A checkout's state names the language of every file, and the whole process
//! uses only a few dozen names. Each name is kept once, for the life of the
//! process, and a record holds its number. Reading a name takes no lock.

use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::sync::{Mutex, OnceLock, PoisonError};

const CHUNK: usize = 256;

type Chunk = Box<[OnceLock<Box<str>>]>;

/// Every name by its number, less one; number 0 is the empty name. A chunk is
/// made when its first name is.
static NAMES: [OnceLock<Chunk>; 256] = [const { OnceLock::new() }; 256];
/// The number of every name.
static IDS: Mutex<Option<HashMap<&'static str, u16>>> = Mutex::new(None);

/// The name of a language; empty for a file that is not parsed. It reads as
/// its text.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct LanguageName(u16);

impl LanguageName {
    /// The language called `name`; `None` when the process already knows
    /// 65,535 other names.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        if name.is_empty() {
            return Some(Self::default());
        }
        let mut ids = IDS.lock().unwrap_or_else(PoisonError::into_inner);
        let ids = ids.get_or_insert_default();
        if let Some(id) = ids.get(name) {
            return Some(Self(*id));
        }
        let id = u16::try_from(ids.len() + 1).ok()?;
        let place = &NAMES[ids.len() / CHUNK]
            .get_or_init(|| (0..CHUNK).map(|_| OnceLock::new()).collect())[ids.len() % CHUNK];
        ids.insert(place.get_or_init(|| name.into()), id);
        Some(Self(id))
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        let Some(index) = usize::from(self.0).checked_sub(1) else {
            return "";
        };
        NAMES[index / CHUNK]
            .get()
            .and_then(|chunk| chunk[index % CHUNK].get())
            .expect("a number is given out after its name is kept")
    }
}

impl Deref for LanguageName {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Debug for LanguageName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for LanguageName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq<str> for LanguageName {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for LanguageName {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for LanguageName {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}

/// # Panics
///
/// When the process already knows 65,535 other names.
impl From<&str> for LanguageName {
    fn from(name: &str) -> Self {
        Self::named(name).expect("fewer than 65,536 language names")
    }
}

/// # Panics
///
/// When the process already knows 65,535 other names.
impl From<String> for LanguageName {
    fn from(name: String) -> Self {
        Self::from(name.as_str())
    }
}

crate::heap_bytes_none!(LanguageName);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_language_is_its_name() {
        assert_eq!(LanguageName::default(), "");
        assert_eq!(LanguageName::from(""), LanguageName::default());
        assert!(LanguageName::default().is_empty());
        // More names than one chunk holds, each made twice.
        let names = (0..600)
            .map(|index| format!("language {index}"))
            .collect::<Vec<_>>();
        let made = names
            .iter()
            .map(|name| LanguageName::from(name.as_str()))
            .collect::<Vec<_>>();
        for (name, language) in names.iter().zip(&made) {
            assert_eq!(language, name);
            assert_eq!(*language, LanguageName::from(name.clone()));
            assert_eq!(language.to_string(), *name);
        }
        assert_ne!(made[0], made[1]);
        assert_eq!(size_of::<LanguageName>(), 2);
    }
}
