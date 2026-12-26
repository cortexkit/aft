use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::super::scan::scan_with_project_root;
use super::{quietly, scan, unreadable_part_of, Active, Place, Reason, Report, Shell, MAX_ENTRIES};
use crate::access_policy::AccessOperation::{self, Read, Write};

const TIME: Duration = Duration::from_secs(60);

struct World {
    _dir: tempfile::TempDir,
    base: PathBuf,
    project: PathBuf,
}

/// `shop` is the project; `archive` and `drafts` lie beside it.
fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let base = super::shown(&dir.path().canonicalize().unwrap());
    let project = base.join("shop");
    for folder in ["shop/src", "archive/old", "drafts"] {
        std::fs::create_dir_all(base.join(folder)).unwrap();
    }
    for file in ["shop/notes.txt", "archive/a.log", "drafts/plan.txt"] {
        std::fs::write(base.join(file), "text").unwrap();
    }
    World {
        _dir: dir,
        base,
        project,
    }
}

impl World {
    /// `line` with `@` for the folder that holds the project. Bash drops the
    /// backslashes of a Windows path, so the line has slashes instead.
    fn line(&self, line: &str) -> String {
        line.replace('@', &slashes(&self.base))
    }

    fn report(&self, line: &str) -> Report {
        scan(
            &self.line(line),
            &self.project,
            &self.project,
            Shell::Posix,
            TIME,
        )
        .unwrap()
    }

    fn outside(&self, line: &str) -> Vec<(String, AccessOperation, bool)> {
        self.places(&self.report(line).outside)
    }

    fn places(&self, places: &[Place]) -> Vec<(String, AccessOperation, bool)> {
        places
            .iter()
            .map(|place| (self.short(&place.path), place.operation, place.folder))
            .collect()
    }

    fn short(&self, path: &Path) -> String {
        slashes(path).replace(&slashes(&self.base), "@")
    }
}

fn slashes(path: &Path) -> String {
    let path = path.to_str().unwrap();
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    }
}

fn texts(report: &Report) -> Vec<&str> {
    let commands = report.commands.iter();
    commands.map(|command| command.text.as_str()).collect()
}

fn reasons(report: &Report) -> Vec<Reason> {
    report.unreadable.iter().map(|part| part.reason).collect()
}

const LINES: &[&str] = &[
    "",
    "ls -la src",
    "ls src && cat notes.txt | sort",
    "tar -cf @/archive/a.tar src",
    "make > @/archive/log 2>&1",
    "> @/archive/new",
    "FOO=bar",
    "cd @/archive && ls && cat a.log",
    "cd @/archive || cat ../drafts/plan.txt",
    "eval \"$CMD\"",
    "eval \"$CMD\"; cat @/drafts/plan.txt ../archive/*",
    "cat \"$FILE\"",
    "cat < \"$FILE\"",
    "echo hi > \"$FILE\"",
    "bash -c 'cat @/drafts/plan.txt'",
    "bash -c \"$CMD\"",
    "env -C @/archive git status",
    "cat @/archive/*.log",
    "cp -r @/archive src",
    "ln -s @/archive link && cat link/a.log",
    "cat <<EOF > @/archive/x\n$HOME\nEOF",
    "f() { rm @/archive/a.log; }; f",
    "for f in a b; do rm \"$f\"; done",
    "if [ -f x ]; then",
    "$(cat x) y",
    "PATH=. cat x",
    "export A=1; [[ -f x ]]",
    "git -C @/archive reset --hard",
    "timeout 5 git stash $(ls)",
    "D=/srv/x; timeout 5 bash -c 'cat ../archive/a.log'",
    "cat ../archive/$X",
    "cat < ../archive/$X > ../drafts/$X",
    "cd ../archive/$X && cat a.log",
    "cd ../archive/../archive/$X && cat a.log",
    "git -C ../archive/$X status",
    "git --git-dir=../archive/$X --work-tree ../drafts/$X status",
    "tar -C ../archive -C old/$X -xf a.tar",
    "tar -xf a.tar -C ../archive/$X",
    "cat /proc/$P/cmdline",
    "cat /$X",
    "rm -r ~/$X $HOME/a/$X \"$PWD/../archive/$X\"",
    "A=1; cat ../archive/$X; ln -s $X ../archive/$X",
    "PATH=\"$P\"; cat @/archive/a.log; timeout 5 cat @/drafts/plan.txt",
    "cp ../archive/$X .",
    "echo `rm \\$x`",
];

