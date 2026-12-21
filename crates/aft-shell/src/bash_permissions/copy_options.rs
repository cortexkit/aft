//! How `cp`, `mv`, `ln`, `install` and `rsync` split their words into
//! options, option values and operands.
//!
//! The tools read the same line differently. GNU's take options anywhere
//! before `--` (`cp -R a/. . -S bak` copies into `.`), accept a value
//! attached to its option (`-t.`, also at the end of a cluster: `-Rt.`)
//! and any unambiguous abbreviation of a long option (`--target-dir=.`,
//! `--rec`); under `POSIXLY_CORRECT` they stop at the first operand. The
//! BSD tools on macOS stop at the first operand and know other options.
//! rsync takes options after operands too. Each reading is returned, so a
//! caller can check every place the command may write.

/// Whether a long option takes a value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arg {
    No,
    /// `--name=value` or `--name value`.
    Required,
    /// Only `--name=value`.
    Optional,
}

use Arg::{No, Optional, Required};

struct Spec {
    /// Short options without a value, in the GNU tool.
    flags: &'static str,
    /// Short options that take a value (the rest of the word, else the next
    /// word), in the GNU tool.
    values: &'static str,
    /// The short option that names the target folder, if any.
    target: Option<char>,
    long: &'static [(&'static str, Arg)],
    /// Whether the tool reads an abbreviated long option (GNU
    /// `getopt_long`). Without it only exact names are known, since the
    /// full option set (and so which abbreviations are unambiguous) differs
    /// between versions.
    abbreviations: bool,
    /// Short options without a value in the BSD tool (macOS, FreeBSD).
    bsd_flags: &'static str,
    /// Short options that take a value in the BSD tool.
    bsd_values: &'static str,
    /// Whether the BSD tool reads the long options above; the BSD `cp`,
    /// `mv`, `ln` and `install` read none.
    bsd_long: bool,
}

const CP: Spec = Spec {
    flags: "abdfHilLnPpRrsTuvxZ",
    values: "St",
    target: Some('t'),
    long: &[
        ("archive", No),
        ("attributes-only", No),
        ("backup", Optional),
        ("copy-contents", No),
        ("debug", No),
        ("dereference", No),
        ("force", No),
        ("interactive", No),
        ("link", No),
        ("no-clobber", No),
        ("no-dereference", No),
        ("preserve", Optional),
        ("no-preserve", Required),
        ("parents", No),
        ("recursive", No),
        ("reflink", Optional),
        ("remove-destination", No),
        ("sparse", Required),
        ("strip-trailing-slashes", No),
        ("symbolic-link", No),
        ("suffix", Required),
        ("target-directory", Required),
        ("no-target-directory", No),
        ("update", Optional),
        ("verbose", No),
        ("keep-directory-symlink", No),
        ("one-file-system", No),
        ("context", Optional),
        ("help", No),
        ("version", No),
    ],
    abbreviations: true,
    bsd_flags: "HLPRrafilnpvxXcSsN",
    bsd_values: "",
    bsd_long: false,
};

const MV: Spec = Spec {
    flags: "bfinTuvZ",
    values: "St",
    target: Some('t'),
    long: &[
        ("backup", Optional),
        ("debug", No),
        ("exchange", No),
        ("force", No),
        ("interactive", No),
        ("no-clobber", No),
        ("no-copy", No),
        ("strip-trailing-slashes", No),
        ("suffix", Required),
        ("target-directory", Required),
        ("no-target-directory", No),
        ("update", Optional),
        ("verbose", No),
        ("context", No),
        ("help", No),
        ("version", No),
    ],
    abbreviations: true,
    bsd_flags: "fhinv",
    bsd_values: "",
    bsd_long: false,
};

const LN: Spec = Spec {
    flags: "bdfFiLnPrsTv",
    values: "St",
    target: Some('t'),
    long: &[
        ("backup", Optional),
        ("directory", No),
        ("force", No),
        ("interactive", No),
        ("logical", No),
        ("no-dereference", No),
        ("physical", No),
        ("relative", No),
        ("symbolic", No),
        ("suffix", Required),
        ("target-directory", Required),
        ("no-target-directory", No),
        ("verbose", No),
        ("help", No),
        ("version", No),
    ],
    abbreviations: true,
    bsd_flags: "FLPfhinsvw",
    bsd_values: "",
    bsd_long: false,
};

