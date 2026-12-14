//! Files that common writers outside the other tables write through an
//! operand or an output option: `shuf -o`, `ssh-keygen`'s keys,
//! certificates and signatures, `gpg`'s outputs, BSD `base64 -o`,
//! `plutil`, `ditto`, `sqlite3`'s database, `fallocate`, `mknod`, `ar`'s
//! archive and extraction folder, `ld -o`, `strip`, `objcopy`, `rename`,
//! `setfacl`, `xattr -w`, `codesign`, `textutil`, `sips`, `say -o`,
//! `hdiutil`'s images, `install_name_tool` and `screencapture`. (`chgrp`
//! is a file command in `scan`, like `chown`.)

use super::file_writes::operands;
use super::{literal_start, option_words, read_word, write_options, FolderWord, Found, Spec};
use crate::bash_parse::decode_literal_word;

/// The files `head words…` (its words as written) writes.
pub(super) fn written_paths(head: &str, words: &[&str]) -> Vec<FolderWord> {
    match head {
        "shuf" | "gshuf" => write_options(
            &Spec {
                short: "o",
                long: &["output"],
                values: "in",
                long_values: &["input-range", "head-count", "random-source"],
                bundles: true,
                abbreviate: true,
                ..Spec::default()
            },
            words,
        ),
        "ssh-keygen" => ssh_keygen(words),
        "gpg" | "gpg2" => gpg(words),
        // BSD base64 writes `-o FILE`; GNU base64 has no such option.
        "base64" | "gbase64" => write_options(
            &Spec {
                short: "o",
                long: &["output"],
                values: "biw",
                long_values: &["break", "input", "wrap"],
                bundles: true,
                abbreviate: true,
                ..Spec::default()
            },
            words,
        ),
        "plutil" => plutil(words),
        // `ditto SOURCE… DESTINATION` (also with `-c` or `-x`, where the
        // last operand is the archive or the folder it fills).
        "ditto" => last(operands(
            &Spec {
                long_values: &["arch", "bom", "zlibCompressionLevel", "password"],
                ..Spec::default()
            },
            words,
        )),
        "sqlite3" => sqlite(words),
        "fallocate" => raw_words(&operands(
            &Spec {
                values: "lo",
                long_values: &["length", "offset"],
                bundles: true,
                abbreviate: true,
                ..Spec::default()
            },
            words,
        )),
        "mknod" | "gmknod" => first(operands(
            &Spec {
                values: "m",
                long_values: &["mode"],
                bundles: true,
                abbreviate: true,
                ..Spec::default()
            },
            words,
        )),
        "ar" | "gar" | "llvm-ar" => ar(words),
        "ld" | "ld.bfd" | "ld.gold" | "ld.lld" | "ld64" | "ld64.lld" | "gld" => linker(head, words),
        "strip" | "gstrip" | "llvm-strip" => strip(words),
        "objcopy" | "gobjcopy" | "llvm-objcopy" => objcopy(words),
        "rename" => rename(words),
        "setfacl" => setfacl(words),
        "xattr" => xattr(words),
        "codesign" => codesign(words),
        "textutil" => textutil(words),
        "sips" => sips(words),
        "say" => write_options(
            &Spec {
                short: "o",
                long: &["output-file"],
                values: "vrfan",
                long_values: &[
                    "voice",
                    "rate",
                    "input-file",
                    "audio-device",
                    "network-send",
                    "file-format",
                    "data-format",
                    "channels",
                    "bit-rate",
                    "quality",
                ],
                bundles: true,
                abbreviate: true,
                ..Spec::default()
            },
            words,
        ),
        "hdiutil" => hdiutil(words),
        // `install_name_tool [-change OLD NEW] [-id NAME] … FILE` edits FILE.
        "install_name_tool" => words
            .last()
            .map(|file| vec![FolderWord::Raw((*file).to_owned())])
            .unwrap_or_default(),
        "screencapture" => raw_words(&operands(
            &Spec {
                values: "tTRBlDV",
                bundles: true,
                ..Spec::default()
            },
            words,
        )),
        _ => Vec::new(),
    }
}

fn raw_words(words: &[&str]) -> Vec<FolderWord> {
    words
        .iter()
        .map(|word| FolderWord::Raw((*word).to_owned()))
        .collect()
}

fn first(words: Vec<&str>) -> Vec<FolderWord> {
    raw_words(words.get(..1).unwrap_or_default())
}

fn last(words: Vec<&str>) -> Vec<FolderWord> {
    raw_words(
        words
            .get(words.len().saturating_sub(1)..)
            .unwrap_or_default(),
    )
}