#[test]
fn a_scan_that_asks_names_the_first_part_it_cannot_read() {
    let world = world();
    let read = |line: &str| scan_with_project_root(line, &world.project, &world.project);
    for (line, expected) in [
        ("ls src && cat notes.txt", None),
        ("ls; cat \"$FILE\"", Some("\"$FILE\"")),
        ("ls; $TOOL x; $OTHER y", Some("$TOOL x")),
        ("eval \"$CMD\" && git stash", Some("eval \"$CMD\"")),
        // The syntax is wrong, so no single part is to blame.
        ("if [ -f x ]; then", None),
    ] {
        let (_, part) = unreadable_part_of(|| read(line));
        assert_eq!(part.as_deref(), expected, "{line}");
    }
    // A reading for another purpose doesn't count.
    let (_, quiet) = unreadable_part_of(|| quietly(|| read("cat \"$FILE\"")));
    assert_eq!(quiet, None);
}

#[test]
fn a_report_changes_no_decision() {
    let world = world();
    for line in LINES {
        let line = world.line(line);
        let asks = || {
            let asks = scan_with_project_root(&line, &world.project, &world.project);
            format!("{asks:?}")
        };
        let before = asks();
        let active = Active::start(world.project.clone(), Instant::now() + TIME);
        let reported = asks();
        assert!(active.finish().is_some());
        assert_eq!(reported, before, "{line}");
        assert_eq!(asks(), before, "{line}");
    }
}

#[test]
fn commands_are_the_parts_of_the_line_as_written() {
    let world = world();
    for (line, commands) in [
        ("", vec![]),
        ("ls -la  src", vec!["ls -la  src"]),
        (
            "cd src && make 2>&1 | tee x; export A=1",
            vec!["cd src", "make 2>&1", "tee x", "export A=1"],
        ),
        (
            "echo $(git log) > out",
            vec!["echo $(git log) > out", "git log"],
        ),
        ("> out", vec!["> out"]),
        ("A=1", vec!["A=1"]),
        ("A=1 make", vec!["A=1 make"]),
        (
            "bash -c 'ls; rm x'",
            vec!["bash -c 'ls; rm x'", "ls", "rm x"],
        ),
        ("eval \"$CMD\"; ls", vec!["eval \"$CMD\"", "ls"]),
    ] {
        assert_eq!(texts(&world.report(line)), commands, "{line}");
    }
}

#[test]
fn outside_names_each_place_once_with_its_access() {
    let world = world();
    let at = |path: &str, access, folder| (path.to_owned(), access, folder);
    for (line, outside) in [
        ("cat notes.txt", vec![]),
        (
            "cat @/archive/a.log",
            vec![at("@/archive/a.log", Read, false)],
        ),
        (
            "tar -cf @/archive/new.tar src",
            vec![at("@/archive/new.tar", Write, false)],
        ),
        (
            "make > ../archive/log",
            vec![at("@/archive/log", Write, false)],
        ),
        (
            "cat @/archive/a.log; rm @/archive/a.log",
            vec![at("@/archive/a.log", Write, false)],
        ),
        ("cd @/archive && ls", vec![at("@/archive", Read, true)]),
        (
            "rm -r @/archive/old",
            vec![at("@/archive/old", Write, true)],
        ),
    ] {
        assert_eq!(world.outside(line), outside, "{line}");
        assert_eq!(reasons(&world.report(line)), vec![], "{line}");
    }
}

#[test]
fn reasons_name_what_the_scanner_could_not_read() {
    let world = world();
    let deep = format!("{}ls{}", "(".repeat(300), ")".repeat(300));
    for (line, reason, text) in [
        ("eval \"$CMD\"", Reason::Dynamic, Some("eval \"$CMD\"")),
        ("$TOOL x", Reason::Dynamic, Some("$TOOL x")),
        ("ls; cat \"$FILE\"", Reason::Dynamic, Some("\"$FILE\"")),
        ("echo x > \"$FILE\"", Reason::Dynamic, Some("\"$FILE\"")),
        ("cat < \"$FILE\"", Reason::Dynamic, Some("\"$FILE\"")),
        ("cat {a,b}", Reason::UnsupportedSyntax, Some("{a,b}")),
        ("if ls; then", Reason::UnsupportedSyntax, None),
        (
            "ls; bash -c \"$CMD\"",
            Reason::StartsOtherShell,
            Some("bash -c \"$CMD\""),
        ),
        ("alias x=y", Reason::Other, Some("alias x=y")),
        (&deep, Reason::TooComplex, None),
    ] {
        let report = world.report(line);
        let first = report.unreadable.first();
        let first = first.map(|part| (part.reason, part.text.as_deref()));
        assert_eq!(first, Some((reason, text)), "{line}");
    }
}

