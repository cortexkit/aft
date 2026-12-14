use super::super::{allowed_options::Options, word, Known, Words};

const GLOBAL: Options = Options::new(
    "qvhV",
    "",
    &[
        "quiet", "verbose", "help", "version", "locked", "offline", "frozen",
    ],
    &["color"],
);

const BUILD: Options = Options::new(
    "qvhr",
    "pjF",
    &[
        "workspace",
        "all",
        "all-targets",
        "all-features",
        "no-default-features",
        "locked",
        "offline",
        "frozen",
        "release",
        "lib",
        "bins",
        "examples",
        "tests",
        "benches",
        "quiet",
        "verbose",
        "help",
    ],
    &[
        "package",
        "jobs",
        "features",
        "profile",
        "manifest-path",
        "target-dir",
        "target",
        "message-format",
        "bin",
        "example",
        "test",
        "bench",
        "exclude",
        "color",
    ],
);

const TEST: Options = Options {
    long_switches: &[
        "workspace",
        "all",
        "all-targets",
        "all-features",
        "no-default-features",
        "locked",
        "offline",
        "frozen",
        "release",
        "lib",
        "bins",
        "examples",
        "tests",
        "benches",
        "quiet",
        "verbose",
        "help",
        "doc",
        "no-run",
        "no-fail-fast",
    ],
    ..BUILD
};

const NEXTEST: Options = Options {
    values: "pjFE",
    long_switches: TEST.long_switches,
    long_values: &[
        "package",
        "jobs",
        "features",
        "profile",
        "manifest-path",
        "target-dir",
        "target",
        "message-format",
        "bin",
        "example",
        "test",
        "bench",
        "exclude",
        "color",
        "filterset",
        "test-threads",
        "failure-output",
        "final-status-level",
        "status-level",
    ],
    ..BUILD
};

const FMT: Options = Options::new(
    "qvhV",
    "p",
    &["all", "check", "quiet", "verbose", "help", "version"],
    &["package", "manifest-path"],
);

const TREE: Options = Options {
    values: "pie",
    long_values: &[
        "color", "package", "invert", "edges", "depth", "prefix", "format",
    ],
    ..GLOBAL
};

pub(super) fn check(mut args: Words<'_>) -> Known<()> {
    if matches!(
        args.first().and_then(|arg| arg.as_deref()),
        Some("+stable" | "+beta" | "+nightly")
    ) {
        args = &args[1..];
    }
    GLOBAL.take_leading(&mut args)?;
    if args.is_empty() {
        return Ok(());
    }
    let command = word(args, 0)?;
    args = &args[1..];
    match command {
        "build" | "check" | "doc" => no_passthrough(BUILD, args),
        "rustc" | "rustdoc" => no_passthrough(BUILD, args),
        "run" => BUILD.check(args),
        "test" | "bench" => TEST.check(args),
        "fmt" => check_passthrough(FMT, Options::new("", "", &["check"], &[]), args),
        "clippy" => check_passthrough(BUILD, Options::new("", "ADFW", &[], &[]), args),
        "nextest" => {
            if matches!(word(args, 0)?, "run" | "list") {
                NEXTEST.check(&args[1..])
            } else {
                Err(())
            }
        }
        "publish" => no_passthrough(
            Options::new(
                "qvh",
                "p",
                &["dry-run", "locked", "offline", "frozen", "help"],
                &["package", "registry"],
            ),
            args,
        ),
        "update" => no_passthrough(
            Options::new(
                "qvh",
                "p",
                &["dry-run", "offline", "help"],
                &["package", "precise"],
            ),
            args,
        ),
        "metadata" => no_passthrough(
            Options::new(
                "qvh",
                "",
                &["no-deps", "locked", "offline", "frozen", "help"],
                &["manifest-path", "format-version"],
            ),
            args,
        ),
        "tree" => no_passthrough(TREE, args),
        "version" => no_passthrough(GLOBAL, args),
        _ => Err(()),
    }
}

fn no_passthrough(options: Options, args: Words<'_>) -> Known<()> {
    check_tail(options, args, |tail| {
        tail.is_empty().then_some(()).ok_or(())
    })
}

fn check_passthrough(options: Options, forwarded: Options, args: Words<'_>) -> Known<()> {
    // Arguments after Cargo's separator can still be options to the next parser.
    check_tail(options, args, |mut tail| {
        forwarded.take_leading(&mut tail)?;
        tail.is_empty().then_some(()).ok_or(())
    })
}

fn check_tail(
    options: Options,
    mut args: Words<'_>,
    check: impl FnOnce(Words<'_>) -> Known<()>,
) -> Known<()> {
    while let Some((arg, rest)) = args.split_first() {
        if arg.as_deref() == Some("--") {
            return check(rest);
        }
        if !options.take_option(&mut args)? {
            args = rest;
        }
    }
    Ok(())
}