fn linker(head: &str, words: &[&str]) -> Vec<FolderWord> {
    let darwin = matches!(head, "ld64" | "ld64.lld") || (head == "ld" && cfg!(target_os = "macos"));
    let spec = Spec {
        short: "o",
        long: &[
            "output",
            "dependency-file",
            "out-implib",
            "reproduce",
            "Map",
        ],
        // Darwin's obsolete -m is a flag; GNU's selects an emulation.
        values: if darwin { "LeluY" } else { "LTRelmuYz" },
        long_values: &[
            "library",
            "library-path",
            "script",
            "version-script",
            "dynamic-linker",
            "sysroot",
            "entry",
            "emulation",
            "defsym",
            "plugin",
            "plugin-opt",
            "oformat",
            "rpath",
            "rpath-link",
            "undefined",
        ],
        ..Spec::default()
    };
    let mut args = words.iter().copied();
    let mut out = Vec::new();
    while let Some(raw) = args.next() {
        let word = decode_literal_word(raw);
        match word.as_deref() {
            Some("-Map" | "-map" | "-dependency_info") => {
                out.extend(args.next().map(|value| FolderWord::Raw(value.to_owned())));
                continue;
            }
            Some(word) if word.starts_with("-Map=") => {
                out.push(FolderWord::Raw(super::super::indirect::quote(&word[5..])));
                continue;
            }
            _ if raw.starts_with("-Map=") => {
                out.push(FolderWord::Raw(raw[5..].to_owned()));
                continue;
            }
            _ => {}
        }
        match read_word(&spec, raw) {
            Found::End => break,
            Found::Next => out.extend(args.next().map(|value| FolderWord::Raw(value.to_owned()))),
            Found::Attached(value) => out.push(value),
            Found::SkipNext => {
                args.next();
            }
            Found::Nothing => {}
        }
    }
    out
}

/// The letters of the short options in an option word (without its
/// leading dash) up to and including the first that takes a value, and
/// whether that value is the next word.
fn cluster<'w>(letters: &'w str, values: &str) -> (&'w str, bool) {
    match letters
        .char_indices()
        .find(|(_, letter)| values.contains(*letter))
    {
        Some((at, letter)) => {
            let end = at + letter.len_utf8();
            (&letters[..end], end == letters.len())
        }
        None => (letters, false),
    }
}

/// `ssh-keygen -f FILE` writes the key FILE and FILE.pub, or rewrites the
/// known_hosts FILE (`-R`, `-H`). Without `-f`, `-R` and `-H` rewrite the
/// user's own known_hosts, which the scan can't place. Signing a
/// certificate (`-s CA_KEY`) writes `NAME-cert.pub` next to each operand,
/// and `-Y sign` writes `NAME.sig` next to each; the other `-Y` modes
/// verify. A KRL (`-k`) is written to FILE. The modes that only print
/// (fingerprints, the public key, a digest, a certificate, a known_hosts
/// search, a key revocation list query, keys from a token, a key exported
/// to or imported from another format) leave FILE alone.
fn ssh_keygen(words: &[&str]) -> Vec<FolderWord> {
    const VALUES: &str = "abCDEFfIJjKMmNnOPrRsStVwWYZz";
    const PRINTS: &str = "lyBLFQDei";
    let mut letters = String::new();
    // The `-Y` mode, `None` inside when it has an expansion.
    let mut mode: Option<Option<String>> = None;
    let mut operands = Vec::new();
    let mut options = true;
    let mut index = 0;
    while let Some(raw) = words.get(index) {
        index += 1;
        let Some(word) = decode_literal_word(raw).filter(|_| options) else {
            operands.push(*raw);
            continue;
        };
        if word == "--" {
            options = false;
            continue;
        }
        let Some(cluster_letters) = word.strip_prefix('-').filter(|letters| !letters.is_empty())
        else {
            operands.push(*raw);
            continue;
        };
        let (flags, next) = cluster(cluster_letters, VALUES);
        letters.push_str(flags);
        let value = if next {
            index += 1;
            words.get(index - 1).map(|raw| decode_literal_word(raw))
        } else {
            Some(Some(cluster_letters[flags.len()..].to_owned()))
        };
        if flags.ends_with('Y') {
            mode = value;
        }
    }
    let has = |letter: char| letters.contains(letter);
    let parents = |operands: &[&str]| {
        operands
            .iter()
            .map(|raw| FolderWord::Parent((*raw).to_owned()))
            .collect::<Vec<_>>()
    };
    match mode {
        Some(Some(mode)) if mode == "sign" => return parents(&operands),
        Some(None) => {
            // The mode may be `sign`, which writes next to each operand, so
            // keep the operands found as write targets alongside the
            // exact-command ask, reported the way `sign` reports them.
            let mut out = vec![FolderWord::Unknown];
            out.extend(parents(&operands));
            return out;
        }
        Some(Some(_)) => return Vec::new(),
        None => {}
    }
    if has('s') && !has('k') {
        return parents(&operands);
    }
    if letters.contains(|letter| PRINTS.contains(letter)) {
        return Vec::new();
    }
    if (has('R') || has('H')) && !has('f') {
        return vec![FolderWord::Unknown];
    }
    write_options(
        &Spec {
            short: "f",
            values: "abCDEFIJjKMmNnOPrRsStVwWYZz",
            bundles: true,
            ..Spec::default()
        },
        words,
    )
}