#[test]
fn an_unreadable_line_still_names_the_places_the_scanner_knows() {
    let world = world();
    let report = world.report("eval \"$CMD\"; rm @/archive/a.log");
    assert_eq!(reasons(&report), [Reason::Dynamic]);
    assert_eq!(
        world.places(&report.outside),
        [("@/archive/a.log".to_owned(), Write, false)]
    );
}

/// The scanner has no list of `grep`'s file words, so a path there stays out of
/// the report. `docs/shell-scan.md` warns module authors about such programs.
#[test]
fn a_program_without_a_model_shows_no_places() {
    let world = world();
    let report = world.report("grep key @/archive/a.log");
    assert_eq!((report.outside, report.unreadable), (vec![], vec![]));
}

#[cfg(unix)]
#[test]
fn a_link_shows_where_it_leads() {
    use std::os::unix::fs::symlink;
    let world = world();
    symlink(world.base.join("drafts"), world.project.join("shared")).unwrap();
    let report = world.report("cat shared/plan.txt");
    let [place] = report.outside.as_slice() else {
        panic!("{report:?}");
    };
    assert_eq!(world.short(&place.path), "@/shop/shared/plan.txt");
    assert_eq!(world.short(&place.leads_to), "@/drafts/plan.txt");
    // A path without a link leads to itself, also when `..` spells it.
    let report = world.report("cat ../drafts/plan.txt");
    assert_eq!(report.outside[0].path, report.outside[0].leads_to);
}

#[cfg(unix)]
#[test]
fn a_report_does_not_tell_what_a_folder_outside_holds() {
    use std::os::unix::fs::symlink;
    let world = world();
    symlink(
        world.base.join("drafts/plan.txt"),
        world.base.join("archive/hidden-name.log"),
    )
    .unwrap();
    for line in [
        "cat @/archive/*",
        "cat @/archive/h*",
        "cp -a @/archive src",
        "eval x; cat @/archive/*",
    ] {
        let report = world.report(line);
        let text = format!("{report:?}");
        assert!(!text.contains("hidden-name"), "{line}: {text}");
        assert!(!text.contains("plan.txt"), "{line}: {text}");
        assert!(!report.unreadable.is_empty(), "{line}: {text}");
        assert!(
            world
                .places(&report.outside)
                .iter()
                .any(|(path, _, folder)| path == "@/archive" && *folder),
            "{line}: {text}"
        );
    }
}

#[test]
fn a_full_report_says_so() {
    let world = world();
    let report = world.report(&"true;".repeat(MAX_ENTRIES + 1));
    assert_eq!(report.commands.len(), MAX_ENTRIES);
    assert_eq!(reasons(&report), [Reason::Limit]);
    let paths: String = (0..=MAX_ENTRIES)
        .map(|file| format!(" @/archive/{file}"))
        .collect();
    let report = world.report(&format!("rm{paths}"));
    assert_eq!(report.outside.len(), MAX_ENTRIES);
    assert_eq!(reasons(&report), [Reason::Limit]);
    // A nested command repeats the text of the commands inside it.
    let long = "x".repeat(60_000);
    let nested = (0..6).fold(format!("echo {long}"), |line, _| format!("echo $({line})"));
    let report = world.report(&nested);
    assert!(
        reasons(&report).contains(&Reason::Limit),
        "{:?}",
        reasons(&report)
    );
    let endless = world.report(&format!("rm /{}", "a/".repeat(30_000)));
    assert_eq!(reasons(&endless), [Reason::Limit]);
    let kept: usize = texts(&report).iter().map(|text| text.len()).sum();
    assert!(kept <= super::MAX_TEXT);
}

