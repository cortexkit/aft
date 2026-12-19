//! Files and folders a tool writes through its operands or an output
//! option, beyond the ones `outputs` reads: files edited in place
//! (`sed -i`, `perl -i`), the trees `find -delete` and `find -exec` act on,
//! `dd of=`, `sort -o` and its temporary folder, `patch`'s file and outputs,
//! `wget -O` and kin, `split`'s output prefix, `scp`'s local destination and
//! `cpio -p`'s destination. An archive reader that may write any path
//! (`unzip -:`, `cpio -i` without `--no-absolute-filenames`) can't be placed.
//!
//! `rmdir`, `unlink`, `shred`, `truncate` and `mkfifo` are file commands in
//! `scan`, like `rm`.

use super::{literal_start, option_words, read_word, write_options, FolderWord, Found, Spec};
use crate::bash_parse::decode_literal_word;

/// The files and folders `head words…` (its words as written) writes that
/// this module reads.
pub(super) fn written_paths(head: &str, words: &[&str], keep_sed_prefix: bool) -> Vec<FolderWord> {
    match head {
        "sed" | "gsed" => sed(words, keep_sed_prefix),
        "perl" => perl(words),
        "find" | "gfind" => find(words),
        "dd" => dd(words),
        "sort" | "gsort" => write_options(
            &Spec {
                short: "oT",
                long: &["output", "temporary-directory"],
                values: "ktS",
                bundles: true,
                abbreviate: true,
                ..Spec::default()
            },
            words,
        ),
        "patch" => patch(words, cfg!(target_os = "macos")),
        "wget" => wget(words),
        "split" | "gsplit" => {
            let spec = Spec {
                values: "abClnt",
                // `--numeric-suffixes` and `--hex-suffixes` take an optional
                // value, which is attached.
                long_values: &[
                    "lines",
                    "bytes",
                    "line-bytes",
                    "number",
                    "suffix-length",
                    "additional-suffix",
                    "separator",
                    "filter",
                ],
                bundles: true,
                abbreviate: true,
                ..Spec::default()
            };
            // `split [FILE [PREFIX]]` writes files named PREFIX followed by
            // a suffix.
            operands(&spec, words)
                .get(1)
                .map(|prefix| vec![FolderWord::Parent((*prefix).to_owned())])
                .unwrap_or_default()
        }
        "scp" => scp(words),
        "unzip" => unzip(words),
        "cpio" => cpio(words),
        "gzip" | "gunzip" | "xz" | "unxz" | "lzma" | "unlzma" | "zstd" | "unzstd" | "zstdmt"
        | "bzip2" | "bunzip2" | "pigz" | "unpigz" | "compress" | "uncompress" | "lz4" | "unlz4" => {
            compressor(head, words)
        }
        "mktemp" | "gmktemp" => mktemp(words),
        "flock" => flock(words),
        "awk" | "gawk" | "mawk" | "nawk" => super::awk::written_paths(words),
        "iconv" => write_options(
            &Spec {
                short: "o",
                long: &["output"],
                values: "ft",
                long_values: &["from-code", "to-code"],
                bundles: true,
                abbreviate: true,
                ..Spec::default()
            },
            words,
        ),
        "openssl" => openssl(words),
        // `uniq [INPUT [OUTPUT]]` and `xxd [INFILE [OUTFILE]]` write their
        // second operand. xxd's long spellings (`-cols 8`) may shift the
        // operands, so every operand after the first counts.
        "uniq" | "guniq" | "xxd" => {
            let spec = if head == "xxd" {
                Spec {
                    values: "cglosnR",
                    ..Spec::default()
                }
            } else {
                Spec {
                    values: "fsw",
                    long_values: &["skip-fields", "skip-chars", "check-chars"],
                    bundles: true,
                    abbreviate: true,
                    ..Spec::default()
                }
            };
            operands(&spec, words)
                .get(1..)
                .map(raw_words)
                .unwrap_or_default()
        }
        // `csplit -f PREFIX` writes files whose names start with PREFIX.
        "csplit" | "gcsplit" => write_options(
            &Spec {
                short: "f",
                long: &["prefix"],
                values: "bn",
                long_values: &["suffix-format", "digits"],
                bundles: true,
                abbreviate: true,
                ..Spec::default()
            },
            words,
        )
        .into_iter()
        .map(|prefix| match prefix {
            FolderWord::Raw(raw) => FolderWord::Parent(raw),
            other => other,
        })
        .collect(),
        _ => Vec::new(),
    }
}