/// `plutil -o FILE` writes FILE. Without it, `-convert`, `-replace`,
/// `-insert` and `-remove` rewrite each file operand in place, and
/// `-create` writes it.
fn plutil(words: &[&str]) -> Vec<FolderWord> {
    let mut out = Vec::new();
    let mut files = Vec::new();
    let mut edits = false;
    let mut index = 0;
    let mut options = true;
    while let Some(raw) = words.get(index) {
        index += 1;
        let decoded = decode_literal_word(raw).filter(|_| options);
        let Some(word) = decoded.filter(|word| word.starts_with('-') && word != "-") else {
            files.push(*raw);
            continue;
        };
        match word.as_str() {
            "--" => options = false,
            "-o" => {
                out.extend(
                    words
                        .get(index)
                        .map(|file| FolderWord::Raw((*file).to_owned())),
                );
                index += 1;
            }
            "-e" | "-type" => index += 1,
            "-extract" => index += 2,
            // `-create FORMAT FILE` writes a new, empty FILE.
            "-convert" | "-remove" | "-create" => {
                edits = true;
                index += 1;
            }
            "-replace" | "-insert" => {
                edits = true;
                // The key path, the value's type and, for most types, the
                // value.
                let kind = words
                    .get(index + 1)
                    .and_then(|raw| decode_literal_word(raw));
                index += match kind.as_deref() {
                    Some("-dictionary" | "-array") => 2,
                    _ => 3,
                };
            }
            _ => {}
        }
    }
    if out.is_empty() && edits {
        out.extend(raw_words(&files));
    }
    out
}

/// `sqlite3 [OPTIONS] DATABASE [SQL…]` creates or changes DATABASE unless
/// it is opened read-only (`-readonly`, or a `file:` URI that asks for it).
/// `:memory:` is no file.
fn sqlite(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        long_values: &[
            "cmd",
            "init",
            "separator",
            "newline",
            "nullvalue",
            "vfs",
            "mmap",
            "maxsize",
            "pagecache",
            "lookaside",
            "heap",
            "nonce",
            "escape",
        ],
        single_dash_long: true,
        ..Spec::default()
    };
    let mut read_only = false;
    let mut database = None;
    let mut args = words.iter().copied();
    while let Some(raw) = args.next() {
        let word = decode_literal_word(raw);
        match read_word(&spec, raw) {
            Found::End => {
                database = database.or_else(|| args.next());
                break;
            }
            Found::Next | Found::SkipNext => {
                args.next();
                if matches!(
                    word.as_deref(),
                    Some("-lookaside" | "--lookaside" | "-pagecache" | "--pagecache")
                ) {
                    args.next();
                }
            }
            Found::Attached(_) => {}
            Found::Nothing => match word.as_deref() {
                Some("-readonly" | "--readonly") => read_only = true,
                Some(word) if word.starts_with('-') && word != "-" => {}
                _ => {
                    database.get_or_insert(raw);
                }
            },
        }
    }
    database
        .into_iter()
        .filter_map(|raw| {
            let database = FolderWord::Raw(raw.to_owned());
            let Some(text) = decode_literal_word(raw) else {
                return (!read_only).then_some(database);
            };
            if text.is_empty() || text == ":memory:" {
                return None;
            }
            let Some(uri) = text.strip_prefix("file:") else {
                return (!read_only).then_some(database);
            };
            let Some((path, uri_read_only)) = sqlite_uri(uri) else {
                return Some(FolderWord::Unreadable);
            };
            (!read_only && !uri_read_only && !path.is_empty())
                .then(|| FolderWord::Raw(super::super::indirect::quote(path)))
        })
        .collect()
}