/// Commands that others start count toward the same limits.
#[test]
fn a_started_command_does_not_escape_the_limits() {
    let world = world();
    let many = format!("bash -c '{}'", "true;".repeat(MAX_ENTRIES + 1));
    let report = world.report(&many);
    assert_eq!(report.commands.len(), MAX_ENTRIES);
    assert_eq!(reasons(&report), [Reason::Limit]);

    let lines = [
        // Each launcher repeats the words of the ones it starts.
        format!("{}echo {}", "env ".repeat(11), "x".repeat(60_000)),
        // Words without text fill a report too.
        format!("{}echo {}", "env ".repeat(11), "$a ".repeat(20_000)),
        format!("{}echo {}", "env ".repeat(11), "'' ".repeat(20_000)),
    ];
    for line in lines {
        let report = world.report(&line);
        assert!(reasons(&report).contains(&Reason::Limit), "{}", &line[..60]);
        let words = report.commands.iter().flat_map(|command| &command.argv);
        let words = words
            .flatten()
            .map(|word| word.as_ref().map_or(4, |w| w.len() + 4));
        let kept =
            texts(&report).iter().map(|text| text.len()).sum::<usize>() + words.sum::<usize>();
        assert!(kept <= super::MAX_TEXT, "{kept}");
    }

    // The scan follows only so many commands that start each other.
    let deep = (0..14).fold("git stash".to_owned(), |line, _| {
        format!("bash -c '{}'", line.replace('\'', "'\\''"))
    });
    if deep.len() <= 65_536 {
        assert!(reasons(&world.report(&deep)).contains(&Reason::TooComplex));
    }
    let deep = format!("{}git stash", "env ".repeat(14));
    let report = world.report(&deep);
    assert!(reasons(&report).contains(&Reason::TooComplex), "{report:?}");
    assert_eq!(report.commands.len(), 13);
}

/// Lines of 64 KiB in the shapes that keep each part of the scanner busy.
fn long_lines() -> Vec<(&'static str, String)> {
    let fill = |part: &str| part.repeat(65_536 / part.len());
    vec![
        ("commands", fill("a;")),
        ("places", fill("rm ../q;")),
        ("words", format!("rm {}", fill("../q "))),
        ("changes of folder", fill("cd ..;cat x;")),
        ("assignments", fill("A=$B;")),
        ("quotes", fill("a 'b' \"c\";")),
        ("open quotes", fill("\"$(")),
        ("open braces", fill("${a:-")),
        ("groups", fill("(a)|")),
        ("heredocs", fill("a <<E\nb\nE\n")),
        ("links", fill("ln -s x y;")),
        ("wildcards", fill("cat ../*;")),
        ("redirects", fill("a>b;")),
        ("paths", format!("rm /{}", fill("a/"))),
        ("functions", fill("f(){ a;};")),
        ("launchers", fill("env a b;")),
        (
            "launched words",
            format!("env env env a {}", fill("$b '' ")),
        ),
        ("launched code", format!("bash -c '{}'", fill("env a;"))),
        ("known starts", format!("cat {}", fill("../q/$a "))),
        ("nested groups", format!("bash -c '{}'", fill("$(a)"))),
        ("one word", fill("x")),
        ("unreadable", format!("eval \"$X\";{}", fill("rm /q/r;"))),
    ]
}

#[test]
fn the_time_limit_stops_the_scan_itself() {
    let world = world();
    // An unoptimized build is much slower between two looks at the clock, and
    // slower still on a busy Windows computer.
    let slack = Duration::from_secs(if cfg!(windows) { 4 } else { 1 });
    let mut late = Vec::new();
    for shell in [Shell::Posix, Shell::PowerShell] {
        for (shape, line) in long_lines() {
            for time in [Duration::ZERO, Duration::from_millis(200)] {
                let started = Instant::now();
                let report = scan(&line, &world.project, &world.project, shell, time).unwrap();
                let took = started.elapsed();
                if took >= time + slack {
                    late.push(format!("{shell:?} {shape} {time:?}: {took:?}"));
                }
                if time.is_zero() {
                    let last = reasons(&report).pop();
                    assert_eq!(last, Some(Reason::Limit), "{shell:?} {shape}");
                }
            }
        }
    }
    assert!(late.is_empty(), "{late:#?}");
    // The next scan on this thread is not limited by the ones before.
    assert_eq!(reasons(&world.report("ls")), []);
}

