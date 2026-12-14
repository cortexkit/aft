//! Files and folders a tool writes that an operand or an output option
//! names: `rsync`'s destination, the archive `tar -c`, `zip` and `7z a`
//! write, the folder `7z x -o` fills, the operands of `cmake -E copy` and
//! its kin, an install prefix or output folder defined for `cmake`,
//! `curl -o`, `tee`'s files, a C compiler's `-o`, and the folders
//! `python3 -m venv` and `python3 -m pip -t` fill. The scan checks each
//! like a file command's operand; a value it can't place leaves the line's
//! directory unknown.

use super::{
    join, literal_start, option_words, read_word, tar_letters, write_options, FolderWord, Found,
    OutputScan, Spec,
};
use crate::bash_parse::decode_literal_word;

/// The files and folders `head words…` (its words as written) writes
/// through an operand or an output option.
pub(super) fn output_paths(head: &str, words: &[&str], scan: OutputScan) -> Vec<FolderWord> {
    match head {
        "rsync" => rsync(words, scan),
        "tar" | "bsdtar" | "gtar" => tar_archive(words),
        // Check the archive and files, plus any separately named output archive.
        "zip" => operands(
            words,
            Some(&Spec {
                short: "O",
                long: &["out", "output-file"],
                ..Spec::default()
            }),
        ),
        "tee" => operands(words, None),
        "7z" | "7za" | "7zr" | "7zz" => seven_zip(words),
        "cmake" => cmake(words),
        "curl" => curl(words),
        "cc" | "gcc" | "clang" | "c++" | "g++" | "clang++" => compiler(words),
        _ if python(head) => python_module(words),
        _ => Vec::new(),
    }
}