const INSTALL: Spec = Spec {
    flags: "bcCdDpsTvZ",
    values: "gmoSt",
    target: Some('t'),
    long: &[
        ("backup", Optional),
        ("compare", No),
        ("debug", No),
        ("directory", No),
        ("group", Required),
        ("mode", Required),
        ("owner", Required),
        ("preserve-timestamps", No),
        ("strip", No),
        ("strip-program", Required),
        ("suffix", Required),
        ("target-directory", Required),
        ("no-target-directory", No),
        ("verbose", No),
        ("preserve-context", No),
        ("context", Optional),
        ("help", No),
        ("version", No),
    ],
    abbreviations: true,
    // FreeBSD and macOS `install`: -B suffix, -D destdir, -f flags,
    // -g group, -h hash, -l linkflags, -M metalog, -m mode, -N dbdir,
    // -o owner, -T tags.
    bsd_flags: "bCcdpSsUv",
    bsd_values: "BDfghlMmNoT",
    bsd_long: false,
};

const RSYNC: Spec = Spec {
    flags: "vqcarRbudlLkKHpEAXogDtOJUNSxCyzPhnWiF04689smI",
    values: "BefTM@",
    target: None,
    long: &[
        ("info", Required),
        ("debug", Required),
        ("stderr", Required),
        ("backup-dir", Required),
        ("suffix", Required),
        ("rsh", Required),
        ("rsync-path", Required),
        ("chmod", Required),
        ("chown", Required),
        ("usermap", Required),
        ("groupmap", Required),
        ("timeout", Required),
        ("contimeout", Required),
        ("block-size", Required),
        ("max-delete", Required),
        ("max-size", Required),
        ("min-size", Required),
        ("max-alloc", Required),
        ("partial-dir", Required),
        ("compare-dest", Required),
        ("copy-dest", Required),
        ("link-dest", Required),
        ("temp-dir", Required),
        ("filter", Required),
        ("exclude", Required),
        ("exclude-from", Required),
        ("include", Required),
        ("include-from", Required),
        ("files-from", Required),
        ("address", Required),
        ("port", Required),
        ("sockopts", Required),
        ("out-format", Required),
        ("log-format", Required),
        ("log-file", Required),
        ("log-file-format", Required),
        ("password-file", Required),
        ("bwlimit", Required),
        ("stop-after", Required),
        ("time-limit", Required),
        ("stop-at", Required),
        ("write-batch", Required),
        ("only-write-batch", Required),
        ("read-batch", Required),
        ("protocol", Required),
        ("iconv", Required),
        ("checksum-seed", Required),
        ("checksum-choice", Required),
        ("cc", Required),
        ("compress-choice", Required),
        ("zc", Required),
        ("compress-level", Required),
        ("zl", Required),
        ("skip-compress", Required),
        ("modify-window", Required),
        ("outbuf", Required),
        ("remote-option", Required),
        ("early-input", Required),
        ("copy-as", Required),
        ("verbose", No),
        ("quiet", No),
        ("no-motd", No),
        ("checksum", No),
        ("archive", No),
        ("recursive", No),
        ("relative", No),
        ("no-implied-dirs", No),
        ("backup", No),
        ("update", No),
        ("inplace", No),
        ("append", No),
        ("append-verify", No),
        ("dirs", No),
        ("old-dirs", No),
        ("mkpath", No),
        ("links", No),
        ("copy-links", No),
        ("copy-unsafe-links", No),
        ("safe-links", No),
        ("munge-links", No),
        ("copy-dirlinks", No),
        ("keep-dirlinks", No),
        ("hard-links", No),
        ("perms", No),
        ("executability", No),
        ("acls", No),
        ("xattrs", No),
        ("owner", No),
        ("group", No),
        ("devices", No),
        ("copy-devices", No),
        ("write-devices", No),
        ("specials", No),
        ("times", No),
        ("atimes", No),
        ("open-noatime", No),
        ("crtimes", No),
        ("omit-dir-times", No),
        ("omit-link-times", No),
        ("super", No),
        ("fake-super", No),
        ("sparse", No),
        ("preallocate", No),
        ("dry-run", No),
        ("whole-file", No),
        ("one-file-system", No),
        ("existing", No),
        ("ignore-non-existing", No),
        ("ignore-existing", No),
        ("remove-source-files", No),
        ("delete", No),
        ("delete-before", No),
        ("delete-during", No),
        ("delete-delay", No),
        ("delete-after", No),
        ("delete-excluded", No),
        ("ignore-missing-args", No),
        ("delete-missing-args", No),
        ("ignore-errors", No),
        ("force", No),
        ("partial", No),
        ("delay-updates", No),
        ("prune-empty-dirs", No),
        ("numeric-ids", No),
        ("ignore-times", No),
        ("size-only", No),
        ("fuzzy", No),
        ("compress", No),
        ("cvs-exclude", No),
        ("from0", No),
        ("old-args", No),
        ("secluded-args", No),
        ("protect-args", No),
        ("trust-sender", No),
        ("stats", No),
        ("8-bit-output", No),
        ("human-readable", No),
        ("progress", No),
        ("itemize-changes", No),
        ("list-only", No),
        ("ipv4", No),
        ("ipv6", No),
        ("blocking-io", No),
        ("msgs2stderr", No),
        ("version", No),
        ("help", No),
    ],
    abbreviations: false,
    bsd_flags: "vqcarRbudlLkKHpEAXogDtOJUNSxCyzPhnWiF04689smI",
    bsd_values: "BefTM@",
    bsd_long: true,
};