#[test]
fn powershell_lines_are_read_as_powershell() {
    let world = world();
    let read = |line: &str| {
        let line = world.line(line);
        scan(
            &line,
            &world.project,
            &world.project,
            Shell::PowerShell,
            TIME,
        )
        .unwrap()
    };
    let report = read("Get-Content @/archive/a.log; Get-Date");
    assert_eq!(report.shell, Shell::PowerShell);
    assert_eq!(
        texts(&report),
        [&world.line("Get-Content @/archive/a.log"), "Get-Date"]
    );
    assert_eq!(
        world.places(&report.outside),
        [("@/archive/a.log".to_owned(), Read, false)]
    );
    assert_eq!(reasons(&report), []);
    assert_eq!(reasons(&read("Get-Content $file")), [Reason::Dynamic]);
    assert_eq!(reasons(&read("Get-Content @/archive/*")), [Reason::Dynamic]);
    assert_eq!(reasons(&read("bash -c 'ls'")), [Reason::StartsOtherShell]);
}

mod commands;
mod known_starts;

#[test]
fn partly_read_of_marks_only_what_the_scan_cannot_read() {
    let world = world();
    std::fs::write(world.project.join("build.sh"), "echo hi").unwrap();
    for (line, expected) in [
        // Ordinary commands the scanner reads completely.
        ("git commit -m 'fix: x'", false),
        ("cargo test mod::test", false),
        ("curl -o out https://example.com/x", false),
        ("git push origin HEAD:main", false),
        ("git checkout HEAD~1", false),
        ("ls src", false),
        ("cd src && ls", false),
        ("echo hello", false),
        ("cat notes.txt", false),
        ("bash -c 'echo hi'", false),
        ("ls '*.rs'", false),
        ("ls \"*.rs\"", false),
        ("ls \\*.rs", false),
        // Bare redirects are read; they only lack an always-pattern.
        ("> notes.txt", false),
        // Expansions, inline code, scripts, globs and unreadable words.
        ("docker build -t app:latest .", true),
        ("ls *.rs", true),
        ("cat \"$HOME/notes.txt\"", true),
        ("python3 -c 'print(1)'", true),
        ("node -e 'console.log(1)'", true),
        ("bash ./build.sh", true),
        ("source ./setup.sh", true),
        ("cat \"$FILE\"", true),
        ("echo $UNSET_VAR", true),
        ("eval \"$CMD\"", true),
        ("cd \"$DIR\"; make test", true),
        ("alias ll='ls -l'; ll src", true),
        ("strace git stash", true),
        ("sh -c \"$CMD\"", true),
        ("echo sample '", true),
        ("if [ -f x ]; then", true),
    ] {
        let partly = super::partly_read_of(
            line,
            &world.project,
            &world.project,
            Some(Shell::Posix),
            TIME,
        );
        assert_eq!(partly, expected, "{line}");
        // Listening changes neither the asks nor the report.
        let asks = scan_with_project_root(line, &world.project, &world.project);
        let plain = scan_with_project_root(line, &world.project, &world.project);
        assert_eq!(format!("{asks:?}"), format!("{plain:?}"), "{line}");
        let report = world.report(line);
        let again = world.report(line);
        assert_eq!(report.unreadable, again.unreadable, "{line}");
    }

    for (line, expected) in [
        ("Get-Date", false),
        ("Write-Output hello", false),
        ("Get-Content README.md", false),
        ("Get-Content $file", true),
        ("Invoke-Expression $cmd", true),
        ("pwsh -c $cmd", true),
    ] {
        let partly = super::partly_read_of(
            line,
            &world.project,
            &world.project,
            Some(Shell::PowerShell),
            TIME,
        );
        assert_eq!(partly, expected, "{line}");
    }
}

#[test]
fn partly_read_listening_respects_quietly_and_restores() {
    use super::PARTLY_READ;
    assert!(!PARTLY_READ.with_borrow(|slot| slot.is_some()));
    super::partly_read_of(
        "echo hi",
        Path::new("."),
        Path::new("."),
        Some(Shell::Posix),
        TIME,
    );
    assert!(!PARTLY_READ.with_borrow(|slot| slot.is_some()));
    let restore = super::RestorePartly(PARTLY_READ.replace(Some(false)));
    quietly(|| super::note_partly_read());
    assert_eq!(PARTLY_READ.with_borrow(|slot| *slot), Some(false));
    super::note_partly_read();
    assert_eq!(PARTLY_READ.with_borrow(|slot| *slot), Some(true));
    drop(restore);
    assert!(!PARTLY_READ.with_borrow(|slot| slot.is_some()));
}
