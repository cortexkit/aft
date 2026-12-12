//! Files that common writers outside the other tables write through an
//! operand or an output option: `shuf -o`, `ssh-keygen -f`, `gpg -o`,
//! BSD `base64 -o`, `plutil`, `ditto`, `sqlite3`'s database, `fallocate`,
//! `mknod`, `ar`'s archive, `ld -o`, `strip`, `objcopy`, `rename`,
//! `setfacl`, `xattr -w`, `codesign`, `textutil`, `sips --out`, `say -o`,
//! `hdiutil create`, `install_name_tool` and `screencapture`. (`chgrp` is a
//! file command in `scan`, like `chown`.)

use super::file_writes::operands;
use super::{write_options, FolderWord, Spec};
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
        "gpg" | "gpg2" => write_options(
            &Spec {
                short: "o",
                long: &["output"],
                values: "urRfFNz",
                bundles: true,
                ..Spec::default()
            },
            words,
        ),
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
        "ld" | "ld.bfd" | "ld.gold" | "ld.lld" | "ld64" | "ld64.lld" | "gld" => write_options(
            &Spec {
                short: "o",
                long: &["output"],
                ..Spec::default()
            },
            words,
        ),
        "strip" | "gstrip" | "llvm-strip" => strip(words),
        "objcopy" | "gobjcopy" | "llvm-objcopy" => objcopy(words),
        "rename" => rename(words),
        "setfacl" => setfacl(words),
        "xattr" => xattr(words),
        "codesign" => codesign(words),
        "textutil" => textutil(words),
        "sips" => write_options(
            &Spec {
                short: "o",
                long: &["out"],
                ..Spec::default()
            },
            words,
        ),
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
/// known_hosts FILE (`-R`, `-H`). The modes that only print (fingerprints,
/// the public key, a digest, a certificate, a known_hosts search, a key
/// revocation list query, keys from a token) leave FILE alone.
fn ssh_keygen(words: &[&str]) -> Vec<FolderWord> {
    const VALUES: &str = "abCDEFfIJjKMmNnOPrRsStVwWYZz";
    const PRINTS: &str = "lyBLFQD";
    let mut index = 0;
    let mut prints = false;
    while let Some(raw) = words.get(index) {
        index += 1;
        let Some(word) = decode_literal_word(raw) else {
            continue;
        };
        if word == "--" {
            break;
        }
        let Some(letters) = word.strip_prefix('-').filter(|letters| !letters.is_empty()) else {
            continue;
        };
        let (flags, next) = cluster(letters, VALUES);
        prints |= flags.contains(|letter| PRINTS.contains(letter));
        if next {
            index += 1;
        }
    }
    if prints {
        return Vec::new();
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
/// `-insert` and `-remove` rewrite each file operand in place.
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
            "-convert" | "-remove" => {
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
    let read_only = words.iter().any(|raw| {
        decode_literal_word(raw)
            .is_some_and(|word| matches!(word.as_str(), "-readonly" | "--readonly"))
    });
    if read_only {
        return Vec::new();
    }
    let database = first(operands(
        &Spec {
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
        },
        words,
    ));
    database
        .into_iter()
        .filter_map(|database| {
            let FolderWord::Raw(raw) = &database else {
                return Some(database);
            };
            let Some(text) = decode_literal_word(raw) else {
                return Some(database);
            };
            if text.is_empty() || text == ":memory:" {
                return None;
            }
            // A `file:` URI names its path before `?`; `mode=ro` and
            // `immutable=1` open it read-only.
            let Some(uri) = text.strip_prefix("file:") else {
                return Some(database);
            };
            let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
            let read_only = query
                .split('&')
                .any(|pair| matches!(pair, "mode=ro" | "immutable=1"));
            let path = path
                .strip_prefix("//localhost")
                .or_else(|| path.strip_prefix("//"))
                .unwrap_or(path);
            (!read_only && !path.is_empty())
                .then(|| FolderWord::Raw(super::super::indirect::quote(path)))
        })
        .collect()
}

/// `ar KEY [POSITION] [COUNT] ARCHIVE [MEMBER…]` writes ARCHIVE when KEY
/// deletes, moves, appends, replaces or indexes members. The key's letters
/// may follow a dash.
fn ar(words: &[&str]) -> Vec<FolderWord> {
    let mut index = 0;
    let key = loop {
        let Some(raw) = words.get(index) else {
            return Vec::new();
        };
        index += 1;
        let Some(word) = decode_literal_word(raw) else {
            return vec![FolderWord::Unknown];
        };
        match word.as_str() {
            "--plugin" | "--target" | "--output" => index += 1,
            _ if word.starts_with("--") => {}
            _ => break word.trim_start_matches('-').to_owned(),
        }
    };
    if !key.contains(['d', 'm', 'q', 'r', 's']) {
        return Vec::new();
    }
    // A position member for `a`, `b` and `i`, and a count for `N`.
    index += usize::from(key.contains(['a', 'b', 'i'])) + usize::from(key.contains('N'));
    words
        .get(index)
        .map(|archive| vec![FolderWord::Raw((*archive).to_owned())])
        .unwrap_or_default()
}

/// `strip -o FILE` writes FILE; without it strip rewrites each operand.
fn strip(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        short: "o",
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
    let expression = words
        .iter()
        .map_while(|raw| decode_literal_word(raw).filter(|word| word != "--"))
        .any(|word| {
            word.strip_prefix('-')
                .is_some_and(|letters| !letters.starts_with('-') && letters.contains(['e', 'E']))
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
    let restores = words.iter().any(|raw| {
        decode_literal_word(raw).is_some_and(|word| {
            word.strip_prefix("--")
                .map(|long| long.split('=').next().unwrap_or_default())
                .is_some_and(|name| name.len() >= 3 && "restore".starts_with(name))
        })
    });
    if restores {
        return vec![FolderWord::Unknown];
    }
    raw_words(&operands(
        &Spec {
            values: "mMxX",
            long_values: &[
                "modify",
                "modify-file",
                "remove",
                "remove-file",
                "set",
                "set-file",
            ],
            bundles: true,
            abbreviate: true,
            ..Spec::default()
        },
        words,
    ))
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
/// signature into each PATH, and `-D FILE` a detached one. Verifying and
/// displaying only read.
fn codesign(words: &[&str]) -> Vec<FolderWord> {
    const VALUES: &str = "sirPoRD";
    const LONG_VALUES: &[&str] = &[
        "sign",
        "identifier",
        "requirements",
        "entitlements",
        "keychain",
        "options",
        "prefix",
        "detached",
        "file-list",
        "team-id",
    ];
    let signs = words.iter().any(|raw| {
        decode_literal_word(raw).is_some_and(|word| match word.strip_prefix("--") {
            Some(long) => matches!(
                long.split('=').next().unwrap_or_default(),
                "sign" | "remove-signature"
            ),
            None => word
                .strip_prefix('-')
                .is_some_and(|letters| cluster(letters, VALUES).0.contains('s')),
        })
    });
    if !signs {
        return Vec::new();
    }
    let mut out = raw_words(&operands(
        &Spec {
            values: VALUES,
            long_values: LONG_VALUES,
            bundles: true,
            ..Spec::default()
        },
        words,
    ));
    out.extend(write_options(
        &Spec {
            short: "D",
            long: &["detached"],
            values: "sirPoR",
            long_values: LONG_VALUES,
            bundles: true,
            ..Spec::default()
        },
        words,
    ));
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
    let outputs = write_options(
        &Spec {
            long: &["output"],
            long_values: VALUES,
            single_dash_long: true,
            ..Spec::default()
        },
        words,
    );
    let converts = words
        .iter()
        .any(|raw| decode_literal_word(raw).as_deref() == Some("-convert"));
    if !outputs.is_empty() || !converts {
        return outputs;
    }
    let spec = Spec {
        long_values: VALUES,
        single_dash_long: true,
        ..Spec::default()
    };
    operands(&spec, words)
        .into_iter()
        .map(|file| FolderWord::Parent(file.to_owned()))
        .collect()
}

/// `hdiutil create … IMAGE` writes IMAGE, and `-o FILE` names an output for
/// `create` and `convert`. Most hdiutil options take a value; the ones
/// listed here don't, so a word after one of them is an operand.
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
    let creates = match decode_literal_word(verb).as_deref() {
        Some("create") => true,
        Some("convert") => false,
        Some(_) => return Vec::new(),
        None => return vec![FolderWord::Unknown],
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