/// The operands of a tool whose options `spec` reads, GNU style: options
/// anywhere before `--`. A word with an expansion counts as an operand.
pub(super) fn operands<'w>(spec: &Spec, words: &[&'w str]) -> Vec<&'w str> {
    let mut out = Vec::new();
    let mut index = 0;
    while let Some(raw) = words.get(index) {
        index += 1;
        match read_word(spec, raw) {
            Found::End => {
                out.extend(words[index..].iter().copied());
                break;
            }
            Found::SkipNext | Found::Next => index += 1,
            Found::Attached(_) => {}
            Found::Nothing => {
                let option = decode_literal_word(raw)
                    .is_some_and(|word| word.starts_with('-') && word != "-");
                if !option {
                    out.push(*raw);
                }
            }
        }
    }
    out
}

/// The folder holding the file a [`FolderWord::Raw`] names, for an option
/// whose value is a prefix of the files the tool writes (wget's WARC
/// files) or a file the tool writes next to (openssl's `.srl` file). Other
/// words are kept as they are.
fn parent_of_raw(word: FolderWord) -> FolderWord {
    match word {
        FolderWord::Raw(raw) => FolderWord::Parent(raw),
        other => other,
    }
}

fn raw_words(words: &[&str]) -> Vec<FolderWord> {
    words
        .iter()
        .map(|word| FolderWord::Raw((*word).to_owned()))
        .collect()
}