fn spec(program: &str) -> Option<&'static Spec> {
    Some(match program {
        "cp" => &CP,
        "mv" => &MV,
        "ln" => &LN,
        "install" => &INSTALL,
        "rsync" => &RSYNC,
        _ => return None,
    })
}

/// The full name of the long option `name` (as written after `--`) of
/// `program`: the exact name, or the one option it abbreviates where the
/// tool reads abbreviations. `None` when the scan doesn't know it or it is
/// ambiguous.
pub(super) fn long_option(program: &str, name: &str) -> Option<&'static str> {
    long(spec(program)?, name).map(|(full, _)| full)
}

fn long(spec: &Spec, name: &str) -> Option<(&'static str, Arg)> {
    if let Some(&(full, arg)) = spec.long.iter().find(|(full, _)| *full == name) {
        return Some((full, arg));
    }
    // rsync negates an option without a value with `--no-`; the reading
    // notes such an option as `--no-`, which matches no option a caller
    // looks for.
    if !spec.abbreviations {
        let negated = name.strip_prefix("no-")?;
        let known = spec.long.contains(&(negated, No))
            || (negated.chars().count() == 1 && spec.flags.contains(negated));
        return known.then_some(("no-", No));
    }
    let mut candidates = spec.long.iter().filter(|(full, _)| full.starts_with(name));
    let first = candidates.next()?;
    (!name.is_empty() && candidates.next().is_none()).then_some(*first)
}

/// One way the program reads its words.
#[derive(Clone, PartialEq, Eq, Default)]
pub(super) struct Reading {
    /// The options given: `-x` for a short one, `--name` (the full name)
    /// for a long one.
    options: Vec<String>,
    /// The `-t` (`--target-directory`) folder; `None` inside when the word
    /// has an expansion.
    pub(super) folder: Option<Option<String>>,
    /// The reference directories rsync hardlinks files from.
    pub(super) link_destinations: Vec<Option<String>>,
    /// Named files, prefixes and working folders aside from the destination.
    pub(super) auxiliary_outputs: Vec<(&'static str, Option<String>)>,
    /// The operands; `None` for a word with an expansion.
    pub(super) operands: Vec<Option<String>>,
    /// Word positions in argv, before options and their values were removed.
    pub(super) last_operand: Option<usize>,
    pub(super) folder_word: Option<usize>,
}

impl Reading {
    /// Whether one of `options` (spelled as in [`Reading::options`]) is
    /// given.
    pub(super) fn has(&self, options: &[&str]) -> bool {
        self.options
            .iter()
            .any(|given| options.contains(&given.as_str()))
    }

    /// Where the command copies, moves or links to (the `-t` folder, else
    /// the last operand), with the operands it takes from; `None` when it
    /// has no operands.
    pub(super) fn split(&self) -> Option<(&Option<String>, &[Option<String>])> {
        match &self.folder {
            Some(folder) => Some((folder, &self.operands)),
            None => self.operands.split_last(),
        }
    }