/// SQLite decodes escapes before deciding what path and options to use. Check
/// only literal paths with a local authority and options known not to redirect
/// the open, even when the caller says the database will be read-only.
fn sqlite_uri(uri: &str) -> Option<(&str, bool)> {
    if uri.contains(['%', '#']) {
        return None;
    }
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    let path = if let Some(authority_and_path) = path.strip_prefix("//") {
        if authority_and_path.starts_with('/') && !authority_and_path.starts_with("//") {
            authority_and_path
        } else {
            let local = authority_and_path.strip_prefix("localhost")?;
            if !local.starts_with('/') || local.starts_with("//") {
                return None;
            }
            local
        }
    } else {
        path
    };
    let mut mode = None;
    let mut cache = None;
    let mut immutable = None;
    if !query.is_empty() {
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=')?;
            let seen = match (key, value) {
                ("mode", "ro" | "rw" | "rwc" | "memory") => &mut mode,
                ("cache", "private" | "shared") => &mut cache,
                ("immutable", "0" | "1") => &mut immutable,
                _ => return None,
            };
            if seen.replace(value).is_some() {
                return None;
            }
        }
    }
    Some((path, mode == Some("ro") || immutable == Some("1")))
}

/// `ar KEY [POSITION] [COUNT] ARCHIVE [MEMBER…]` writes ARCHIVE when KEY
/// deletes, moves, appends, replaces or indexes members. The key's letters
/// may follow a dash. GNU ar's `--output DIR` (`--output=DIR`, or any
/// prefix of the name) is the folder `x` extracts into; the scan counts it
/// as written whatever the key.
fn ar(words: &[&str]) -> Vec<FolderWord> {
    const LONG_VALUES: &[&str] = &["plugin", "target", "output", "record-libdeps"];
    let mut out = Vec::new();
    // The words that aren't long options or their values.
    let mut plain = Vec::new();
    let mut index = 0;
    while let Some(raw) = words.get(index) {
        index += 1;
        let long = decode_literal_word(raw)
            .and_then(|word| word.strip_prefix("--").map(str::to_owned))
            .filter(|long| !long.is_empty());
        let Some(long) = long else {
            plain.push(*raw);
            continue;
        };
        let (name, attached) = match long.split_once('=') {
            Some((name, value)) => (name, Some(super::super::indirect::quote(value))),
            None => (long.as_str(), None),
        };
        if name.is_empty() {
            continue;
        }
        let value = match attached {
            Some(value) => Some(value),
            None if LONG_VALUES.iter().any(|option| option.starts_with(name)) => {
                index += 1;
                words.get(index - 1).map(|raw| (*raw).to_owned())
            }
            None => None,
        };
        if "output".starts_with(name) {
            out.extend(value.map(FolderWord::Raw));
        }
    }
    let Some(key) = plain.first() else {
        return out;
    };
    let Some(key) = decode_literal_word(key) else {
        out.push(FolderWord::Unknown);
        return out;
    };
    let key = key.trim_start_matches('-');
    if !key.contains(['d', 'm', 'q', 'r', 's']) {
        return out;
    }
    // A position member for `a`, `b` and `i`, and a count for `N`.
    let archive = 1 + usize::from(key.contains(['a', 'b', 'i'])) + usize::from(key.contains('N'));
    out.extend(
        plain
            .get(archive)
            .map(|archive| FolderWord::Raw((*archive).to_owned())),
    );
    out
}

/// `strip -o FILE` (GNU's `--output-file=FILE`, or a prefix of it) writes
/// FILE; without it strip rewrites each operand. GNU strip refuses the
/// ambiguous `--output` and writes nothing; reading that as the output too
/// over-asks for its value but misses no write.
fn strip(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        short: "o",
        long: &["output-file"],
        values: "FIORKNs",
        long_values: &[
            "input-target",
            "output-target",
            "target",
            "remove-section",
            "keep-section",
            "keep-symbol",
            "strip-symbol",
            "remove-relocations",
        ],
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let outputs = write_options(&spec, words);
    if !outputs.is_empty() {
        return outputs;
    }
    raw_words(&operands(&spec, words))
}

