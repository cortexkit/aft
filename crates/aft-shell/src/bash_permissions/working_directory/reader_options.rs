//! The options each known reader may carry and still only read.
//!
//! Every list names options that read, print or format and never create,
//! change or delete a file or run another program. An option whose value is
//! taken from the next word by one implementation (GNU) but is a plain flag in
//! another (BSD, as macOS ships) is listed as a flag, so the next word is still
//! checked as an option or operand. Listing it as taking a value would let
//! that word pass unchecked.

/// How one reader spells its options.
#[derive(Default)]
pub(super) struct Options {
    /// Single letters that take no value. Digits allow counts such as
    /// `head -20`.
    pub flags: &'static str,
    /// Single letters whose value is the rest of the word, or the next word
    /// when nothing follows the letter.
    pub valued: &'static str,
    /// Single letters whose value can only follow in the same word (`-uno`);
    /// they never take the next word.
    pub attached: &'static str,
    /// Single letters among `flags` that GNU reads with a value, the rest of
    /// the word or else the next word, where BSD reads a plain flag
    /// (`ls -w 80`, `grep -C 3`). Only the check of the trees a recursive
    /// reader walks reads them both ways.
    pub gnu_valued: &'static str,
    /// Long options that take no value.
    pub long_flags: &'static [&'static str],
    /// Long options whose value follows `=` or is the next word.
    pub long_valued: &'static [&'static str],
    /// Long options whose value can only follow `=`.
    pub long_optional: &'static [&'static str],
    /// Whole words with one dash and no value, as `find` and `test` read
    /// them (`-print`, `-eq`). A program with these lists takes no letter
    /// groups.
    pub words: &'static [&'static str],
    /// Whole words with one dash whose value is the next word (`-name x`).
    pub valued_words: &'static [&'static str],
    /// `--` ends the options; every later word is an operand.
    pub double_dash: bool,
}