fn compiler(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        short: "o",
        long: &["output"],
        values: "IDLlUBx",
        ..Spec::default()
    };
    let mut out = Vec::new();
    let mut args = words.iter().copied();
    while let Some(raw) = args.next() {
        let literal = decode_literal_word(raw);
        let text = literal.as_deref().unwrap_or_else(|| literal_start(raw));
        if matches!(
            text,
            "-aux-info" | "-serialize-diagnostics" | "--serialize-diagnostics"
        ) || matches!(text, "-MF" | "-MJ")
        {
            out.extend(args.next().map(|value| FolderWord::Raw(value.to_owned())));
            continue;
        }
        if let Some(value) = text
            .strip_prefix("-MF")
            .or_else(|| text.strip_prefix("-MJ"))
        {
            out.push(match literal {
                Some(_) => FolderWord::Raw(super::super::indirect::quote(value)),
                None if raw.starts_with("-MF") || raw.starts_with("-MJ") => {
                    FolderWord::Raw(raw[3..].to_owned())
                }
                None => FolderWord::Unknown,
            });
            continue;
        }
        match text {
            "-Xclang" | "-Xlinker" | "-isystem" | "-iquote" | "-idirafter" | "-include"
            | "-imacros" | "-MT" | "-MQ" | "--sysroot" | "-target" => {
                args.next();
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

/// File operands and the values of any output options. Unless an option
/// consumes it, a word with an expansion counts as a file name.
fn operands(words: &[&str], spec: Option<&Spec>) -> Vec<FolderWord> {
    let mut out = Vec::new();
    let mut options = true;
    let mut words = words.iter();
    while let Some(raw) = words.next() {
        if let Some(spec) = spec.filter(|_| options) {
            match read_word(spec, raw) {
                Found::Attached(value) => {
                    out.push(value);
                    continue;
                }
                Found::Next => {
                    out.extend(
                        words
                            .next()
                            .map(|value| FolderWord::Raw((*value).to_owned())),
                    );
                    continue;
                }
                _ => {}
            }
        }
        match decode_literal_word(raw) {
            Some(word) if options && word == "--" => options = false,
            Some(word) if options && word.starts_with('-') && word != "-" => {}
            _ => out.push(FolderWord::Raw((*raw).to_owned())),
        }
    }
    out
}

enum RsyncReceiver<'a> {
    Remote,
    Local(&'a str),
    Unknown,
}

/// Where `rsync` may write, in every way it may read the words. Only a
/// known remote receiver rules out local receiver-side writes.
fn rsync(words: &[&str], scan: OutputScan) -> Vec<FolderWord> {
    let decoded: Vec<Option<String>> = words.iter().map(|word| decode_literal_word(word)).collect();
    let Some(readings) = super::super::copy_options::readings("rsync", &decoded) else {
        return vec![FolderWord::Unknown];
    };
    let mut out = Vec::new();
    for reading in &readings {
        let destination = reading
            .split()
            .map(|(destination, _)| destination.as_deref());
        let receiver = match destination.flatten() {
            Some(text)
                if text
                    .split_once(':')
                    .is_some_and(|(host, _)| !host.is_empty() && !host.contains('/')) =>
            {
                RsyncReceiver::Remote
            }
            Some(text) => RsyncReceiver::Local(text),
            None => RsyncReceiver::Unknown,
        };
        let base = match receiver {
            RsyncReceiver::Local(text) => {
                Some(FolderWord::Raw(super::super::indirect::quote(text)))
            }
            RsyncReceiver::Remote | RsyncReceiver::Unknown => None,
        };
        let check_receiver = match (&receiver, scan) {
            (RsyncReceiver::Remote, _) => false,
            (RsyncReceiver::Local(_), _) | (_, OutputScan::Full) => true,
            (
                RsyncReceiver::Unknown,
                OutputScan::Refusal {
                    trust_directory_vars,
                },
            ) => reading
                .rsync_last_operand
                .filter(|_| reading.operands.len() > 1)
                .is_some_and(|index| known_local_expansion(words[index], trust_directory_vars)),
        };
        for (option, value) in &reading.auxiliary_outputs {
            let receiver_side = matches!(*option, "backup-dir" | "partial-dir" | "temp-dir");
            if receiver_side && !check_receiver {
                continue;
            }
            let Some(path) = value.as_deref() else {
                out.push(FolderWord::Unknown);
                continue;
            };
            let raw = super::super::indirect::quote(path);
            if matches!(*option, "write-batch" | "only-write-batch") {
                out.push(FolderWord::Parent(raw)); // Rsync also creates a .sh beside the batch.
                continue;
            }
            if receiver_side && base.is_some() {
                out.push(join(base.clone(), FolderWord::Raw(raw.clone())));
            }
            out.push(FolderWord::Raw(raw));
        }
        if check_receiver {
            // A relative link-dest is based at the destination. If that base
            // is unknown, keep the named directory and ask about the command.
            for dir in &reading.link_destinations {
                out.push(match dir {
                    Some(dir) => join(
                        base.clone(),
                        FolderWord::Raw(super::super::indirect::quote(dir)),
                    ),
                    None => FolderWord::Unknown,
                });
            }
        }
        if matches!(receiver, RsyncReceiver::Unknown) && destination.is_some() {
            out.push(FolderWord::Unknown);
        }
        out.extend(base);
    }
    out
}

/// A quoted scalar starting with `/` cannot become rsync's `host:path`
/// spelling. HOME and PWD are only useful as prefixes while we can still
/// trust the shell's starting values for them.
/// An unquoted expansion could split into several arguments.
fn known_local_expansion(raw: &str, trust_directory_vars: bool) -> bool {
    let Some(quoted) = raw
        .strip_prefix('"')
        .and_then(|tail| tail.strip_suffix('"'))
    else {
        return false;
    };
    !quoted.contains(['"', '@'])
        && (quoted.starts_with('/')
            || trust_directory_vars
                && ["$PWD/", "${PWD}/", "$HOME/", "${HOME}/"]
                    .iter()
                    .any(|prefix| quoted.starts_with(prefix)))
}

/// The archive file (`-f`, `--file`) a `tar` that creates or changes an
/// archive writes. One that only extracts, lists or compares reads it; a
/// line where the scan sees no mode is read as writing.
fn tar_archive(words: &[&str]) -> Vec<FolderWord> {
    const VALUES: &str = "bCFfgHIKLNTVX";
    const LONG_VALUES: &[&str] = &[
        "blocking-factor",
        "directory",
        "exclude",
        "exclude-from",
        "file",
        "files-from",
        "format",
        "group",
        "group-map",
        "index-file",
        "info-script",
        "label",
        "listed-incremental",
        "mode",
        "mtime",
        "newer",
        "newer-mtime",
        "owner",
        "owner-map",
        "rsh-command",
        "strip-components",
        "suffix",
        "tape-length",
        "to-command",
        "transform",
        "use-compress-program",
        "volno-file",
        "xform",
    ];
    let options = Spec {
        values: VALUES,
        long_values: LONG_VALUES,
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let mut writes = false;
    let mut reads = false;
    let old_style = words
        .first()
        .and_then(|raw| decode_literal_word(raw))
        .filter(|text| !text.starts_with('-'));
    let (_, index) = tar_letters(&options, words);
    let rest = words.get(index..).unwrap_or_default();
    for (index, raw) in old_style
        .iter()
        .map(String::as_str)
        .chain(option_words(&options, rest))
        .enumerate()
    {
        let Some(word) = decode_literal_word(raw) else {
            continue;
        };
        if word == "--" {
            break;
        }
        let letters = if let Some(long) = word.strip_prefix("--") {
            match long.split('=').next().unwrap_or_default() {
                "create" | "append" | "update" | "catenate" | "concatenate" | "delete" => {
                    writes = true
                }
                "extract" | "get" | "list" | "diff" | "compare" => reads = true,
                _ => {}
            }
            continue;
        } else if let Some(letters) = word.strip_prefix('-') {
            letters
        } else if index == 0 && old_style.is_some() {
            // Old-style letters without a dash.
            word.as_str()
        } else {
            continue;
        };
        for letter in letters.chars() {
            match letter {
                'c' | 'r' | 'u' | 'A' => writes = true,
                'x' | 't' | 'd' => reads = true,
                _ => {}
            }
            // After a dash the rest of the word is this letter's value.
            if word.starts_with('-') && VALUES.contains(letter) {
                break;
            }
        }
    }
    let spec = if reads && !writes {
        Spec {
            long: &["index-file", "volno-file"],
            ..options
        }
    } else {
        Spec {
            short: "fg",
            long: &["file", "listed-incremental", "index-file", "volno-file"],
            values: "bCFHIKLNTVX",
            ..options
        }
    };
    let (mut out, _) = tar_letters(&spec, words);
    out.extend(write_options(&spec, rest));
    out
}

/// `7z COMMAND [SWITCHES] ARCHIVE [FILES]`: the `-o` folder an extraction
/// fills, the `-w` working folder, and the archive of a command that
/// writes it (`a`, `u`, `d`, `rn`). Switch names ignore case and values
/// are attached. `-sdel` deletes the sources after archiving them.
fn seven_zip(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        short: "oOwW",
        ..Spec::default()
    };
    let mut out = Vec::new();
    let mut operands = Vec::new();
    let mut options = true;
    let mut deletes_sources = false;
    for raw in words {
        let decoded = decode_literal_word(raw);
        if options && decoded.as_deref() == Some("--") {
            options = false;
            continue;
        }
        let text = decoded.as_deref().unwrap_or_else(|| literal_start(raw));
        if options && text.starts_with('-') && text != "-" {
            deletes_sources |= text.eq_ignore_ascii_case("-sdel");
            if let Found::Attached(value) = read_word(&spec, raw) {
                out.push(value);
            }
        } else {
            operands.push(*raw);
        }
    }
    match operands.first().map(|command| decode_literal_word(command)) {
        Some(None) => out.push(FolderWord::Unknown),
        Some(Some(command))
            if matches!(
                command.to_ascii_lowercase().as_str(),
                "a" | "u" | "d" | "rn"
            ) =>
        {
            out.extend(
                operands
                    .get(1)
                    .map(|archive| FolderWord::Raw((*archive).to_owned())),
            );
        }
        _ => {}
    }
    if deletes_sources {
        out.extend(operands.into_iter().skip(2).map(|source| {
            if decode_literal_word(source).is_some_and(|text| text.starts_with('@')) {
                // A list file names the sources; the scan doesn't read it.
                FolderWord::Unknown
            } else {
                FolderWord::Raw(source.to_owned())
            }
        }));
    }
    out
}

/// Cache entries that name a folder cmake installs or builds into.
const CMAKE_FOLDERS: &[&str] = &[
    "CMAKE_INSTALL_PREFIX",
    "CMAKE_STAGING_PREFIX",
    "CMAKE_RUNTIME_OUTPUT_DIRECTORY",
    "CMAKE_LIBRARY_OUTPUT_DIRECTORY",
    "CMAKE_ARCHIVE_OUTPUT_DIRECTORY",
];

/// `cmake -E TOOL ARGS…`: the operands of the tools that copy, move,
/// create, touch or remove files, or make an archive. Otherwise the
/// folders a `-D` definition of one of [`CMAKE_FOLDERS`] names
/// (`-DCMAKE_INSTALL_PREFIX=DIR`, `-D CMAKE_INSTALL_PREFIX:PATH=DIR`).
fn cmake(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        long: &["trace-redirect", "profiling-output", "graphviz"],
        long_values: &[
            "toolchain",
            "install-prefix",
            "trace-source",
            "profiling-format",
            "preset",
            "build",
            "install",
            "prefix",
        ],
        values: "DSBGCATU",
        ..Spec::default()
    };
    let mut args = words.iter().enumerate();
    let mut exec = None;
    while let Some((at, raw)) = args.next() {
        if decode_literal_word(raw).as_deref() == Some("-E") {
            exec = Some(at);
            break;
        }
        match read_word(&spec, raw) {
            Found::End => break,
            Found::SkipNext | Found::Next => {
                args.next();
            }
            _ => {}
        }
    }
    if let Some(at) = exec {
        let Some(tool) = words.get(at + 1) else {
            return Vec::new();
        };
        return match decode_literal_word(tool).as_deref() {
            None => vec![FolderWord::Unknown],
            // A symlink stores the target as text; only the link path is
            // written. A hardlink also changes the source's link count.
            Some("create_symlink") => words
                .get(at + 3)
                .map(|link| FolderWord::Raw((*link).to_owned()))
                .into_iter()
                .collect(),
            Some("create_hardlink") => words[at + 2..]
                .iter()
                .map(|word| FolderWord::Raw((*word).to_owned()))
                .collect(),
            Some(
                "copy"
                | "copy_if_different"
                | "copy_if_newer"
                | "copy_directory"
                | "copy_directory_if_different"
                | "copy_directory_if_newer"
                | "rename"
                | "make_directory"
                | "touch"
                | "touch_nocreate"
                | "remove"
                | "remove_directory"
                | "rm"
                | "tar",
            ) => operands(&words[at + 2..], None),
            Some(_) => Vec::new(),
        };
    }
    let mut out = write_options(&spec, words);
    let mut index = 0;
    while let Some(raw) = words.get(index) {
        index += 1;
        let decoded = decode_literal_word(raw);
        let start = decoded.as_deref().unwrap_or_else(|| literal_start(raw));
        // The definition, and the length of the option before it.
        let (definition, skip) = match start {
            "-D" if decoded.is_some() => match words.get(index) {
                Some(next) => {
                    index += 1;
                    (*next, 0)
                }
                None => continue,
            },
            _ if start.starts_with("-D") => (*raw, 2),
            _ => {
                match read_word(&spec, raw) {
                    Found::End => break,
                    Found::SkipNext | Found::Next => index += 1,
                    _ => {}
                }
                continue;
            }
        };
        if let Some(folder) = cmake_definition(definition, skip) {
            out.push(folder);
        }
    }
    out
}

/// The folder the definition `NAME[:TYPE]=VALUE` (the shell word `raw`
/// from byte `skip`) names when NAME is one of [`CMAKE_FOLDERS`]. A
/// definition whose name has an expansion may be one.
fn cmake_definition(raw: &str, skip: usize) -> Option<FolderWord> {
    if let Some(text) = decode_literal_word(raw) {
        let (name, value) = text.get(skip..)?.split_once('=')?;
        let name = name.split(':').next().unwrap_or_default();
        return CMAKE_FOLDERS
            .contains(&name)
            .then(|| FolderWord::Raw(super::super::indirect::quote(value)));
    }
    // The name and `=` in the literal start of the word as written leave
    // the value with its quotes and expansions; a word that starts with a
    // quote holds the value inside it.
    let start = literal_start(raw);
    let fixed = start.get(skip..)?;
    let Some((name, _)) = fixed.split_once('=') else {
        // An expansion may finish the name.
        let name = fixed.split(':').next().unwrap_or_default();
        return CMAKE_FOLDERS
            .iter()
            .any(|folder| folder.starts_with(name))
            .then_some(FolderWord::Unknown);
    };
    if !CMAKE_FOLDERS.contains(&name.split(':').next().unwrap_or_default()) {
        return None;
    }
    Some(if raw.starts_with(start) {
        FolderWord::Raw(raw[skip + name.len() + 1..].to_owned())
    } else {
        FolderWord::Unknown
    })
}

/// The files `curl` writes (`-o`, `--dump-header`, `--cookie-jar`, trace
/// and log files, the HSTS, Alt-Svc and TLS session caches it rewrites)
/// and the `--output-dir` folder, which it puts in front of each output
/// name. A config file (`-K`) may set any output, and so may a `-w`
/// format that uses `%output{FILE}`, so those are unknown.
fn curl(words: &[&str]) -> Vec<FolderWord> {
    const VALUES: &str = "AbCdEeFHKmPQrTtUuwXxYyz";
    let files = Spec {
        short: "oDc",
        long: &[
            "output",
            "dump-header",
            "cookie-jar",
            "trace",
            "trace-ascii",
            "stderr",
            "libcurl",
            "etag-save",
            "hsts",
            "alt-svc",
            "ssl-sessions",
        ],
        values: VALUES,
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let folders = Spec {
        long: &["output-dir"],
        values: "AbCdEeFHKmPQrTtUuwXxYyzoDc",
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let files = write_options(&files, words);
    let folders = write_options(&folders, words);
    let mut out = Vec::new();
    for folder in &folders {
        for file in &files {
            out.push(join(Some(folder.clone()), file.clone()));
        }
    }
    out.extend(files);
    out.extend(folders);
    let config = Spec {
        short: "K",
        long: &["config"],
        values: "AbCdEeFHmPQrTtUuwXxYyzoDc",
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    if !write_options(&config, words).is_empty() {
        out.push(FolderWord::Unknown);
    }
    let formats = Spec {
        short: "w",
        long: &["write-out"],
        values: "AbCdEeFHKmPQrTtUuXxYyzoDc",
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    for format in write_options(&formats, words) {
        // `@FILE` reads the format from a file.
        let names_file = match &format {
            FolderWord::Raw(raw) => decode_literal_word(raw)
                .is_none_or(|text| text.starts_with('@') || text.contains("%output{")),
            _ => true,
        };
        if names_file {
            out.push(FolderWord::Unknown);
        }
    }
    out
}

/// Whether `head` names Python (`python3`, `python3.12`).
fn python(head: &str) -> bool {
    head.strip_prefix("python")
        .is_some_and(|rest| rest.chars().all(|ch| ch.is_ascii_digit() || ch == '.'))
}

/// `python3 [OPTIONS] -m MODULE ARGS…`: the folders `venv` creates and
/// the ones `pip` installs into (read as `pip`'s own options).
fn python_module(words: &[&str]) -> Vec<FolderWord> {
    let mut index = 0;
    let module = 'options: loop {
        let Some(word) = words.get(index).and_then(|raw| decode_literal_word(raw)) else {
            return Vec::new();
        };
        index += 1;
        // A script, `-` (standard input) or the end of the options.
        if word == "-" || word == "--" || !word.starts_with('-') {
            return Vec::new();
        }
        if let Some(long) = word.strip_prefix("--") {
            if long == "check-hash-based-pycs" {
                index += 1;
            }
            continue;
        }
        let letters = &word[1..];
        for (at, letter) in letters.char_indices() {
            let rest = &letters[at + letter.len_utf8()..];
            match letter {
                // Code on the command line.
                'c' => return Vec::new(),
                'm' if rest.is_empty() => {
                    let Some(module) = words.get(index).and_then(|raw| decode_literal_word(raw))
                    else {
                        return Vec::new();
                    };
                    index += 1;
                    break 'options module;
                }
                'm' => break 'options rest.to_owned(),
                'W' | 'X' => {
                    if rest.is_empty() {
                        index += 1;
                    }
                    break;
                }
                _ => {}
            }
        }
    };
    let rest = &words[index..];
    match module.as_str() {
        "pip" => super::write_folders("pip", rest),
        "venv" => {
            let mut out = Vec::new();
            let mut options = true;
            let mut words = rest.iter();
            while let Some(raw) = words.next() {
                match decode_literal_word(raw).as_deref() {
                    Some("--") if options => options = false,
                    Some("--prompt") if options => {
                        words.next();
                    }
                    Some(word) if options && word.starts_with('-') => {}
                    _ => out.push(FolderWord::Raw((*raw).to_owned())),
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{output_paths, FolderWord, OutputScan};

    fn paths(head: &str, words: &[&str]) -> Vec<String> {
        output_paths(head, words, OutputScan::Full)
            .into_iter()
            .map(|folder| match folder {
                FolderWord::Raw(raw) => raw,
                FolderWord::Chain(words) => words.join(" | "),
                FolderWord::Unknown | FolderWord::Unreadable => "?".to_owned(),
                FolderWord::Parent(raw) => format!("{raw}/.."),
            })
            .collect()
    }

    #[test]
    fn output_operands_and_options_are_read_as_the_tools_read_them() {
        let cases: &[(&str, &[&str], &[&str])] = &[
            ("rsync", &["-a", "f1", "../o/"], &["../o/"]),
            ("rsync", &["-a", "f1", "d", "--exclude", "x"], &["d", "x"]),
            ("rsync", &["-a", "f1", "host:/o"], &[]),
            ("rsync", &["-a", "f1", "\"$D\""], &["?"]),
            ("tar", &["-czf", "../o/n.tgz", "sub"], &["../o/n.tgz"]),
            ("tar", &["-cf../o/n.tar", "sub"], &["../o/n.tar"]),
            ("tar", &["czf", "../o/n.tgz", "sub"], &["../o/n.tgz"]),
            (
                "tar",
                &["--create", "--file=../o/n.tar", "sub"],
                &["../o/n.tar"],
            ),
            (
                "tar",
                &["-c", "-C", "sub", "-f", "../n.tar", "."],
                &["../n.tar"],
            ),
            // Extracting or listing reads the archive.
            ("tar", &["-xzf", "../o/a.tgz"], &[]),
            ("tar", &["tf", "../o/a.tar"], &[]),
            ("zip", &["-qr", "../o/a.zip", "sub"], &["../o/a.zip", "sub"]),
            ("tee", &["-a", "../o/x", "y"], &["../o/x", "y"]),
            ("7z", &["x", "-y", "a.7z", "-o../o"], &["../o"]),
            ("7z", &["x", "-o\"$D\"", "a.7z"], &["\"$D\""]),
            ("7z", &["a", "-bd", "../o/n.7z", "sub"], &["../o/n.7z"]),
            ("7z", &["l", "../o/n.7z"], &[]),
            ("cmake", &["-E", "copy", "f1", "../o/"], &["f1", "../o/"]),
            ("cmake", &["-E", "make_directory", "../o/m"], &["../o/m"]),
            ("cmake", &["-E", "echo", "../o"], &[]),
            (
                "cmake",
                &["-S", ".", "-DCMAKE_INSTALL_PREFIX=../o"],
                &["../o"],
            ),
            (
                "cmake",
                &["-D", "CMAKE_INSTALL_PREFIX:PATH=../o"],
                &["../o"],
            ),
            ("cmake", &["'-DCMAKE_INSTALL_PREFIX=../o'"], &["../o"]),
            (
                "cmake",
                &["-DCMAKE_INSTALL_PREFIX=\"$HOME\"/t"],
                &["\"$HOME\"/t"],
            ),
            (
                "cmake",
                &["-DCMAKE_INSTALL_PREFIX=../\"$X\""],
                &["../\"$X\""],
            ),
            ("cmake", &["\"-DCMAKE_INSTALL_PREFIX=$X\""], &["?"]),
            ("cmake", &["-DX_B=../o", "-DY=\"$X\""], &[]),
            ("curl", &["-s", "-o", "../o/x", "u"], &["../o/x"]),
            ("curl", &["-so../o/x", "u"], &["../o/x"]),
            ("curl", &["-H", "-o", "-O", "u"], &[]),
            (
                "curl",
                &["--output-dir", "../o", "-o", "x", "u"],
                &["../o | x", "x", "../o"],
            ),
            ("cc", &["-o", "../o/x", "m.c"], &["../o/x"]),
            ("gcc", &["-O2", "-o../o/x", "m.c"], &["../o/x"]),
            (
                "python3",
                &["-m", "venv", "--prompt", "p", "../o/v"],
                &["../o/v"],
            ),
            (
                "python3",
                &["-I", "-m", "pip", "install", "-t", "../o/p", "x"],
                &["../o/p"],
            ),
            ("python3", &["-c", "x", "-m", "venv", "../o/v"], &[]),
            ("python3", &["s.py", "-m", "venv", "../o/v"], &[]),
        ];
        for (head, words, expected) in cases {
            assert_eq!(paths(head, words), *expected, "{head} {words:?}");
        }
    }

    #[test]
    fn archive_options_name_extra_outputs_and_deleted_sources() {
        assert_eq!(paths("7z", &["x", "-O../o", "a.7z"]), ["../o"]);
        assert_eq!(paths("7z", &["x", "-O\"$D\"", "a.7z"]), ["\"$D\""]);
        assert_eq!(
            paths("7z", &["a", "-SdEl", "n.7z", "../o/f"]),
            ["n.7z", "../o/f"]
        );
        assert_eq!(
            paths("7z", &["a", "-sdel", "--", "n.7z", "../o/f"]),
            ["n.7z", "../o/f"]
        );
        assert_eq!(
            paths("7z", &["a", "--", "n.7z", "-sdel", "../o/f"]),
            ["n.7z"]
        );
        for words in [
            ["-O../o/a.zip", "a.zip", "f"].as_slice(),
            ["--output-file=../o/a.zip", "a.zip", "f"].as_slice(),
            ["--output-file", "../o/a.zip", "a.zip", "f"].as_slice(),
        ] {
            assert_eq!(paths("zip", words), ["../o/a.zip", "a.zip", "f"]);
        }
        assert_eq!(
            paths("zip", &["-O\"$PWD/../o\"/a.zip", "a.zip", "f"]),
            ["\"$PWD/../o\"/a.zip", "a.zip", "f"]
        );
    }

    #[test]
    fn rsync_link_dest_is_written_and_copy_dest_is_not() {
        assert_eq!(
            paths("rsync", &["--link-dest=../../o", "f", "dest/"]),
            ["dest/ | ../../o", "dest/"]
        );
        assert_eq!(
            paths("rsync", &["--link-dest", "../../o", "f", "dest/"]),
            ["dest/ | ../../o", "dest/"]
        );
        assert_eq!(
            paths("rsync", &["--copy-dest=../../o", "f", "dest/"]),
            ["dest/"]
        );
        assert_eq!(
            paths("rsync", &["--compare-dest=../../o", "f", "dest/"]),
            ["dest/"]
        );
    }
}