/// The files `sed -i` edits: every operand after the script, which is the
/// first operand unless `-e` or `-f` gives one. GNU sed reads `-i`'s
/// suffix only when attached, BSD sed takes the next word; the files of
/// both readings count. GNU's `-l N` takes a value and BSD's `-l` (line
/// buffering) doesn't, and a value that looks like `-i` may be one in the
/// other reading, so such a word counts as in-place too. The files a
/// script's `w` and `W` commands name are written too; a script the scan
/// can't read makes the command unreadable elsewhere.
fn sed(words: &[&str], keep_prefix: bool) -> Vec<FolderWord> {
    let mut out = Vec::new();
    for bsd in [false, true] {
        let mut in_place = false;
        let mut script = false;
        let mut scripts: Vec<Option<String>> = Vec::new();
        let mut operands = Vec::new();
        let mut index = 0;
        let mut options = true;
        while let Some(raw) = words.get(index) {
            index += 1;
            let decoded = decode_literal_word(raw);
            let Some(word) = decoded.as_deref().filter(|_| options) else {
                operands.push(*raw);
                continue;
            };
            if word == "-" || !word.starts_with('-') {
                operands.push(*raw);
                continue;
            }
            if word == "--" {
                options = false;
            } else if let Some(long) = word.strip_prefix("--") {
                let (name, attached) = long
                    .split_once('=')
                    .map_or((long, None), |(name, value)| (name, Some(value)));
                match name {
                    "in-place" => in_place = true,
                    "expression" | "file" | "line-length" => {
                        script |= name != "line-length";
                        if name == "expression" {
                            scripts.push(match attached {
                                Some(text) => Some(text.to_owned()),
                                None => words.get(index).and_then(|raw| decode_literal_word(raw)),
                            });
                        }
                        if attached.is_none() {
                            in_place |= name == "line-length" && looks_in_place(words.get(index));
                            index += 1;
                        }
                    }
                    _ => {}
                }
            } else {
                for (at, letter) in word[1..].char_indices() {
                    let rest = !word[1 + at + letter.len_utf8()..].is_empty();
                    match letter {
                        'i' | 'I' => {
                            in_place = true;
                            if bsd && !rest {
                                index += 1;
                            }
                            break;
                        }
                        // BSD's `-l` takes no value.
                        'l' if bsd => {}
                        'e' | 'f' | 'l' => {
                            script |= letter != 'l';
                            if letter == 'e' {
                                scripts.push(if rest {
                                    Some(word[1 + at + 1..].to_owned())
                                } else {
                                    words.get(index).and_then(|raw| decode_literal_word(raw))
                                });
                            }
                            if !rest {
                                in_place |= letter == 'l' && looks_in_place(words.get(index));
                                index += 1;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        if !script {
            scripts.push(operands.first().and_then(|raw| decode_literal_word(raw)));
        }
        for text in scripts.into_iter().flatten() {
            for file in super::super::indirect::sed_written_files(&text, keep_prefix) {
                out.push(FolderWord::Raw(super::super::indirect::quote(&file)));
            }
        }
        if in_place {
            let files = if script {
                &operands[..]
            } else {
                operands.get(1..).unwrap_or_default()
            };
            out.extend(raw_words(files));
        }
    }
    out
}

/// Whether the word `raw` is an option word whose letters include `i`.
fn looks_in_place(raw: Option<&&str>) -> bool {
    raw.and_then(|raw| decode_literal_word(raw))
        .is_some_and(|word| {
            word.strip_prefix('-')
                .is_some_and(|letters| !letters.starts_with('-') && letters.contains(['i', 'I']))
        })
}

/// The files `perl -i` edits: every operand after the program file, or
/// every operand when `-e` or `-E` gives the program. A word in switch
/// position that the scan can't spell out and that may start with a dash
/// (one that is only an expansion, or starts with `-`) may be `-i`, so the
/// files are unknown then.
fn perl(words: &[&str]) -> Vec<FolderWord> {
    let mut in_place = false;
    let mut program = false;
    let mut index = 0;
    while let Some(raw) = words.get(index) {
        let Some(word) = decode_literal_word(raw) else {
            let start = literal_start(raw);
            // A tilde prefix expands to a folder, never to a switch.
            if (start.is_empty() && !raw.starts_with('~')) || start.starts_with('-') {
                return vec![FolderWord::Unknown];
            }
            break;
        };
        if word == "-" || !word.starts_with('-') {
            break;
        }
        index += 1;
        if word == "--" {
            break;
        }
        // Each letter is a switch until one that takes the rest of the word
        // (or, when nothing follows it, the next word) as its value.
        for (at, letter) in word[1..].char_indices() {
            let rest = !word[1 + at + letter.len_utf8()..].is_empty();
            match letter {
                'i' => {
                    in_place = true;
                    break;
                }
                'e' | 'E' | 'I' => {
                    program |= letter != 'I';
                    if !rest {
                        index += 1;
                    }
                    break;
                }
                'M' | 'm' | 'x' | 'F' | 'd' | 'D' | 'C' | 'V' => break,
                _ => {}
            }
        }
    }
    if !in_place {
        return Vec::new();
    }
    let operands = &words[index.min(words.len())..];
    let files = if program {
        operands
    } else {
        operands.get(1..).unwrap_or_default()
    };
    raw_words(files)
}

/// The starting points of a `find` that deletes or runs a command on what
/// it finds (the words before its expression), and the files its
/// `-fprint`, `-fprint0`, `-fprintf` and `-fls` actions write.
fn find(words: &[&str]) -> Vec<FolderWord> {
    let mut out: Vec<FolderWord> = words
        .windows(2)
        .filter(|pair| {
            decode_literal_word(pair[0]).is_some_and(|word| {
                matches!(word.as_str(), "-fprint" | "-fprint0" | "-fprintf" | "-fls")
            })
        })
        .map(|pair| FolderWord::Raw(pair[1].to_owned()))
        .collect();
    let acts = words.iter().any(|raw| {
        decode_literal_word(raw).is_some_and(|word| {
            matches!(
                word.as_str(),
                "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir"
            )
        })
    });
    if !acts {
        return out;
    }
    let mut index = 0;
    // Skip the options that come before the starting points, and the `--`
    // that may end them.
    while let Some(word) = words.get(index).and_then(|raw| decode_literal_word(raw)) {
        match word.as_str() {
            "-H" | "-L" | "-P" => index += 1,
            "-D" => index += 2,
            "--" => {
                index += 1;
                break;
            }
            _ if word.starts_with("-O") => index += 1,
            _ => break,
        }
    }
    out.extend(
        words
            .get(index..)
            .unwrap_or_default()
            .iter()
            .take_while(|raw| {
                let word = decode_literal_word(raw);
                let start = word.as_deref().unwrap_or_else(|| literal_start(raw));
                !start.starts_with(['-', '(', '!', ')'])
            })
            .map(|raw| FolderWord::Raw((*raw).to_owned())),
    );
    out
}

/// `dd of=FILE`. A word the scan can't spell out may name it.
fn dd(words: &[&str]) -> Vec<FolderWord> {
    let mut out = Vec::new();
    for raw in words {
        match decode_literal_word(raw) {
            Some(word) => {
                if let Some(file) = word.strip_prefix("of=") {
                    out.push(FolderWord::Raw(super::super::indirect::quote(file)));
                }
            }
            None => {
                let start = literal_start(raw);
                if start.starts_with("of=") && raw.starts_with("of=") {
                    out.push(FolderWord::Raw(raw[3..].to_owned()));
                } else if "of=".starts_with(start) {
                    out.push(FolderWord::Unknown);
                }
            }
        }
    }
    out
}

/// `patch`'s output, reject file, backup prefix and folder options, and
/// the file it changes when the first operand names one. A long option's
/// separate value is never that file (`patch --input p f` changes `f`).
/// `apple` is whether `patch` is Apple's (on macOS).
fn patch(words: &[&str], apple: bool) -> Vec<FolderWord> {
    const WRITTEN: &[&str] = &[
        "output",
        "directory",
        "reject-file",
        "prefix",
        "basename-prefix",
    ];
    const VALUES: &[&str] = &[
        "strip",
        "fuzz",
        "input",
        "suffix",
        "ifdef",
        "get",
        "version-control",
        "quoting-style",
        "reject-format",
        "read-only",
        "debug",
    ];
    // Every long option with a value, for finding the operands.
    const ALL_VALUES: &[&str] = &[
        "output",
        "directory",
        "reject-file",
        "prefix",
        "basename-prefix",
        "strip",
        "fuzz",
        "input",
        "suffix",
        "ifdef",
        "get",
        "version-control",
        "quoting-style",
        "reject-format",
        "read-only",
        "debug",
    ];
    let spec = Spec {
        short: "odrBY",
        long: WRITTEN,
        values: "pFDiVzgx",
        long_values: VALUES,
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let mut out = write_options(&spec, words);
    let values = Spec {
        values: "odrBYpFDiVzgx",
        long_values: ALL_VALUES,
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    match operands(&values, words).first() {
        Some(file) => out.push(FolderWord::Raw((*file).to_owned())),
        // Without a file operand, patch writes the files the diff names.
        // GNU patch refuses names with `..` or a leading `/`, but Apple's
        // patch follows them, so on macOS those files can't be placed.
        None if apple => out.push(FolderWord::Unknown),
        None => {}
    }
    out
}

/// `wget`'s output options (the cookie, HSTS and rejected-URL files it
/// saves too, and the WARC files named from a prefix), and the outputs a
/// wgetrc command run with `-e`/`--execute` sets (`output_document=F` is
/// `-O F`). wgetrc names ignore case, `_` and `-`. A config file
/// (`--config`) may set anything.
fn wget(words: &[&str]) -> Vec<FolderWord> {
    let mut out = write_options(
        &Spec {
            short: "OPoa",
            long: &[
                "output-document",
                "directory-prefix",
                "output-file",
                "append-output",
                "save-cookies",
                "hsts-file",
                "rejected-log",
            ],
            values: "tTwUeiBlARDIXQ",
            bundles: true,
            abbreviate: true,
            ..Spec::default()
        },
        words,
    );
    out.extend(
        write_options(
            &Spec {
                long: &["warc-file"],
                values: "tTwUeiBlARDIXQOPoa",
                bundles: true,
                abbreviate: true,
                ..Spec::default()
            },
            words,
        )
        .into_iter()
        .map(parent_of_raw),
    );
    let commands = write_options(
        &Spec {
            short: "e",
            long: &["execute"],
            values: "tTwUiBlARDIXQOPoa",
            bundles: true,
            abbreviate: true,
            ..Spec::default()
        },
        words,
    );
    for command in commands {
        let FolderWord::Raw(raw) = command else {
            out.push(FolderWord::Unknown);
            continue;
        };
        let Some(text) = decode_literal_word(&raw) else {
            out.push(FolderWord::Unknown);
            continue;
        };
        let Some((name, value)) = text.split_once('=') else {
            continue;
        };
        let name: String = name
            .chars()
            .filter(|ch| !matches!(ch, '_' | '-') && !ch.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        let value = FolderWord::Raw(super::super::indirect::quote(value.trim()));
        match name.as_str() {
            "outputdocument" | "dirprefix" | "logfile" | "appendoutput" | "savecookies"
            | "hstsfile" | "rejectedlog" => out.push(value),
            "warcfile" => out.push(parent_of_raw(value)),
            _ => {}
        }
    }
    let config = write_options(
        &Spec {
            long: &["config"],
            values: "tTwUeiBlARDIXQOPoa",
            bundles: true,
            abbreviate: true,
            ..Spec::default()
        },
        words,
    );
    if !config.is_empty() {
        out.push(FolderWord::Unknown);
    }
    out
}

/// The local destination of `scp SOURCE… TARGET`: its last operand, unless
/// that names a remote `host:path`.
pub(super) fn scp_options() -> Spec {
    Spec {
        values: "cFiJloPSDX",
        bundles: true,
        ..Spec::default()
    }
}

fn scp(words: &[&str]) -> Vec<FolderWord> {
    let operands = operands(&scp_options(), words);
    let Some((target, _)) = operands
        .split_last()
        .filter(|(_, sources)| !sources.is_empty())
    else {
        return Vec::new();
    };
    let remote = decode_literal_word(target).is_some_and(|text| {
        text.split_once(':')
            .is_some_and(|(host, _)| !host.contains('/'))
    });
    if remote {
        Vec::new()
    } else {
        vec![FolderWord::Raw((*target).to_owned())]
    }
}

/// `unzip -:` keeps `../` in member names, so it may write anywhere. (An
/// option word with an expansion is already unknown to the folder options.)
fn unzip(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        values: "dP",
        bundles: true,
        ..Spec::default()
    };
    let anywhere = option_words(&spec, words).any(|raw| {
        decode_literal_word(raw).is_some_and(|word| {
            word.strip_prefix('-').is_some_and(|letters| {
                !letters.starts_with('-')
                    && letters
                        .chars()
                        .take_while(|letter| !spec.values.contains(*letter))
                        .any(|letter| letter == ':')
            })
        })
    });
    if anywhere {
        vec![FolderWord::Unknown]
    } else {
        Vec::new()
    }
}

/// `cpio -i` keeps absolute member names unless told not to, so it may
/// write anywhere; `-p` copies into its operand, `-D` and `-O` name a
/// folder and an archive it writes, and in copy-out mode (`-o`) so does
/// `-F`.
fn cpio(words: &[&str]) -> Vec<FolderWord> {
    const LONG_VALUES: &[&str] = &[
        "block-size",
        "directory",
        "file",
        "format",
        "io-size",
        "message",
        "owner",
        "pattern-file",
        "rsh-command",
        "rename-batch-file",
    ];
    let values = Spec {
        values: "DOHEFMRCI",
        long_values: LONG_VALUES,
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let mut extract = false;
    let mut list = false;
    let mut pass = false;
    let mut create = false;
    let mut relative = false;
    let mut unknown_option = false;
    for raw in option_words(&values, words) {
        let Some(word) = decode_literal_word(raw) else {
            unknown_option |= literal_start(raw).starts_with('-');
            continue;
        };
        match word.as_str() {
            // GNU cpio takes any unique abbreviation of a long option
            // (`--pass`, `--cre`, `--extr`). An ambiguous one is refused,
            // so a prefix of a mode's name counts as that mode.
            _ if word.starts_with("--") => {
                let name = word[2..].split('=').next().unwrap_or_default();
                let names = |option: &str| !name.is_empty() && option.starts_with(name);
                extract |= names("extract");
                list |= names("list");
                pass |= names("pass-through");
                create |= names("create");
                relative |= names("no-absolute-filenames");
            }
            _ if word.starts_with('-') => {
                for letter in word[1..].chars() {
                    match letter {
                        'i' => extract = true,
                        't' => list = true,
                        'p' => pass = true,
                        'o' => create = true,
                        // These take a value; the rest of the word is it.
                        letter if values.values.contains(letter) => break,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    // The archive `-F` names is written in copy-out mode and read otherwise.
    let spec = if create {
        Spec {
            short: "DOF",
            long: &["directory", "file"],
            values: "HEMRCI",
            ..values
        }
    } else {
        Spec {
            short: "DO",
            long: &["directory"],
            values: "HEFMRCI",
            ..values
        }
    };
    let mut out = write_options(&spec, words);
    // Unknown archive members or options do not hide a named output.
    if unknown_option || (extract && !list && !relative) {
        out.push(FolderWord::Unknown);
    }
    if pass {
        out.extend(
            operands(&values, words)
                .last()
                .map(|dir| FolderWord::Raw((*dir).to_owned())),
        );
    }
    out
}

/// Compressors normally write an output next to each input. When zstd names
/// an output explicitly, count the input's folder separately only if zstd
/// may remove the input. Writing to standard output (`-c`), testing (`-t`),
/// and listing (`-l`, except for lz4) leave the inputs alone; those options are read in the
/// same walk that finds the operands, so an option's value (`-S -c` sets
/// the suffix `-c`) and a file named after `--` don't count. A list of
/// files to compress (`xz --files`, `zstd --filelist`) decides which files
/// are replaced, and the scan doesn't read it.
fn compressor(head: &str, words: &[&str]) -> Vec<FolderWord> {
    let zstd = head.ends_with("zstd") || head == "zstdmt";
    let xz = matches!(head, "xz" | "unxz" | "lzma" | "unlzma");
    // lz4's `-l` compresses in the legacy format; only `--list` lists.
    let lists_with_l = !matches!(head, "lz4" | "unlz4");
    let spec = Spec {
        short: if zstd { "o" } else { "" },
        long: if zstd {
            &["output-dir-flat", "output-dir-mirror"]
        } else {
            &[]
        },
        values: match head {
            "gzip" | "gunzip" => "S",
            "pigz" | "unpigz" => "SAbCIJp",
            "compress" | "uncompress" => "b",
            _ if xz => "SFCTM",
            _ if zstd => "D",
            _ => "",
        },
        long_values: match head {
            "gzip" | "gunzip" => &["suffix"],
            "pigz" | "unpigz" => &[
                "suffix",
                "alias",
                "blocksize",
                "comment",
                "iterations",
                "maxsplits",
                "processes",
            ],
            // `--files[=FILE]` and `--files0[=FILE]` take only an attached
            // value.
            _ if xz => &[
                "suffix",
                "format",
                "check",
                "threads",
                "memlimit",
                "memory",
                "memlimit-compress",
                "memlimit-decompress",
                "block-size",
                "block-list",
            ],
            _ if zstd => &["patch-from", "filelist"],
            _ => &[],
        },
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let lists: &[&str] = if xz {
        &["files", "files0"]
    } else if zstd {
        &["filelist"]
    } else {
        &[]
    };
    let mut leaves_files = false;
    let mut listed = false;
    let mut operands = Vec::new();
    let mut index = 0;
    while let Some(raw) = words.get(index) {
        index += 1;
        if let Some(word) = decode_literal_word(raw) {
            if let Some(long) = word.strip_prefix("--").filter(|long| !long.is_empty()) {
                let name = long.split('=').next().unwrap_or_default();
                // Every prefix of a list option counts; the tools refuse an
                // ambiguous one anyway.
                listed |= !name.is_empty() && lists.iter().any(|list| list.starts_with(name));
                leaves_files |= matches!(name, "stdout" | "to-stdout" | "test" | "list");
            } else if let Some(letters) = word.strip_prefix('-') {
                // Letters before one that takes a value.
                leaves_files |= letters
                    .chars()
                    .take_while(|letter| {
                        !spec.values.contains(*letter) && !spec.short.contains(*letter)
                    })
                    .any(|letter| matches!(letter, 'c' | 't') || (letter == 'l' && lists_with_l));
            }
        }
        match read_word(&spec, raw) {
            Found::End => {
                operands.extend(words[index..].iter().copied());
                break;
            }
            Found::SkipNext | Found::Next => index += 1,
            Found::Attached(_) => {}
            Found::Nothing => {
                let option = decode_literal_word(raw)
                    .is_some_and(|word| word.starts_with('-') && word != "-");
                if !option {
                    operands.push(*raw);
                }
            }
        }
    }
    let mut out = write_options(&spec, words);
    let keeps_input_with_output = zstd && !out.is_empty() && !zstd_may_remove_inputs(&spec, words);
    if !leaves_files && !keeps_input_with_output {
        out.extend(
            operands
                .into_iter()
                .filter(|raw| decode_literal_word(raw).as_deref() != Some("-"))
                .map(|raw| FolderWord::Parent(raw.to_owned())),
        );
    }
    if listed {
        out.push(FolderWord::Unknown);
    }
    out
}

fn zstd_may_remove_inputs(spec: &Spec, words: &[&str]) -> bool {
    let mut args = words.iter();
    while let Some(raw) = args.next() {
        // An expansion can supply `--rm` or change which words are options.
        let Some(word) = decode_literal_word(raw) else {
            return true;
        };
        if word.strip_prefix("--").is_some_and(|name| {
            name == "rm" || (spec.abbreviate && !name.is_empty() && "rm".starts_with(name))
        }) {
            return true;
        }
        match read_word(spec, raw) {
            Found::End => break,
            Found::SkipNext | Found::Next => {
                if args
                    .next()
                    .is_some_and(|value| decode_literal_word(value).is_none())
                {
                    return true;
                }
            }
            Found::Attached(_) | Found::Nothing => {}
        }
    }
    false
}

/// `mktemp` creates a file or folder from its template: in the folder
/// `-p`/`--tmpdir=DIR` names when there is one, in the temp folder without
/// a template, and otherwise where the template says. GNU `-t` puts the
/// template in the temp folder, while BSD `-t PREFIX` takes a prefix for a
/// temp-folder file and still creates every template operand, so each
/// operand after the `-t` value counts.
fn mktemp(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        short: "p",
        long: &["tmpdir"],
        long_values: &["suffix"],
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let folders = write_options(&spec, words);
    if !folders.is_empty() {
        return folders;
    }
    let mut templates = Vec::new();
    let mut options = true;
    let mut index = 0;
    while let Some(raw) = words.get(index) {
        index += 1;
        if options {
            match read_word(&spec, raw) {
                Found::End => {
                    options = false;
                    continue;
                }
                Found::SkipNext | Found::Next => {
                    index += 1;
                    continue;
                }
                Found::Attached(_) => continue,
                Found::Nothing => {}
            }
            if let Some(word) = decode_literal_word(raw).filter(|word| word.starts_with('-')) {
                if word != "-" {
                    // BSD's `-t` at the end of a cluster takes the next
                    // word as its prefix (GNU's template in the temp
                    // folder).
                    if !word.starts_with("--") && word.ends_with('t') {
                        index += 1;
                    }
                    continue;
                }
            }
        }
        templates.push(FolderWord::Parent((*raw).to_owned()));
    }
    templates
}

/// `flock FILE COMMAND…` opens FILE, creating it when it is missing, and
/// leaves it open for the command, which can write it through
/// `/dev/fd/N`. flock reads options only before FILE. `flock N` locks a
/// descriptor the shell already opened.
fn flock(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        values: "wEc",
        long_values: &[
            "timeout",
            "wait",
            "conflict-exit-code",
            "command",
            "start",
            "length",
        ],
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let mut index = 0;
    let file = loop {
        let Some(raw) = words.get(index) else {
            return Vec::new();
        };
        index += 1;
        match read_word(&spec, raw) {
            Found::End => match words.get(index) {
                Some(file) => break *file,
                None => return Vec::new(),
            },
            Found::SkipNext | Found::Next => index += 1,
            Found::Attached(_) => {}
            Found::Nothing => {
                let option = decode_literal_word(raw)
                    .is_some_and(|word| word.starts_with('-') && word != "-");
                if !option {
                    break *raw;
                }
            }
        }
    };
    let descriptor = decode_literal_word(file)
        .is_some_and(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()));
    if descriptor {
        Vec::new()
    } else {
        vec![FolderWord::Raw(file.to_owned())]
    }
}

/// The files `openssl` writes: `-out` and its kin, the random seed file,
/// a CA's serial file (`-CAserial`, or the `.srl` file next to the `-CA`
/// certificate if x509 uses the default), a TLS session or key log file,
/// `ca -outdir` and the `ocsp` request and response files, and a TLS
/// client's or server's `-msgfile` trace.
fn openssl(words: &[&str]) -> Vec<FolderWord> {
    let outputs = Spec {
        long: &[
            "out",
            "keyout",
            "writerand",
            "CAserial",
            "sess_out",
            "keylogfile",
            "outdir",
            "respout",
            "reqout",
            // s_client and s_server write the protocol trace here.
            "msgfile",
        ],
        long_values: &[
            "in",
            "inkey",
            "key",
            "signkey",
            "CA",
            "CAkey",
            "CAform",
            "CAkeyform",
            "days",
            "set_serial",
            "extfile",
            "extensions",
            "subj",
            "nameopt",
            "certopt",
            "passin",
            "passout",
            "inform",
            "outform",
            "rand",
            "config",
            "section",
            "provider",
            "provider-path",
            "propquery",
        ],
        single_dash_long: true,
        ..Spec::default()
    };
    let mut out = write_options(&outputs, words);
    if words
        .first()
        .and_then(|raw| decode_literal_word(raw))
        .as_deref()
        == Some("x509")
        && !option_words(&outputs, words).any(|raw| {
            decode_literal_word(raw).is_some_and(|word| {
                word.starts_with('-')
                    && matches!(
                        word.trim_start_matches('-').split('=').next(),
                        Some("CAserial" | "set_serial")
                    )
            })
        })
    {
        let ca = Spec {
            long: &["CA"],
            long_values: &[
                "out",
                "keyout",
                "writerand",
                "CAserial",
                "sess_out",
                "keylogfile",
                "outdir",
                "respout",
                "reqout",
                "msgfile",
                "in",
                "inkey",
                "key",
                "signkey",
                "CAkey",
                "CAform",
                "CAkeyform",
                "days",
                "set_serial",
                "extfile",
                "extensions",
                "subj",
                "nameopt",
                "certopt",
                "passin",
                "passout",
                "inform",
                "outform",
                "rand",
                "config",
                "section",
                "provider",
                "provider-path",
                "propquery",
            ],
            ..outputs
        };
        out.extend(write_options(&ca, words).into_iter().map(parent_of_raw));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{patch, FolderWord};

    /// Apple's patch writes the names in the diff, even ones that climb
    /// out with `..`, so without a file operand the files are unknown
    /// there; GNU patch refuses such names.
    #[test]
    fn patch_without_a_file_is_unknown_only_for_apples_patch() {
        for words in [&["-p1", "-i", "fix.diff"][..], &["-p0"][..], &[][..]] {
            assert_eq!(patch(words, true), [FolderWord::Unknown], "{words:?}");
            assert!(patch(words, false).is_empty(), "{words:?}");
        }
        assert_eq!(
            patch(&["-p1", "f", "fix.diff"], true),
            [FolderWord::Raw("f".to_owned())]
        );
    }
}