/// The option rules for `program`, a reader that the line's working folder
/// may be read by. `None` for every other program.
pub(super) fn for_program(program: &str) -> Option<Options> {
    let options = match program {
        "cat" => Options {
            flags: "AbeElnstTuv",
            long_flags: &[
                "show-all",
                "number-nonblank",
                "show-ends",
                "number",
                "squeeze-blank",
                "show-tabs",
                "show-nonprinting",
            ],
            double_dash: true,
            ..Options::default()
        },
        "ls" => Options {
            flags: "1aAbBcCdfFgGhHiklLmnopqrRsStTuUvwxX",
            gnu_valued: "Tw",
            long_flags: &[
                "all",
                "almost-all",
                "author",
                "directory",
                "dereference",
                "dereference-command-line",
                "escape",
                "file-type",
                "full-time",
                "group-directories-first",
                "hide-control-chars",
                "human-readable",
                "ignore-backups",
                "inode",
                "literal",
                "no-group",
                "numeric-uid-gid",
                "quote-name",
                "recursive",
                "reverse",
                "show-control-chars",
                "si",
                "size",
            ],
            long_valued: &[
                "block-size",
                "format",
                "hide",
                "ignore",
                "indicator-style",
                "quoting-style",
                "sort",
                "tabsize",
                "time",
                "time-style",
                "width",
            ],
            long_optional: &["classify", "color", "colour", "hyperlink"],
            double_dash: true,
            ..Options::default()
        },
        "grep" | "egrep" | "fgrep" => Options {
            flags: "0123456789abcCEFGhHiIJlLnoOpPqrRsSTuUvVwxyzZ",
            valued: "ABdDefm",
            gnu_valued: "C",
            long_flags: &[
                "basic-regexp",
                "byte-offset",
                "count",
                "dereference-recursive",
                "extended-regexp",
                "files-with-matches",
                "files-without-match",
                "fixed-strings",
                "ignore-case",
                "initial-tab",
                "invert-match",
                "line-buffered",
                "line-number",
                "line-regexp",
                "no-filename",
                "no-ignore-case",
                "no-messages",
                "null",
                "null-data",
                "only-matching",
                "perl-regexp",
                "quiet",
                "recursive",
                "silent",
                "text",
                "with-filename",
                "word-regexp",
            ],
            long_valued: &[
                "after-context",
                "before-context",
                "binary-files",
                "devices",
                "directories",
                "exclude",
                "exclude-dir",
                "exclude-from",
                "file",
                "include",
                "label",
                "max-count",
                "regexp",
            ],
            long_optional: &["color", "colour", "context"],
            double_dash: true,
            ..Options::default()
        },
        "head" => Options {
            flags: "0123456789qvz",
            valued: "cn",
            long_flags: &["quiet", "silent", "verbose", "zero-terminated"],
            long_valued: &["bytes", "lines"],
            double_dash: true,
            ..Options::default()
        },
        "tail" => Options {
            flags: "0123456789fFqrvz",
            valued: "bcns",
            long_flags: &["quiet", "retry", "silent", "verbose", "zero-terminated"],
            long_valued: &[
                "bytes",
                "lines",
                "max-unchanged-stats",
                "pid",
                "sleep-interval",
            ],
            long_optional: &["follow"],
            double_dash: true,
            ..Options::default()
        },
        "wc" => Options {
            flags: "clLmw",
            long_flags: &["bytes", "chars", "lines", "max-line-length", "words"],
            long_valued: &["files0-from", "total"],
            double_dash: true,
            ..Options::default()
        },
        // GNU `-f` and `-t` are flags; BSD reads a format after them, which
        // is then checked as an operand.
        "stat" => Options {
            flags: "FfLlnqrstx",
            valued: "c",
            long_flags: &["dereference", "file-system", "terse"],
            long_valued: &["format", "printf"],
            long_optional: &["cached"],
            double_dash: true,
            ..Options::default()
        },
        "du" => Options {
            flags: "0aAbcDghHklLmnPrsSx",
            valued: "BdItX",
            long_flags: &[
                "all",
                "apparent-size",
                "bytes",
                "count-links",
                "dereference",
                "dereference-args",
                "human-readable",
                "inodes",
                "no-dereference",
                "null",
                "one-file-system",
                "separate-dirs",
                "si",
                "summarize",
                "total",
            ],
            long_valued: &[
                "block-size",
                "exclude",
                "exclude-from",
                "files0-from",
                "max-depth",
                "threshold",
                "time-style",
            ],
            long_optional: &["time"],
            double_dash: true,
            ..Options::default()
        },
        // `-l` (`--paginate`) runs `pr`, so it is left out.
        "diff" => Options {
            flags: "abBcdeEfhHinNpqrsStTuwy",
            valued: "CDFILSUWxX",
            long_flags: &[
                "brief",
                "ed",
                "expand-tabs",
                "ignore-all-space",
                "ignore-blank-lines",
                "ignore-case",
                "ignore-file-name-case",
                "ignore-space-change",
                "ignore-tab-expansion",
                "ignore-trailing-space",
                "initial-tab",
                "left-column",
                "minimal",
                "new-file",
                "no-dereference",
                "no-ignore-file-name-case",
                "normal",
                "rcs",
                "recursive",
                "report-identical-files",
                "show-c-function",
                "side-by-side",
                "speed-large-files",
                "strip-trailing-cr",
                "suppress-blank-empty",
                "suppress-common-lines",
                "text",
                "unidirectional-new-file",
            ],
            long_valued: &[
                "exclude",
                "exclude-from",
                "from-file",
                "horizon-lines",
                "ifdef",
                "ignore-matching-lines",
                "label",
                "show-function-line",
                "starting-file",
                "tabsize",
                "to-file",
                "width",
            ],
            long_optional: &["color", "context", "unified"],
            double_dash: true,
            ..Options::default()
        },
        "cmp" => Options {
            flags: "bhlsxz",
            valued: "in",
            long_flags: &["print-bytes", "quiet", "silent", "verbose"],
            long_valued: &["bytes", "ignore-initial"],
            double_dash: true,
            ..Options::default()
        },
        "cut" => Options {
            flags: "nswz",
            valued: "bcdf",
            long_flags: &["complement", "only-delimited", "zero-terminated"],
            long_valued: &[
                "bytes",
                "characters",
                "delimiter",
                "fields",
                "output-delimiter",
            ],
            double_dash: true,
            ..Options::default()
        },
        "tr" => Options {
            flags: "cCdstu",
            long_flags: &["complement", "delete", "squeeze-repeats", "truncate-set1"],
            double_dash: true,
            ..Options::default()
        },
        "basename" => Options {
            flags: "az",
            valued: "s",
            long_flags: &["multiple", "zero"],
            long_valued: &["suffix"],
            double_dash: true,
            ..Options::default()
        },
        "dirname" => Options {
            flags: "z",
            long_flags: &["zero"],
            double_dash: true,
            ..Options::default()
        },
        "pwd" => Options {
            flags: "LP",
            ..Options::default()
        },
        "readlink" => Options {
            flags: "efmnqsvz",
            long_flags: &[
                "canonicalize",
                "canonicalize-existing",
                "canonicalize-missing",
                "no-newline",
                "quiet",
                "silent",
                "verbose",
                "zero",
            ],
            double_dash: true,
            ..Options::default()
        },
        "realpath" => Options {
            flags: "eLmPqsz",
            long_flags: &[
                "canonicalize-existing",
                "canonicalize-missing",
                "logical",
                "no-symlinks",
                "physical",
                "quiet",
                "strip",
                "zero",
            ],
            long_valued: &["relative-base", "relative-to"],
            double_dash: true,
            ..Options::default()
        },
        "uname" => Options {
            flags: "aimnoprsv",
            long_flags: &[
                "all",
                "hardware-platform",
                "kernel-name",
                "kernel-release",
                "kernel-version",
                "machine",
                "nodename",
                "operating-system",
                "processor",
            ],
            double_dash: true,
            ..Options::default()
        },
        "which" => Options {
            flags: "as",
            long_flags: &[
                "all",
                "show-dot",
                "show-tilde",
                "skip-alias",
                "skip-dot",
                "skip-tilde",
                "tty-only",
            ],
            double_dash: true,
            ..Options::default()
        },
        "md5sum" | "sha1sum" | "sha256sum" | "sha512sum" => Options {
            flags: "bctwz",
            long_flags: CHECKSUM_LONG_FLAGS,
            double_dash: true,
            ..Options::default()
        },
        "shasum" => Options {
            flags: "0bcpstUw",
            valued: "a",
            long_flags: CHECKSUM_LONG_FLAGS,
            long_valued: &["algorithm"],
            double_dash: true,
            ..Options::default()
        },
        "cksum" => Options {
            flags: "crz",
            valued: "alo",
            long_flags: CHECKSUM_LONG_FLAGS,
            long_valued: &["algorithm", "length"],
            double_dash: true,
            ..Options::default()
        },
        // bash's `printf` has one option, `-v`, which sets a variable.
        "printf" => Options {
            double_dash: true,
            ..Options::default()
        },
        // `-v` and `-R` are left out: bash evaluates an array subscript in
        // their operand, which can run a command substitution.
        "test" | "[" => Options {
            words: &[
                "-a", "-b", "-c", "-d", "-e", "-ef", "-eq", "-f", "-g", "-G", "-ge", "-gt", "-h",
                "-k", "-L", "-le", "-lt", "-n", "-N", "-ne", "-nt", "-o", "-O", "-ot", "-p", "-r",
                "-s", "-S", "-t", "-u", "-w", "-x", "-z",
            ],
            ..Options::default()
        },
        "find" => FIND,
        "file" => Options {
            // `-C` compiles a magic file, and `-p` sets access times back.
            flags: "0bcdEhikLlNnrsSvzZ",
            valued: "eFfmP",
            long_flags: &[
                "apple",
                "brief",
                "checking-printout",
                "debug",
                "dereference",
                "extension",
                "keep-going",
                "list",
                "mime",
                "mime-encoding",
                "mime-type",
                "no-buffer",
                "no-dereference",
                "no-pad",
                "no-sandbox",
                "print0",
                "raw",
                "special-files",
                "uncompress",
                "uncompress-noreport",
            ],
            long_valued: &[
                "exclude",
                "exclude-quiet",
                "files-from",
                "magic-file",
                "parameter",
                "separator",
            ],
            double_dash: true,
            ..Options::default()
        },
        "sort" => Options {
            // `-o` names an output file, and `-T` a folder for temporary
            // files.
            flags: "bcCdfghiMmnrRsuVz",
            valued: "ktS",
            long_flags: &[
                "debug",
                "dictionary-order",
                "general-numeric-sort",
                "human-numeric-sort",
                "ignore-case",
                "ignore-leading-blanks",
                "ignore-nonprinting",
                "merge",
                "month-sort",
                "numeric-sort",
                "random-sort",
                "reverse",
                "stable",
                "unique",
                "version-sort",
                "zero-terminated",
            ],
            long_valued: &[
                "batch-size",
                "buffer-size",
                "field-separator",
                "files0-from",
                "key",
                "parallel",
                "random-source",
                "sort",
            ],
            long_optional: &["check"],
            double_dash: true,
            ..Options::default()
        },
        // `-i` edits in place, `-f` reads the script from a file, and `-l`
        // takes a value in GNU sed but not in BSD sed, which would move the
        // script to another word.
        "sed" => Options {
            flags: "nErsuz",
            valued: "e",
            long_flags: &[
                "debug",
                "null-data",
                "posix",
                "quiet",
                "regexp-extended",
                "sandbox",
                "separate",
                "silent",
                "unbuffered",
                "zero-terminated",
            ],
            long_valued: &["expression", "line-length"],
            double_dash: true,
            ..Options::default()
        },
        _ => return None,
    };
    Some(options)
}