/// `objcopy IN [OUT]` writes OUT, or IN in place without one, and the file
/// each `--dump-section NAME=FILE` names.
fn objcopy(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        values: "IOBjRKNGWLibF",
        long_values: &[
            "input-target",
            "output-target",
            "binary-architecture",
            "target",
            "only-section",
            "remove-section",
            "keep-symbol",
            "strip-symbol",
            "keep-global-symbol",
            "localize-symbol",
            "globalize-symbol",
            "weaken-symbol",
            "interleave",
            "byte",
            "add-section",
            "update-section",
            "dump-section",
            "set-section-flags",
            "rename-section",
            "redefine-sym",
            "add-symbol",
            "pad-to",
            "gap-fill",
            "set-start",
            "change-start",
            "adjust-start",
            "change-addresses",
            "adjust-vma",
        ],
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let files = operands(&spec, words);
    let mut out = raw_words(files.get(1..2).or(files.get(..1)).unwrap_or_default());
    let dumps = Spec {
        long: &["dump-section"],
        values: "IOBjRKNGWLibF",
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    for dump in write_options(&dumps, words) {
        let file = match &dump {
            FolderWord::Raw(raw) => decode_literal_word(raw)
                .and_then(|text| {
                    text.split_once('=')
                        .map(|(_, file)| super::super::indirect::quote(file))
                })
                .map(FolderWord::Raw),
            _ => None,
        };
        out.push(file.unwrap_or(FolderWord::Unknown));
    }
    out
}

/// `rename FROM TO FILE…` (util-linux) and `rename EXPR FILE…` (Perl)
/// rename every operand after the first; with `-e EXPR`, every operand.
/// util-linux's TO counts too, since a name it gives may lead elsewhere.
fn rename(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        values: "eE",
        bundles: true,
        ..Spec::default()
    };
    let expression = option_words(&spec, words)
        .filter_map(decode_literal_word)
        .any(|word| {
            word.strip_prefix('-').is_some_and(|letters| {
                !letters.starts_with('-') && cluster(letters, spec.values).0.contains(['e', 'E'])
            })
        });
    let files = operands(&spec, words);
    let files = if expression {
        &files[..]
    } else {
        files.get(1..).unwrap_or_default()
    };
    raw_words(files)
}

/// `setfacl` changes the access lists of its operands. `--restore=FILE`
/// changes the files FILE lists, which the scan doesn't read.
fn setfacl(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        values: "mMxX",
        long_values: &[
            "modify",
            "modify-file",
            "remove",
            "remove-file",
            "set",
            "set-file",
            "restore",
        ],
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let restores = option_words(&spec, words).any(|raw| {
        decode_literal_word(raw).is_some_and(|word| {
            word.strip_prefix("--")
                .map(|long| long.split('=').next().unwrap_or_default())
                .is_some_and(|name| name.len() >= 3 && "restore".starts_with(name))
        })
    });
    let mut out = raw_words(&operands(&spec, words));
    if restores {
        out.push(FolderWord::Unknown);
    }
    out
}

/// `xattr -w NAME VALUE FILE…`, `-d NAME FILE…` and `-c FILE…` change the
/// files' extended attributes; the other forms only print them.
fn xattr(words: &[&str]) -> Vec<FolderWord> {
    let mut letters = String::new();
    let mut index = 0;
    while let Some(word) = words.get(index).and_then(|raw| decode_literal_word(raw)) {
        if word == "-" || !word.starts_with('-') {
            break;
        }
        index += 1;
        if word == "--" {
            break;
        }
        letters.push_str(&word[1..]);
    }
    let names = if letters.contains('w') {
        2
    } else if letters.contains('d') {
        1
    } else if letters.contains('c') {
        0
    } else {
        return Vec::new();
    };
    raw_words(words[index..].get(names..).unwrap_or_default())
}

/// `codesign -s IDENTITY PATH…` (and `--remove-signature`) writes a
/// signature into each PATH or `-D FILE`. Display reads the signature but
/// can write reports, entitlements, requirements or extracted certificates.
fn codesign(words: &[&str]) -> Vec<FolderWord> {
    let options = Spec {
        values: "asirPoRD",
        long_values: &[
            "sign",
            "identifier",
            "requirements",
            "entitlements",
            "keychain",
            "options",
            "prefix",
            "team-id",
            "pagesize",
            "architecture",
            "test-requirement",
            "bundle-version",
            "signature-slot",
            "runtime-version",
            "input-detached-certificates",
            "launch-constraint-self",
            "launch-constraint-parent",
            "launch-constraint-responsible",
            "library-constraint",
            "detached",
            "file-list",
            "output-detached-certificates",
        ],
        bundles: true,
        ..Spec::default()
    };
    let mut signs = false;
    let mut displays = false;
    for word in option_words(&options, words).filter_map(decode_literal_word) {
        match word.strip_prefix("--") {
            Some(long) => match long.split('=').next().unwrap_or_default() {
                "sign" | "remove-signature" => signs = true,
                "display" => displays = true,
                _ => {}
            },
            None => {
                if let Some(letters) = word.strip_prefix('-') {
                    let letters = cluster(letters, options.values).0;
                    signs |= letters.contains('s');
                    displays |= letters.contains('d');
                }
            }
        }
    }
    let mut out = write_options(
        &Spec {
            long: &["file-list", "output-detached-certificates"],
            ..options
        },
        words,
    );
    if displays {
        out.extend(write_options(
            &Spec {
                short: "r",
                long: &["entitlements", "requirements"],
                ..options
            },
            words,
        ));
        let certs = Spec {
            long: &["extract-certificates"],
            ..options
        };
        // The optional prefix is joined with '='. A bare option uses a
        // prefix in the working directory rather than consuming a path.
        out.extend(option_words(&options, words).filter_map(|raw| {
            let Found::Attached(value) = read_word(&certs, raw) else {
                return None;
            };
            Some(match value {
                FolderWord::Raw(raw) => FolderWord::Parent(raw),
                other => other,
            })
        }));
    }
    if signs {
        out.extend(write_options(
            &Spec {
                short: "D",
                long: &["detached"],
                ..options
            },
            words,
        ));
        out.extend(raw_words(&operands(&options, words)));
    }
    out
}