    pub(super) fn destination_word(&self) -> Option<usize> {
        self.folder_word.or(self.last_operand)
    }
}

#[cfg(unix)]
pub(super) fn known_cp_long_option(name: &str) -> bool {
    CP.long.iter().any(|(option, _)| *option == name)
}

/// Every way `program` may read `words` (`None` for a word with an
/// expansion, read as an operand): GNU's, GNU's under `POSIXLY_CORRECT`,
/// and the BSD tool's, which refuses an option it doesn't know and then
/// does nothing. `None` when the scan doesn't know the program's options,
/// or GNU's reading has an option the scan doesn't know or one that lacks
/// its value: where the command writes is then unknown.
pub(super) fn readings(program: &str, words: &[Option<String>]) -> Option<Vec<Reading>> {
    let spec = spec(program)?;
    let mut readings: Vec<Reading> = Vec::new();
    for (permute, bsd) in [(true, false), (false, false), (false, true)] {
        let reading = match read(spec, words, permute, bsd, program == "rsync") {
            Some(reading) => reading,
            None if bsd => continue,
            None => return None,
        };
        if !readings.contains(&reading) {
            readings.push(reading);
        }
    }
    Some(readings)
}

/// A BSD-only option can invalidate the GNU write analysis without making
/// the BSD reading unavailable to the saved-program argument check.
#[cfg(unix)]
pub(super) fn bsd_cp_reading(words: &[Option<String>]) -> Option<Reading> {
    read(&CP, words, false, true, false)
}

/// One reading of `words`; `None` when the tool refuses them. `permute`
/// reads options after operands (GNU without `POSIXLY_CORRECT`, rsync).
/// `bsd` reads the BSD tool's options.
fn read(
    spec: &Spec,
    words: &[Option<String>],
    permute: bool,
    bsd: bool,
    rsync: bool,
) -> Option<Reading> {
    let (flags, values) = if bsd {
        (spec.bsd_flags, spec.bsd_values)
    } else {
        (spec.flags, spec.values)
    };
    let target = spec.target.filter(|_| !bsd);
    let mut reading = Reading::default();
    let mut ended = false;
    let mut words = words.iter().enumerate();
    while let Some((index, word)) = words.next() {
        let text = match word.as_deref() {
            Some(text) if !ended && text.starts_with('-') && text != "-" => text,
            _ => {
                reading.operands.push(word.clone());
                reading.last_operand = Some(index);
                ended |= !permute;
                continue;
            }
        };
        if text == "--" {
            ended = true;
            continue;
        }
        if let Some(name) = text.strip_prefix("--") {
            if bsd && !spec.bsd_long {
                return None;
            }
            let (name, value) = match name.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (name, None),
            };
            let (full, arg) = long(spec, name)?;
            let mut value_word = index;
            let given = match (arg, value) {
                (No, Some(_)) => return None,
                (No, None) => None,
                (Optional, value) => value.map(|value| Some(value.to_owned())),
                (Required, Some(value)) => Some(Some(value.to_owned())),
                (Required, None) => {
                    let (index, word) = words.next()?;
                    value_word = index;
                    Some(word.clone())
                }
            };
            if full == "target-directory" && !bsd {
                reading.folder = given;
                reading.folder_word = Some(value_word);
            } else if full == "link-dest" {
                reading.link_destinations.extend(given);
            } else if matches!(
                full,
                "log-file"
                    | "write-batch"
                    | "only-write-batch"
                    | "backup-dir"
                    | "partial-dir"
                    | "temp-dir"
            ) {
                reading
                    .auxiliary_outputs
                    .extend(given.map(|path| (full, path)));
            }
            reading.options.push(format!("--{full}"));
            continue;
        }
        for (offset, flag) in text.char_indices().skip(1) {
            if values.contains(flag) || target == Some(flag) {
                let rest = &text[offset + flag.len_utf8()..];
                let (value_word, value) = if rest.is_empty() {
                    let (index, word) = words.next()?;
                    (index, word.clone())
                } else {
                    (index, Some(rest.to_owned()))
                };
                if target == Some(flag) {
                    reading.folder = Some(value);
                    reading.folder_word = Some(value_word);
                } else if rsync && flag == 'T' {
                    reading.auxiliary_outputs.push(("temp-dir", value));
                }
                reading.options.push(format!("-{flag}"));
                break;
            }
            if !flags.contains(flag) {
                return None;
            }
            reading.options.push(format!("-{flag}"));
        }
    }
    Some(reading)
}