const CHECKSUM_LONG_FLAGS: &[&str] = &[
    "base64",
    "binary",
    "check",
    "ignore-missing",
    "quiet",
    "raw",
    "status",
    "strict",
    "tag",
    "text",
    "untagged",
    "warn",
    "zero",
];

/// `find` reads single-dash words. `-delete`, `-exec`, `-execdir`, `-ok`,
/// `-okdir`, `-fprint`, `-fprint0`, `-fprintf` and `-fls` are left out.
/// `-depth` is a flag in GNU find and may take a number in BSD find, so it
/// is a flag here. `--` is not read as the end of options: find reads its
/// expression after it.
const FIND: Options = Options {
    flags: "",
    valued: "",
    attached: "",
    gnu_valued: "",
    long_flags: &[],
    long_valued: &[],
    long_optional: &[],
    words: &[
        "-H",
        "-L",
        "-P",
        "-E",
        "-X",
        "-s",
        "-x",
        "-O0",
        "-O1",
        "-O2",
        "-O3",
        "-a",
        "-and",
        "-o",
        "-or",
        "-not",
        "-true",
        "-false",
        "-print",
        "-print0",
        "-ls",
        "-prune",
        "-quit",
        "-empty",
        "-depth",
        "-d",
        "-follow",
        "-xdev",
        "-mount",
        "-daystart",
        "-nouser",
        "-nogroup",
        "-readable",
        "-writable",
        "-executable",
        "-noleaf",
        "-ignore_readdir_race",
        "-noignore_readdir_race",
    ],
    valued_words: &[
        "-amin",
        "-anewer",
        "-atime",
        "-cmin",
        "-cnewer",
        "-ctime",
        "-f",
        "-fstype",
        "-gid",
        "-group",
        "-ilname",
        "-iname",
        "-inum",
        "-ipath",
        "-iregex",
        "-iwholename",
        "-links",
        "-lname",
        "-maxdepth",
        "-mindepth",
        "-mmin",
        "-mtime",
        "-name",
        "-newer",
        "-newerct",
        "-newermt",
        "-path",
        "-perm",
        "-printf",
        "-regex",
        "-regextype",
        "-samefile",
        "-size",
        "-type",
        "-uid",
        "-used",
        "-user",
        "-wholename",
        "-xtype",
    ],
    double_dash: false,
};