/// `textutil -output FILE` writes FILE. Without it, `-convert FORMAT`
/// writes a file next to each input, with the format's extension.
fn textutil(words: &[&str]) -> Vec<FolderWord> {
    const VALUES: &[&str] = &[
        "convert",
        "cat",
        "format",
        "encoding",
        "inputencoding",
        "extension",
        "font",
        "fontsize",
        "baseurl",
        "timeout",
        "title",
        "author",
        "subject",
        "keywords",
        "comment",
        "editor",
        "company",
        "creationtime",
        "modificationtime",
        "prefix",
    ];
    let spec = Spec {
        long: &["output"],
        long_values: VALUES,
        single_dash_long: true,
        ..Spec::default()
    };
    let outputs = write_options(&spec, words);
    let converts = option_words(&spec, words).any(|raw| {
        matches!(
            decode_literal_word(raw).as_deref(),
            Some("-convert" | "-cat")
        )
    });
    if !outputs.is_empty() || !converts {
        return outputs;
    }
    operands(&spec, words)
        .into_iter()
        .map(|file| FolderWord::Parent(file.to_owned()))
        .collect()
}

/// `hdiutil create … IMAGE` writes IMAGE, and `-o FILE` names an output for
/// `create`, `convert` and `makehybrid`. Most hdiutil options take a value;
/// the ones listed here don't, so a word after one of them is an operand.
fn hdiutil(words: &[&str]) -> Vec<FolderWord> {
    const FLAGS: &[&str] = &[
        "ov",
        "quiet",
        "verbose",
        "debug",
        "plist",
        "puppetstrings",
        "attach",
        "spotlight",
        "nospotlight",
        "anyowners",
        "noanyowners",
        "skipunreadable",
        "atomic",
        "noatomic",
        "crossdev",
        "nocrossdev",
        "scrub",
        "noscrub",
    ];
    let Some((verb, rest)) = words.split_first() else {
        return Vec::new();
    };
    let verb = match decode_literal_word(verb) {
        Some(verb) => verb,
        None => return vec![FolderWord::Unknown],
    };
    // `compact IMAGE` and `resize -size SIZE IMAGE` change IMAGE in place.
    // Their options' values are short words, so every word that isn't an
    // option counts rather than a guess at which one is the image.
    if matches!(verb.as_str(), "compact" | "resize") {
        return rest
            .iter()
            .filter(|raw| decode_literal_word(raw).is_none_or(|word| !word.starts_with('-')))
            .map(|raw| FolderWord::Raw((*raw).to_owned()))
            .collect();
    }
    let creates = match verb.as_str() {
        "create" => true,
        "convert" | "makehybrid" => false,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    let mut value_next = false;
    let mut index = 0;
    while let Some(raw) = rest.get(index) {
        index += 1;
        let decoded = decode_literal_word(raw);
        match decoded.as_deref().and_then(|word| word.strip_prefix('-')) {
            Some("o") => {
                out.extend(
                    rest.get(index)
                        .map(|file| FolderWord::Raw((*file).to_owned())),
                );
                index += 1;
                value_next = false;
            }
            Some(name) => value_next = !FLAGS.contains(&name),
            None => {
                if creates && !value_next {
                    out.push(FolderWord::Raw((*raw).to_owned()));
                }
                value_next = false;
            }
        }
    }
    out
}

/// `gpg -o FILE` writes FILE. Status, logger and attribute streams have
/// their own output options and can write even during verification.
/// Without `-o`, gpg writes its main output next to
/// each operand (`FILE.gpg`, `FILE.sig`, `FILE.asc`, or the operand without
/// its `.gpg` when the default action decrypts), except for the commands
/// that print to standard output, verify, import or list.
fn gpg(words: &[&str]) -> Vec<FolderWord> {
    const VALUES: &str = "urRfFNz";
    const LONG_VALUES: &[&str] = &[
        "recipient",
        "hidden-recipient",
        "recipient-file",
        "hidden-recipient-file",
        "encrypt-to",
        "hidden-encrypt-to",
        "default-recipient",
        "local-user",
        "default-key",
        "keyserver",
        "keyserver-options",
        "cipher-algo",
        "digest-algo",
        "compress-algo",
        "cert-digest-algo",
        "s2k-cipher-algo",
        "s2k-digest-algo",
        "s2k-mode",
        "s2k-count",
        "compress-level",
        "passphrase",
        "passphrase-file",
        "passphrase-fd",
        "pinentry-mode",
        "status-fd",
        "logger-fd",
        "attribute-fd",
        "command-fd",
        "command-file",
        "comment",
        "set-filename",
        "trust-model",
        "trusted-key",
        "sig-notation",
        "cert-notation",
        "set-notation",
        "options",
        "group",
        "auto-key-locate",
        "import-options",
        "export-options",
        "list-options",
        "verify-options",
        "keyid-format",
        "compliance",
        "faked-system-time",
    ];
    const STATE: &[&str] = &[
        "homedir",
        "keyring",
        "secret-keyring",
        "primary-keyring",
        "trustdb-name",
    ];
    /// Commands whose operands gpg only reads.
    const READS: &[&str] = &[
        "verify",
        "verify-files",
        "decrypt",
        "import",
        "list-packets",
        "print-md",
        "print-mds",
        "show-keys",
        "import-ownertrust",
        "fingerprint",
        "check-sigs",
        "check-signatures",
    ];
    let spec = Spec {
        short: "o",
        long: &[
            "output",
            "status-file",
            "log-file",
            "logger-file",
            "attribute-file",
            "homedir",
            "keyring",
            "secret-keyring",
            "primary-keyring",
            "trustdb-name",
        ],
        values: VALUES,
        long_values: LONG_VALUES,
        bundles: true,
        ..Spec::default()
    };
    let mut outputs = Vec::new();
    let mut state = Vec::new();
    let mut files = Vec::new();
    let mut main_output = false;
    let mut reads = false;
    let mut writes_state = false;
    let mut uncertain = false;
    let mut args = words.iter().copied();
    while let Some(raw) = args.next() {
        let decoded = decode_literal_word(raw);
        let text = decoded.as_deref().unwrap_or_else(|| literal_start(raw));
        let long = text
            .strip_prefix("--")
            .map(|text| text.split('=').next().unwrap_or_default());
        let names =
            |option: &str| long.is_some_and(|name| !name.is_empty() && option.starts_with(name));
        // Recognize shortened output names without letting a command such
        // as `--encrypt` steal an operand as a prefix of `--encrypt-to`.
        let current = Spec {
            abbreviate: spec.long.iter().any(|option| names(option)),
            ..spec
        };
        let value = match read_word(&current, raw) {
            Found::End => {
                files.extend(args);
                break;
            }
            Found::Next => args.next().map(|value| FolderWord::Raw(value.to_owned())),
            Found::Attached(value) => Some(value),
            Found::SkipNext => {
                args.next();
                None
            }
            Found::Nothing => {
                if !text.starts_with('-') || text == "-" {
                    files.push(raw);
                }
                None
            }
        };
        if let Some(value) = value {
            if STATE.iter().any(|option| names(option)) {
                state.push(value);
            } else {
                main_output |= names("output")
                    || (long.is_none()
                        && text
                            .strip_prefix('-')
                            .is_some_and(|letters| cluster(letters, "ourRfFNz").0.ends_with('o')));
                outputs.push(value);
            }
        }
        uncertain |= decoded.is_none() || names("options");
        if decoded.is_some() {
            if let Some(name) = long {
                reads |= READS.contains(&name)
                    || matches!(
                        name,
                        "list-keys"
                            | "list-secret-keys"
                            | "list-public-keys"
                            | "list-sigs"
                            | "list-signatures"
                            | "export"
                            | "export-secret-keys"
                            | "export-secret-subkeys"
                            | "export-ssh-key"
                            | "export-ownertrust"
                    );
                writes_state |= gpg_writes_state(name);
            } else if let Some(letters) = text.strip_prefix('-') {
                // `-d` decrypts to standard output; `-k` and `-K` list keys.
                reads |= cluster(letters, "ourRfFNz").0.contains(['d', 'k', 'K']);
            }
        }
    }
    if writes_state || !reads || uncertain {
        outputs.extend(state);
    }
    if !main_output && (!reads || uncertain) {
        outputs.extend(
            files
                .into_iter()
                .map(|file| FolderWord::Parent(file.to_owned())),
        );
    }
    outputs
}

fn gpg_writes_state(name: &str) -> bool {
    matches!(
        name,
        "import"
            | "fast-import"
            | "recv-keys"
            | "refresh-keys"
            | "fetch-keys"
            | "gen-key"
            | "generate-key"
            | "full-gen-key"
            | "full-generate-key"
            | "delete-key"
            | "delete-keys"
            | "delete-secret-key"
            | "delete-secret-keys"
            | "delete-secret-and-public-key"
            | "delete-secret-and-public-keys"
            | "sign-key"
            | "edit-key"
            | "lsign-key"
            | "update-trustdb"
            | "check-trustdb"
            | "import-ownertrust"
            | "card-edit"
            | "change-passphrase"
            | "passwd"
            | "auto-key-retrieve"
            | "auto-key-import"
    ) || name.starts_with("quick-")
}

fn sips(words: &[&str]) -> Vec<FolderWord> {
    sips_outputs(words).unwrap_or_else(|| {
        // An expanded value, an unknown option or a missing value leaves the
        // edit targets unknown, but the literal words around it are still
        // known words: keep every one that isn't an option word as a potential
        // write target alongside the exact-command ask, so the outside check
        // still has a target to refuse. Over-reporting an option value, or an
        // operand `--out` redirects away from, as a write is acceptable here;
        // a word with an expansion stays unknown only.
        let mut out = vec![FolderWord::Unknown];
        out.extend(
            words
                .iter()
                .filter(|raw| {
                    decode_literal_word(raw)
                        .is_some_and(|word| word == "-" || !word.starts_with('-'))
                })
                .map(|raw| FolderWord::Raw((*raw).to_owned())),
        );
        out
    })
}

/// `sips --out FILE` redirects edits from the operands to FILE. Extraction
/// options name their own outputs. Other option values, including profiles
/// and scripts, aren't output paths.
fn sips_outputs(mut words: &[&str]) -> Option<Vec<FolderWord>> {
    enum Effect {
        Read,
        Edit,
        Out,
        Extract,
    }
    use Effect::*;

    let mut edits = false;
    let mut has_out = false;
    let mut files = Vec::new();
    let mut outputs = Vec::new();
    while let Some((&raw, rest)) = words.split_first() {
        words = rest;
        let word = decode_literal_word(raw)?;
        // The sips manual lists separate argument words, not getopt bundles
        // or attached values. Even after an operand, sips still reads options.
        let (arity, effect) = match word.as_str() {
            "-1" | "--oneLine" | "--verify" | "--debug" | "-h" | "--help" | "-H"
            | "--helpProperties" | "--man" | "-v" | "--version" | "--formats" => (0, Read),
            "-g" | "--getProperty" => (1, Read),
            "-i"
            | "--addIcon"
            | "--deleteColorManagementProperties"
            | "--repair"
            | "--optimizeColorForSharing" => (0, Edit),
            "-d"
            | "--deleteProperty"
            | "--deleteTag"
            | "-e"
            | "--embedProfile"
            | "-E"
            | "--embedProfileIfNone"
            | "-m"
            | "--matchTo"
            | "-r"
            | "--rotate"
            | "-f"
            | "--flip"
            | "--padColor"
            | "-Z"
            | "--resampleHeightWidthMax"
            | "--resampleWidth"
            | "--resampleHeight"
            | "-j"
            | "--js" => (1, Edit),
            "-s"
            | "--setProperty"
            | "--copyTag"
            | "--loadTag"
            | "-M"
            | "--matchToWithIntent"
            | "-c"
            | "--cropToHeightWidth"
            | "--cropOffset"
            | "-p"
            | "--padToHeightWidth"
            | "-z"
            | "--resampleHeightWidth" => (2, Edit),
            "-o" | "--out" => (1, Out),
            "-x" | "--extractProfile" => (1, Extract),
            "-X" | "--extractTag" => (2, Extract),
            _ if word.starts_with('-') => return None,
            _ => {
                files.push(raw);
                continue;
            }
        };
        let (values, rest) = words.split_at_checked(arity)?;
        words = rest;
        let mut last_value = None;
        for &raw in values {
            let value = decode_literal_word(raw)?;
            // A missing value may leave another option in its place. Negative
            // integers can be values (e.g. a rotation of -90), but -1 is a flag.
            if value.starts_with('-') && (value == "-1" || value.parse::<i32>().is_err()) {
                return None;
            }
            last_value = (!value.is_empty()).then_some(raw);
        }
        match effect {
            Read => {}
            Edit => edits = true,
            Out | Extract => {
                has_out |= matches!(effect, Out);
                outputs.push(FolderWord::Raw(last_value?.to_owned()));
            }
        }
    }
    if edits && !has_out {
        outputs.extend(raw_words(&files));
    }
    Some(outputs)
}
