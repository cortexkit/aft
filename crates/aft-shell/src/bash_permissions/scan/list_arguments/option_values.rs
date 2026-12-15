use super::indirect_reads::{program_family, short_values, BSD_TAR_SHORT_VALUES};
use super::option_key;

pub(super) enum Driver {
    Clang,
    Compiler,
    Linker,
}

impl Driver {
    pub(super) fn for_program(program: &str) -> Option<Self> {
        // Installs can add a target prefix or a version suffix, including
        // on the canonical executable behind a link named cc or clang.
        let name = program.rsplit_once('-').map_or(program, |(name, version)| {
            if version.starts_with(|c: char| c.is_ascii_digit())
                && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            {
                name
            } else {
                program
            }
        });
        let matches = |family: &[&str]| {
            family.iter().any(|base| {
                name.strip_suffix(base)
                    .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('-'))
            })
        };
        if matches(&["clang", "clang++", "clang-cl"]) {
            Some(Self::Clang)
        } else if matches(&["c++", "cc", "g++", "gcc"]) {
            Some(Self::Compiler)
        } else if matches(&[
            "ld", "ld.bfd", "ld.gold", "ld.lld", "ld64", "ld64.lld", "lld", "lld-link", "mold",
        ]) {
            Some(Self::Linker)
        } else {
            None
        }
    }

    pub(super) fn uses_config(&self, word: &str) -> bool {
        matches!(self, Self::Clang)
            && word.strip_prefix("--").is_some_and(|option| {
                let name = option.split_once('=').map_or(option, |(name, _)| name);
                !name.is_empty() && "config".starts_with(name)
            })
    }

    pub(super) fn forwarded_response_files(&self, word: &str, mut check: impl FnMut(&str, bool)) {
        let Some(arguments) = word.strip_prefix("-Wl,") else {
            return;
        };
        if matches!(self, Self::Linker) {
            return;
        }
        let mut previous = "";
        for argument in arguments.split(',') {
            if let Some(value) = argument.strip_prefix('@') {
                // In these Mach-O path options, the @ forms are loader
                // placeholders, not names of missing response files. Still
                // check a real file under the same name for other linkers.
                let loader_path = matches!(previous, "-rpath" | "-install_name")
                    && ["executable_path/", "loader_path/", "rpath/"]
                        .iter()
                        .any(|prefix| value.starts_with(prefix));
                check(value, !loader_path);
            }
            previous = argument;
        }
    }
}

pub(super) fn attached(program: &str, short: &str, mut check: impl FnMut(&str)) {
    let family = program_family(program);
    if let Some(values) = short.strip_prefix("Wl,") {
        // A compiler driver passes each of these comma-delimited arguments
        // separately to the linker. The slash inside one is not a delimiter.
        for value in values.split(',') {
            check(
                value
                    .strip_prefix('-')
                    .and_then(named_value)
                    .unwrap_or(value),
            );
        }
    } else if let Some(value) = named_value(short) {
        check(value);
    } else if let Some(values) = short_values(family) {
        if let Some(value) = bundled_value(short, values) {
            check(value);
        }
        // GNU and BSD tar disagree about which letters take a value.
        if matches!(program, "tar" | "bsdtar") {
            if let Some(value) = bundled_value(short, BSD_TAR_SHORT_VALUES) {
                check(value);
            }
        }
    } else if let Some(value) = attached_without_separator(short) {
        check(value);
    }
}

fn bundled_value<'a>(short: &'a str, value_letters: &str) -> Option<&'a str> {
    // The first option taking a value consumes the rest of the bundle.
    let (at, flag) = short
        .char_indices()
        .find(|(_, flag)| value_letters.contains(*flag))?;
    Some(&short[at + flag.len_utf8()..])
}

fn named_value(short: &str) -> Option<&str> {
    let (key, value) = short.split_once(['=', ':'])?;
    option_key(key).then_some(value)
}

fn attached_without_separator(short: &str) -> Option<&str> {
    // Multi-letter compiler options can also be forwarded by build tools.
    // Match the longest applicable spelling before the single-letter form.
    for option in [
        "iwithprefixbefore",
        "iwithprefix",
        "include-pch",
        "iframework",
        "idirafter",
        "isysroot",
        "isystem",
        "imacros",
        "include",
        "iprefix",
        "iquote",
        "MF",
        "MJ",
    ] {
        if let Some(value) = short.strip_prefix(option) {
            return Some(value);
        }
    }
    // For an attached single-letter option, keep the whole value. In
    // -Isrc/include it starts at src, not at the slash before include.
    let first = short.chars().next()?.is_ascii_alphabetic();
    first.then(|| &short[1..])
}
