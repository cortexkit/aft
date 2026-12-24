/// <reference path="../bun-test.d.ts" />

import { expect, test } from "bun:test";
import { hostWildcardMatches } from "@cortexkit/aft-bridge";
import { commandWords, unreadableShellPatterns } from "../permissions/unreadable-text.js";

/** A text matches the rule, or there is no text, so the question of the scanner stays. */
function stops(command: string, rule: string): boolean {
  const patterns = unreadableShellPatterns(command);
  return !patterns.length || patterns.some((pattern) => hostWildcardMatches(pattern, rule));
}

test.each(["for", "select"])("%s list items are not programs", (keyword: string) => {
  const command = `${keyword} d in ~/a ~/.config/opencode ~/w; do ls $d; done $(echo 1)`;
  const patterns = unreadableShellPatterns(command);
  expect(patterns.some((pattern) => pattern.startsWith("~/.config/opencode ~/w"))).toBe(true);
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "opencode *"))).toBe(false);
});

test.each([
  "cd ~/.config/opencode && git status $(echo 1)",
  "foo /srv/opencode/x $(echo 1)",
  "rg -n x ~/.config/opencode/AGENTS.md $(echo 1)",
])("argument paths retain typed suffixes without basenames: %s", (command: string) => {
  const patterns = unreadableShellPatterns(command);
  const pathStart = command.indexOf(command.includes("/srv/") ? "/srv/" : "~/");
  expect(patterns).toContain(command.slice(pathStart));
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "opencode *"))).toBe(false);
  expect(patterns.some((pattern) => /^(?:x|AGENTS\.md) \$\(/.test(pattern))).toBe(false);
});

test.each([
  ["assignment", "BIN=/tmp/bin/opencode RUN=1 bun test $(echo 1)", "BIN=/tmp/bin/opencode"],
  [
    "substitution redirection",
    'bash ./outer.sh -- env RUN=1 bash ./inner.sh "$(< input)" --output /x/bin/opencode copy',
    "/x/bin/opencode copy",
  ],
])("%s does not turn a path into a program", (_label: string, command: string, path: string) => {
  const patterns = unreadableShellPatterns(command);
  expect(patterns.some((pattern) => pattern.startsWith(path))).toBe(true);
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "opencode *"))).toBe(false);
});

test.each([
  "X=1 /usr/bin/opencode run $(echo 1)",
  '"$(< f)" ; /x/bin/opencode run',
  "bash ./outer.sh < input /x/bin/opencode copy",
])("an actual program or unclear outer redirection keeps its basename: %s", (command: string) => {
  expect(
    unreadableShellPatterns(command).some((pattern) => hostWildcardMatches(pattern, "opencode *")),
  ).toBe(true);
});

test.each([
  "A=1",
  "env -u OLD --chdir=. A=1",
  "command -p",
  "exec -l -a name",
  "nohup --",
  "sudo --preserve-env=HOME -ux",
  "doas -u x",
  "timeout --signal=TERM 30",
  "nice -5",
  "ionice --class 2",
  "stdbuf -oL",
  "setsid --wait",
  "chrt -f 10 --",
  "taskset -c 1",
  "flock --timeout 2 lock",
  "/usr/bin/time -o output",
  "time -p --",
  "xargs -n1",
  "env --unknown value",
  "ls >/dev/null",
  "find . -exec",
])("wrapper or uncertain command position retains a program basename: %s", (prefix: string) => {
  expect(unreadableShellPatterns(`${prefix} /usr/bin/git tag $(echo 1)`)).toContain(
    "git tag $(echo 1)",
  );
});

test("backticks start a shell policy suffix", () => {
  const command = "echo `git tag probe` $(echo 1)";
  expect(
    unreadableShellPatterns(command).some((pattern) => pattern.startsWith("git tag probe")),
  ).toBe(true);
});

test.each([
  "--no-advice --no-pager -C .",
  "--no-lazy-fetch",
  "--config-env x=Y",
  "--config-env=x=Y",
  "--super-prefix p/",
  "--super-prefix=p/",
  "--exec-path=",
  "--exec-path=/x --html-path",
  "--attr-source=HEAD",
  "--attr-source HEAD",
])("git options before the subcommand are removed: %s", (options: string) => {
  expect(unreadableShellPatterns(`git ${options} tag`)).toContain("git tag");
});

test("Git options are removed also after a program that AFT does not know", () => {
  const patterns = unreadableShellPatterns("run-it git --no-pager -C . tag probe $(echo 1)");
  expect(patterns).toContain("git tag probe $(echo 1)");
});

test("a Git option that AFT does not know is removed too", () => {
  expect(unreadableShellPatterns("git --no-pager --unknown=x -y tag")).toContain("git tag");
});

test.each([
  "-c 'user.name=x y'",
  "-C 'my dir'",
  '--git-dir="a b"',
  '-c "a=b c" -C "d e"',
])("a spaced quoted Git value remains one option argument: %s", (options: string) => {
  const command = `git ${options} tag probe $(echo 1)`;
  const patterns = unreadableShellPatterns(command);
  expect(patterns[0]).toBe(command);
  expect(patterns).toContain(`git ${options.replace(/['"]/g, "")} tag probe $(echo 1)`);
  expect(patterns).toContain("git tag probe $(echo 1)");
});

test("quoted Git option cleanup preserves a status subcommand", () => {
  const patterns = unreadableShellPatterns("git -c 'a=b c' status $(echo 1)");
  expect(patterns).toContain("git status $(echo 1)");
  expect(patterns.some((pattern) => pattern.startsWith("git tag"))).toBe(false);
});

test.each([
  ["timeout 30 $(git tag)", "git tag)"],
  ["cd sub && $(git tag) $(echo 1)", "git tag) $(echo 1)"],
  ["echo `git tag`", "git tag`"],
  ["timeout 30 $(/usr/bin/git -C . tag))", "/usr/bin/git -C . tag))"],
])("substitution forms retain the raw suffix and bare command: %s", (command: string, raw: string) => {
  const patterns = unreadableShellPatterns(command);
  expect(patterns).toContain(raw);
  expect(patterns).toContain("git tag");
});

test("continuations generate joined and spaced Git forms", () => {
  const patterns = unreadableShellPatterns("git\\\ntag probe");
  expect(patterns).toContain("gittag probe");
  expect(patterns).toContain("git tag probe");
});

test.each(["<<", "<<-", "<<<"])("here-document operator adds a bare program: %s", (op: string) => {
  const command = `/bin/foo ${op}'EOF'\nEOF`;
  const patterns = unreadableShellPatterns(command);
  expect(patterns).toContain(command.split("\n", 1)[0]);
  expect(patterns).toContain("foo");
});

const OPENCODE = "~/tools/bin/opencode";

test.each([
  ["a script value", `bash -n -c 'bash ./run.sh fixed ${OPENCODE}'`],
  ["a script value with a later word", `bash -n -c 'bash ./run.sh ${OPENCODE} --verbose'`],
  [
    "each command of a nested script value",
    `bash ./wrap.sh --wait 9 -- nice -n 10 bash -c 'python3 t.py ${OPENCODE} a > a.out 2>&1; x=$?; python3 t.py ${OPENCODE} b'`,
  ],
  [
    "a runner with a quoted assignment",
    `CHECK='{"a":"b c"}' '/x/bun' '--no-env-file' '/x/bin/check' '--repo' 'org/opencode' '--title' 'two words'`,
  ],
  ["an attached option value", "A='b c' '/x/bun' '/x/bin/check' '--repo=org/opencode' '--body=x'"],
  [
    "a start folder of find",
    `ls a 2>/dev/null; find ~/.config/opencode -name "*.log" -newer "a b"`,
  ],
  [
    "an argument after a character of two code units",
    "A='\u{1F600} b' bun /x/check --repo org/opencode",
  ],
  ["a plain program in a script value", "bash -c 'ls ~/.config/opencode && wc -l x'"],
  ["a script value with a variable", 'bash ./wrap.sh -- bash -c "cd $W && ls ~/.config/opencode"'],
  ["a script in a variable folder", 'bash $D/run.sh "$(< input)" ~/bin/opencode'],
  [
    "a remote script value",
    "ssh -i key host 'readlink /opt/opencode; sha256sum /opt/bin/opencode'",
  ],
  ["an operand after two hyphens", 'rm -rf -- "$W/x" ~/bin/opencode'],
  ["a text argument", "gh issue comment 1 --body 'see ~/bin/opencode now'"],
  ["text of a here-document", "cat > x.md <<'EOF'\nIt's here:\nsee ~/bin/opencode now\nEOF"],
  ["a folder before a here-document", "cd ~/x/opencode && $run <<'EOF'\nfoo\nEOF"],
])("a path argument is not a program: %s", (_label: string, command: string) => {
  const patterns = unreadableShellPatterns(command);
  const lines = command.split("\n").map((line) => expect.stringContaining(line));
  expect(patterns).toEqual(expect.arrayContaining(lines));
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "opencode *"))).toBe(false);
});

test.each([
  "bash -c 'GIT'",
  "bash -c 'cd x && GIT'",
  "sh -lc 'timeout 3 GIT'",
  "fish -n -c 'GIT'",
  `sh -c '"$@"' _ GIT`,
  `bash -c 'p="$1"; "$p" tag' _ GIT`,
  'bash -c "$X GIT"',
  "X='a b' bash -c 'GIT'",
  "env 'A=x y' GIT",
  "bash -c 'ls >/dev/null; GIT'",
  "bash -c 'watch -- GIT'",
  "echo 'GIT' | bash",
  "printf '%s' 'foo; GIT' | sh",
  'bash -c "$pre foo; GIT"',
  'bash -c "$(cat pre) foo GIT"',
  "ssh host 'cd x; GIT'",
  "systemd-run --user -- GIT",
  "bash <<'EOF'\nX='\nfoo ' GIT 'b\nc'\nEOF",
  "bun GIT",
  "python3 -m runner GIT",
  "$runner GIT",
  "find . -exec GIT \\;",
  "find . $options GIT",
  "if x; then GIT; fi",
  "echo a\nGIT",
  "bash <<'EOF'\nGIT\nEOF",
])("a program keeps its name when it can run: %s", (shape: string) => {
  const command = shape.replace("GIT", "/usr/bin/git tag probe");
  expect(stops(command, "git tag *")).toBe(true);
});

test("one text that is a program and an argument keeps its program name", () => {
  const command = "bash ./run.sh ~/bin/opencode\n~/bin/opencode";
  expect(unreadableShellPatterns(command)).toContain("opencode");
});

test.each([
  "git -C $(git rev-parse --show-toplevel) stash",
  'git -C "$(echo a | head -1)" stash $(echo 1)',
  'git --git-dir="$(pwd)/.git" stash $(echo 1)',
  "git -C `pwd` stash $(echo 1)",
  'git -c user.name="$(id -un)" stash $(echo 1)',
  'X=1 git -C "$(pwd)" stash',
  'timeout 3 /usr/bin/git -C "$(pwd)" stash $(echo 1)',
  "git -C a\\ b stash $(echo 1)",
  ': $(( $(git -C "$(pwd)" stash) + 0 )); $x',
  ": $(( $(git -C $(pwd) stash) + 0 )); $x",
  "(( $(git -C $(pwd) stash) << 2 )); $x",
  'git >/dev/null -C "$(pwd)" -c a=b stash $(echo 1)',
  'cd x && git -C $(echo "$R" | head -1) stash list | head',
  `bash -c 'git -C "$(pwd)" stash' $(echo 1)`,
  '$run git -C "$(pwd)" stash',
  'X=1 strace git -C "$(pwd)" stash',
  'run() { echo "+ $*"; "$@"; }; run git -C "$(git rev-parse --show-toplevel)" stash',
  'echo $((1<<2)); git -C "$(pwd)" stash',
  "cat <<'a b'\nq\na b\ngit -C \"$(pwd)\" stash",
  'foo `bar a\\ b; git -C "$(pwd)" stash`',
  'foo "$(case a in a) git -C "$(pwd)" stash;; esac)"',
  'foo `git -C "$(pwd)" stash`',
  'foo $(case a in a) diff <(git -C "$(pwd)" stash) b;; esac)',
  '"git" -C "$(pwd)" stash $(echo 1)',
  `it's; git -C "$(pwd)" stash`,
  'git -C "${DIR:-$(pwd)}" stash $x',
  "git -C ${DIR:-`pwd`} stash $x",
  'git -C "${A:-${B:-$(pwd)}}" stash $x',
  "git --attr-source=HEAD stash $x",
  'git >"$(date) x" stash $x',
  'git 2>"a b" stash $x',
  `it's; git >"$(date) x" stash`,
])("a substitution in a Git option does not hide the subcommand: %s", (command: string) => {
  expect(stops(command, "git stash *")).toBe(true);
  expect(
    unreadableShellPatterns(command).some((pattern) => hostWildcardMatches(pattern, "git tag *")),
  ).toBe(false);
});

test("a search for a Git option is not a Git command", () => {
  const patterns = unreadableShellPatterns('rg git -C "$(echo 1 2)" stash');
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "git stash *"))).toBe(false);
});

test("a quoted value of two lines does not hide the program after it", () => {
  const patterns = unreadableShellPatterns("X='\nfoo ' /usr/bin/git tag probe 'b\nc'");
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "git tag *"))).toBe(true);
});

test.each([
  ["a dollar and a quote in double quotes", `echo "$'a"; GIT "$'b"`],
  ["an escaped quote in an ANSI value", `echo $'a\\' b'; GIT 'x'`],
  ["a quoted assignment after a wrapper", 'time V="$(python3 t.py GIT)"'],
  ["a pattern of case in a substitution", "foo $(case a in a) GIT;; esac)"],
  ["a shift in arithmetic", "echo $((1<<2)); GIT"],
  ["a here-document delimiter in quotes", "cat <<'a b'\nx\na b\nGIT"],
  ["a here-document line with a space after its delimiter", "cat <<E\nE \nfoo it's\nE\nGIT # it's"],
  ["a here-document line with a carriage return", "cat <<E\nE\r\nfoo it's\nE\nGIT # it's"],
  ["a space that is not a shell separator", "echo a\u00a0#' b\nfoo '; GIT # it's"],
  ["the value of trap", "trap 'foo; GIT' EXIT"],
])("quoting does not turn a program into an argument: %s", (_label: string, shape: string) => {
  const command = shape.replace("GIT", "/usr/bin/git tag probe");
  expect(stops(command, "git tag *")).toBe(true);
});

test.each([
  'git $"stash"',
  '$"git" stash',
  'X=1 git $"stash"; ls',
  "X=1 git stash <<<x; ls",
  "X=1 git stash<>/dev/null",
  "X=1 git stash>|log",
  '"git" stash; echo "${x:-"a"}"',
  "git {fd}>/dev/null stash; ls $x",
  "git {fd}>>log stash; ls $x",
  "\"git\" stash; echo ${x:-'a b'}",
  '"git" stash; echo "${x%%(*}"',
  '"git" stash; echo "${x:-a\\}b}"',
])("a quote or a redirect does not hide the command: %s", (command: string) => {
  const patterns = unreadableShellPatterns(command);
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "git stash"))).toBe(true);
});

test("an assignment after a wrapper does not hide a Git subcommand", () => {
  const patterns = unreadableShellPatterns('time V=$(git -C "$(pwd)" stash)');
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "git stash *"))).toBe(true);
});

test.each([
  ["a default with a space", 'ssh host "${a:-b c}" $(echo 1)'],
  ["deep nesting", `${"(".repeat(20_000)}x${")".repeat(20_000)}`],
  ["deep substitutions", `${"$(".repeat(20_000)}`],
])("a reading always ends: %s", (_label: string, command: string) => {
  expect(commandWords(command).arguments.size).toBeLessThan(command.length);
});

test.each([
  "X=1 git stash; ls",
  "X=1 foo; git stash;ls",
  "X=1 foo; git stash& ls",
  "X=1 foo; git stash|cat",
  "X=1 foo; if git stash; then ls; fi",
  "X=1 foo; (git stash; ls)",
  "X=1 foo; timeout 3 /usr/bin/git stash; ls",
  "X=1 bash -c 'git stash; ls'",
  'X=1 git -C "$(pwd)" stash; ls',
  "it's; git stash; ls",
])("a command without arguments matches its rule before a separator: %s", (command: string) => {
  expect(stops(command, "git stash *")).toBe(true);
});

test.each([
  ["a script value", "run-it 'GIT; git log'"],
  ["a script value with an escaped line end", "run-it $'cd sub\\nGIT'"],
  ["a script value with an escape for each character", "run-it $'cd sub\\x0a\\147it st\\u0061sh'"],
  ["a script value with a control character", "run-it $':\\cJGIT'"],
  ["a script value with a long Unicode escape", "run-it $'ls\\U0000000aGIT'"],
  ["a script value with a hexadecimal escape in braces", "run-it $'ls\\x{a}GIT'"],
  ["a script value with an octal escape above one byte", "run-it $'ls\\412GIT'"],
  ["a script value with a text that NUL ends", "run-it $'GIT\\0x'"],
  ["a script value with an escape that Bash keeps", "run-it $'ls \\# ; GIT'"],
  ["echo that stops its output", "echo -e 'GIT\\cx' | $sh"],
  ["echo without a line end", "echo -e 'GIT\\c' | $sh"],
  ["a remote shell", "ssh h 'GIT; ls'"],
  ["a program that AFT does not know", "run-it 'GIT; ls'"],
  ["echo to a shell", "echo 'GIT; git log' | $sh"],
  ["echo with escapes to a shell", "echo -e 'cd sub\\nGIT\\n' | $sh"],
  ["echo with an ANSI value to a shell", "echo $'cd sub\\nGIT' | $sh"],
  ["printf to a shell", "printf 'GIT\\n' | $sh"],
  ["printf with an octal escape", "printf 'ls\\012GIT\\012' | $sh"],
  ["printf with a path", "printf 'ls\\n/usr/bin/GIT\\n' | $sh"],
  ["a script value in a script value", "bash -c \"run-it 'GIT; ls'\" $x"],
  ["a here-string", "$sh <<<'GIT'"],
  ["a here-string with two commands", "$sh <<< 'cd sub; GIT; ls'"],
  ["a here-string with an escape", "$sh <<<$'cd sub\\nGIT'"],
  ["a quoted value after a redirect", "X=1 run-it >log 'GIT; ls'"],
  ["a here-string in a script value", `run-it '$sh <<<"GIT;ls p"; ls'`],
  ["printf after a redirect", "2>a printf 'ls\\nGIT\\n' | $sh"],
  ["a script value after a pattern with a hash", "[[ a =~ ^a|#b ]]; $sh <<<'GIT'"],
  ["a script value after a pattern with a space", "[[ $x =~ (a #b) ]]; run-it 'GIT; ls'"],
  ["a script value after a pattern in if", "if [[ a =~ a|#b ]]; then run-it 'GIT; ls'; fi"],
  ["a script value in a file that a shell reads", "cat > a.md <<E\nrun-it 'GIT; ls'\nE\nsh a.md"],
  ["a script value in an assignment", "! V=$(run-it 'GIT; ls')"],
  ["three levels of escapes", "run-it $'ls\\nrun-it $\\'ls\\\\n$sh <<<\\\\\\'GIT\\\\\\'\\''"],
  ["a script value after find -exec", "find . -exec bash -c 'ls; GIT' _ {} \\;"],
  ["a body that ends with its substitution", "foo $($sh <<E\nrun-it $'ls\\nGIT'\nE) # it's"],
  ["a comment that printf ends", "printf 'ls # c\\n/usr/bin/GIT\\n' | $sh"],
  ["a script value in a body without an end", "$sh <<E\nrun-it $'ls\\nGIT'\nE # c"],
  ["a quote with an escape in quoted backticks", 'ls "`run-it \\"GIT; ls\\"`"'],
  ["a split string of env", "env -S'GIT' $x"],
  ["a long split string of env", "env --split-string='GIT -q' $x"],
  ["a Git alias", "git -c alias.x='!GIT' x"],
  ["a Git alias with two commands", "git -c 'alias.x=!cd sub; GIT; ls' x"],
  ["a Git alias from git config", "git config alias.x '!GIT' $x"],
])("a quoted script is read as a command line: %s", (_label: string, shape: string) => {
  // The inner shell joins the continued line.
  for (const git of ["git stash", "git \\\n  stash"]) {
    const patterns = unreadableShellPatterns(shape.replace("GIT", git));
    expect(patterns.some((pattern) => hostWildcardMatches(pattern, "git stash *"))).toBe(true);
  }
});

test.each([
  "eval 'GIT; git log'",
  "eval rm -rf /srv/other $x",
  "X=1 eval >log 'GIT; ls'",
  "trap 'GIT; ls' EXIT; $x",
  "bash <<<'GIT; $x'",
  "bash <<'E'\nrm -rf /srv/other; $x\nE",
  "timeout 9 bash -s a <<'E'\nGIT; $x\nE",
  "echo 'GIT; ls' | sh; $x",
  "curl $url | bash -x",
  "bash <(echo 'rm -rf /srv/other'); $x",
  "bash /dev/stdin <<<'GIT; $x'",
  "nice2 bash <<<'GIT; $x'",
  'bash -c "cd $W && GIT"',
  "fish -c 'GIT; $x'",
  "bash -c 'eval \"GIT\"; $x'",
  "ls $(bash <<<'GIT')",
  "builtin eval 'GIT; $x'",
  "builtin command builtin eval 'GIT; $x'",
  "coproc eval 'GIT; $x'",
  ". /dev/stdin <<<'GIT; $x'",
  "source <(echo 'GIT; $x')",
  "rbash <<<'GIT; $x'",
  "bash -O extglob -c 'GIT; $x'",
  "bash --posix -c 'GIT; $x'",
  "bash +x -c 'GIT; $x'",
  "bash -ic 'GIT; $x'",
  "bash $o -c 'GIT'",
  "timeout $t bash -c 'GIT'",
  "sudo -u $u sh -c 'GIT'",
  'find . -exec sh -c "GIT; ls $x" \\;',
  "bash -c $'cd sub\\nGIT' $x",
  "python3() { sh; }; python3 - <<'E'\nGIT; ls\nE",
  'a=ls; b=\'() { eval "$@"; }\'; eval "$a$b"\nls GIT;ls p',
  'ls `bash -c "git >\\"\\$(echo a) b\\" stash"`',
  "ls() { \"$@\"; }; ls run-it 'GIT; ls'",
  'ls() { "$@"; }; ls GIT;ls p',
  'ls() { "$@"; }; ls git -C "$(pwd)" stash',
  "run-it $'ls() { \"$@\"; }\\nls GIT;ls p'",
  "alias ls=eval\nls GIT",
])("a script that the module does not read, or a changed program, keeps the question: %s", (shape: string) => {
  expect(unreadableShellPatterns(shape.replace("GIT", "git stash"))).toEqual([]);
});

test.each([
  "it's; git stash; ls",
  'bash -c "it\'s"; $x',
  'foo $(case a in a) git -C "$(pwd)" stash;; esac)',
  "cat <<$'E'\nx\nE\ngit stash",
  "git\\\r\nstash",
])("a text with unclear quotes keeps the question: %s", (command: string) => {
  expect(unreadableShellPatterns(command)).toEqual([]);
});

test.each([
  "X=1 bash ./run.sh a",
  "builtin printf %s $x",
  "foo <<E\n.\n$x\nE",
  "bash $D/run.sh a",
  'bash "$script"',
  "X=1 bash -c 'ls a'",
  "X=$y bash --norc -xec 'ls a'",
  "trap - EXIT; $x",
  "command -v bash; $x",
  ". ./lib.sh; ls $x",
  "find . -exec sh -c 'ls $1' _ {} \\;",
  'X=1 git commit -m "it\'s"',
])("a line without such a script or text gives its texts: %s", (command: string) => {
  expect(unreadableShellPatterns(command)).not.toEqual([]);
});

test.each([
  [4_500, 38],
  [9_000, 76],
])("a value with %i escaped quotes does not make the reader slow", (length, count) => {
  const items = Array.from({ length: count * 3 }, (_, id) => ({ id, title: "Fix the build" }));
  const data = JSON.stringify(items).replaceAll('"', '\\"').slice(0, length);
  const command = `curl -s "${'${API_URL:-"http://localhost:8080"}'}/items" -d "${data}`;
  for (const line of [command, `${command.replace(/\\?"?[^"]*$/, "")}"`, `${command}'"`]) {
    const start = performance.now();
    unreadableShellPatterns(line);
    expect(performance.now() - start).toBeLessThan(200);
  }
});

test.each([
  ["the cells of a table", "X=1 tee a.html <<'E'\n", "<td>a</td>", "\nE"],
  ["words after a redirect", "$x; b ", "<a", ""],
  ["a double hyphen", "$x; ", "a -- ", ""],
  ["words", "$x; b ", "word ", ""],
  ["short commands", "$x; ", "a;", ""],
  ["a name of a builtin", "$x; ", "b eval ", ""],
  ["a name of an alias", "$x; ", "alias ", ""],
  ["open braces", "$x; b ", "${", ""],
  ["commas in open braces", "X=1 git {", ",", ""],
  ["open brackets", "$x; ", "[", ""],
  ["open calculations", "$x; b ", "$((1 ", ""],
])("many of %s do not make the reader slow", (_label, before, part, after) => {
  for (const length of [40_000, 100_000]) {
    const command = before + part.repeat(length / part.length) + after;
    const start = performance.now();
    unreadableShellPatterns(command);
    expect(performance.now() - start).toBeLessThan(600);
  }
});

test("the host does not get a very large number of texts", () => {
  const lines = (count: number) =>
    Array.from({ length: count }, (_, id) => `value_${id} = compute(first_${id}, second)\n`).join(
      "",
    );
  expect(unreadableShellPatterns(`X=1 foo <<'E'\n${lines(200)}E`)).not.toEqual([]);
  expect(unreadableShellPatterns(`X=1 foo <<'E'\n${lines(2_000)}E`)).toEqual([]);
});

test.each([
  `$x ${")".repeat(100_000)}; $x`,
  `$x ${"`)".repeat(50_000)}; $x`,
  `$x; ${"find . -exec ".repeat(7_500)}`,
])("a search in a long word does not take much time", (command: string) => {
  const start = performance.now();
  unreadableShellPatterns(command);
  expect(performance.now() - start).toBeLessThan(500);
});

test("the work of the reader has a limit", () => {
  // The value is read again as a script. Its comment gives no text of its own.
  const command = (length: number) => `run-it '# ${"x".repeat(length)}\nls a'`;
  expect(unreadableShellPatterns(command(40_000))).not.toEqual([]);
  expect(unreadableShellPatterns(command(110_000))).toEqual([]);
});

test.each([
  ["a message", 'git commit -m "Fix it\n\nLong text" --no-verify $x'],
  ["a wrapper", 'cd a && X=1 timeout 9 git commit -m "Fix it\n\nLong text" --no-verify $x'],
  ["a folder option", 'git -C "a b" commit -m "Fix it\n\nLong text" --no-verify $x'],
  ["single quotes", "git commit -m 'Fix it\r\n\r\nLong text' --no-verify $x"],
  [
    "a message from a here-document",
    "git commit -m \"$(cat <<'EOF'\nFix it\n\nLong text\nEOF\n)\" --no-verify",
  ],
  ["backticks", "git commit -m `echo a\necho b` --no-verify"],
  ["two messages", 'git commit -m "a\nb" -m "c\nd" --no-verify $x'],
  ["a quoted script", "run-it 'ls a; git commit -m \"a\nb\" --no-verify'"],
  ["a printed script", "printf 'git commit -m \"a\\nb\" --no-verify\\n' | run-it; bash ./a.sh"],
])("a rule can match both sides of a quoted line end: %s", (_label: string, command: string) => {
  const patterns = unreadableShellPatterns(command);
  const both = patterns.filter((text) => hostWildcardMatches(text, "git commit *--no-verify*"));
  expect(both.length).toBeGreaterThan(0);
});

test.each([
  'git() { "$@"; }; git /usr/bin/git stash; $X',
  'function find { "$@"; }; find /usr/bin/git stash; $X',
  'sed() { "$@"; }; sed /usr/bin/git stash; $X',
  'tar() { "$@"; }; tar /usr/bin/git stash; $X',
])("a function with the name of a known program keeps the question: %s", (command: string) => {
  expect(unreadableShellPatterns(command)).toEqual([]);
});

test.each([
  ["a hash after an array", "a=(1 2)#b; git stash $x"],
  ["a pattern test in a function", "function f { [[ $x =~ ^a|#b ]]; git stash; }; f"],
  ["a pattern test with a blank", "[[ $x =~ a |#b ]]; git stash"],
  ["a shift in a calculation", "((node<<=1))\ngit stash $x"],
  ["a shift in an old calculation", "python3 a.py $[1<<2]\ngit stash $x"],
  ["a continued line after a delimiter", "cat <<E\\\n > a.md\nx\nE\ngit stash $x"],
  ["a continued line in a body", "cat > a.md <<E\nfoo\\\nE\ncat > b.md <<'F'\nE\ngit stash $x\nF"],
  ["a program after an unknown launcher", "prlimit git stash; ls $x"],
  ["a function that starts its words", 'run() { "$@"; }; run git stash; run ls'],
  ["a program after a builtin", "builtin command git stash; ls $x"],
  [
    "an alias in the array of the shell",
    "shopt -s expand_aliases\nBASH_ALIASES[g]='git stash'\ng $x",
  ],
  ["an alias of Git without a shell", "git -c alias.x=stash x $y"],
  ["a split string of env", "env -S'git' stash; ls $x"],
  [
    "a script in a written package.json",
    'cat > package.json <<\'E\'\n{"scripts":{"x":"git stash list"}}\nE\nnpm run x; ls $x',
  ],
])("a command is found after %s", (_label: string, command: string) => {
  expect(stops(command, "git stash *")).toBe(true);
});

test.each([
  ["a comment", "[[ $x == a ]] # git stash"],
  ["a comment after a subshell", "(ls $x) # git stash"],
  ["an operand of a known program", "X=1 rg git stash; ls"],
  ["a name in an archive", "X=1 tar -xf a.tar -- git stash; ls"],
])("a text is still no command: %s", (_label: string, command: string) => {
  expect(stops(command, "git stash *")).toBe(false);
});

test.each([
  "function f { eval 'rm -rf /srv/a'; }; f $x",
  "function f { trap 'rm -rf /srv/a' EXIT; }; f $x",
  "function f { coproc rm -rf /srv/a; }; f; ls $x",
  "X=1 sudo -s <<'E'\nrm -rf /srv/a\nE",
  "sudo -u root -i <<'E'\nrm -rf /srv/a\nE\nls $x",
  "echo 'rm -rf /srv/a' | sudo --login; ls $x",
  "su root <<'E'\nrm -rf /srv/a\nE\nls $x",
  "su -c 'rm -rf /srv/a'; ls $x",
  "X=1 timeout 9 su -c 'rm -rf /srv/a'",
  "script -c 'rm -rf /srv/a'; ls $x",
])("a shell whose script the module does not read keeps the question: %s", (command: string) => {
  expect(unreadableShellPatterns(command)).toEqual([]);
});

test.each([
  "X=1 sudo -u root ls a",
  "X=1 sudo -n ls -s",
  "function f { ls a; }; f $x",
])("a command without such a shell gives texts: %s", (command: string) => {
  expect(unreadableShellPatterns(command)).not.toEqual([]);
});

test("a script gives the text of a command with a quoted line end up to its end", () => {
  const command = `$x; run-it 'git commit -m "a\nb" --no-verify; ls'; bash ./a.sh`;
  const patterns = unreadableShellPatterns(command);
  expect(patterns.some((text) => hostWildcardMatches(text, "git commit *--no-verify"))).toBe(true);
});

test("a quoted line end does not join two commands", () => {
  const patterns = unreadableShellPatterns('git commit -m "a\nb" $x; foo --no-verify');
  const command = patterns.filter((text) => !text.includes(";") && text.includes("--no-verify"));
  expect(command.every((text) => !text.startsWith("git"))).toBe(true);
  const lines = unreadableShellPatterns("git commit -m a $x\nfoo --no-verify\ngit add b");
  expect(lines.some((text) => hostWildcardMatches(text, "git commit *--no-verify*"))).toBe(false);
  // The words of the message do not each give one more text.
  const long = unreadableShellPatterns(`git commit -m "a\n${"word ".repeat(400)}" $x`);
  expect(long.length).toBeLessThan(900);
});

test.each([
  "{git,stash} $x",
  "/usr/bin/gi? stash $x",
  "X=1 timeout 9 /usr/bin/g[i]t stash",
  "git {stash,} $x",
  "git $'st\\x61sh' $x",
  "$'\\147it' stash $x",
  "X=1 bash -c '/usr/bin/gi? stash $x'",
  "echo 'git {stash,list} $x' | $sh",
  "cat > a.sh <<'E'\n/usr/bin/gi? stash\nE\nsh a.sh",
  "cat > a.sh <<'E'\ngit $'st\\x61sh'\nE\nsh a.sh",
  "find . -exec {git,stash} \\; $x",
  "find . -exec git {stash,list} \\; $x",
  "echo '{git,stash}' | $sh",
])("a name that the shell makes keeps the question: %s", (command: string) => {
  expect(unreadableShellPatterns(command)).toEqual([]);
});

test.each([
  "X=1 ls *.ts {a,b}",
  "case $x in a*) ls b;; *) ls c;; esac",
  "${run%% *} a; ${PIPESTATUS[@]}",
  "X=1 git add src/*.ts",
  "[ -f a ] && ls $x",
  "[[ $x == a* ]] && ls b",
  "a[1]=b; ls $x",
  "{ ls a; ls $x; }",
  "X=1 sed 's/a*/b c/' f; bash ./a.sh",
  "X=1 foo <<'E'\nx*y = 2\nE",
  "grep $'\\t' a $x",
  "printf $'\\x1b[0m' $x",
])("a pattern at a different position gives texts: %s", (command: string) => {
  expect(unreadableShellPatterns(command)).not.toEqual([]);
});

test.each([
  ["a process substitution in an expansion", "ls ${y:-<(git stash)}"],
  ["a launcher that reads its program", "cat > cmds.txt <<'E'\ngit stash\nE\nxargs env < cmds.txt"],
  ["a script of node from package.json", "cat > a.md <<'E'\ngit stash\nE\nnode --run x"],
])("a command is found in %s", (_label: string, command: string) => {
  expect(stops(command, "git stash *")).toBe(true);
});

test.each([
  "GIT stash $x",
  "GIT -C a stash $x",
  "/usr/bin/Git stash $x",
  "Timeout 9 GIT stash $x",
])("a host that ignores the case of a name also gets the lower-case name: %s", (command: string) => {
  const matches = (platform: NodeJS.Platform) =>
    unreadableShellPatterns(command, platform).some((text) =>
      hostWildcardMatches(text, "git stash *"),
    );
  expect(matches("darwin")).toBe(true);
  expect(matches("win32")).toBe(true);
  expect(matches("linux")).toBe(false);
});

test("a here-string of one word is a command", () => {
  const patterns = unreadableShellPatterns("$sh <<<'gitk'");
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "gitk *"))).toBe(true);
});

test.each([
  "X=1 cat <<<'git stash'",
  "X=1 printf 'git stash\\n' > a.md",
  "X=1 git commit -m 'a; git stash; b'",
  "X=1 echo 'a; git stash; b'",
  "X=1 echo git stash; ls",
  "X=1 rg 'git stash;' notes; ls",
])("a text about a command is not that command: %s", (command: string) => {
  const patterns = unreadableShellPatterns(command);
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "git stash *"))).toBe(false);
});

test("a long line of assignments does not make the reader slow", () => {
  const start = performance.now();
  commandWords("a=1 ".repeat(25_000));
  expect(performance.now() - start).toBeLessThan(500);
});

test.each([
  ["a comment line", "X=1 foo\n# the way back is git tag probe\nbar"],
  ["a comment after a command", "X=1 foo # git tag probe"],
  [
    "a file that cat writes",
    "X=1 ls\ncat > $D/a.py <<'E'\ngit tag probe\nx = \"it's\"\nE\nwc -l $D/a.py",
  ],
  ["a file that sed prints", "X=1 ls\ncat > a.py <<'E'\ngit tag probe\nE\nsed -n '1,5p' a.py"],
  [
    "a file that Git commits",
    "X=1 ls\ncat > a.py <<'E'\ngit tag probe\nE\ngit -C \"$D\" add a.py && git --no-pager diff --stat",
  ],
  ["a file that cat appends", "X=1 cat <<E >>notes.md\ngit tag probe\nE"],
  ["a Python script", "X=1 foo; python3 -B - a <<'E' 2>&1 | head\ngit tag probe\nE\nbar"],
  ["a Python script with a wrapper", "X=1 timeout 9 python3 <<'E'\ngit tag probe\nE"],
  ["the input of a script", "X=1 bun $D/a.ts <<'E'\ngit tag probe\nE"],
  ["the text of a search", "X=1 rg -n 'foo|git tag probe' src | head"],
  ["the text of a search on two lines", "X=1 grep -n 'foo\ngit tag probe' src"],
  ["an operand of a file program", "X=1 ls a git tag probe; foo"],
  [
    "a file that a different line names",
    "cat > a.py <<'E'\ngit tag probe\nE\npython3 a.py\necho $x",
  ],
  ["a comment in a script for a shell", "X=1 bash -s <<'E'\nfoo\n# git tag probe\nE"],
  ["a Python function", "X=1 python3 - <<'E'\ndef ls():\n  git tag probe\nls()\nE"],
  ["a search for a function", "X=1 rg 'ls() {|git tag probe' src"],
])("text that no program runs is not a command: %s", (_label: string, command: string) => {
  const patterns = unreadableShellPatterns(command);
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "git tag *"))).toBe(false);
});

test.each([
  ["a file that a shell reads", "cat > a.sh <<'E'\nGIT\nE\nbash a.sh"],
  ["a file without a type", "cat > a <<'E'\nGIT\nE"],
  ["a file name with a variable type", "cat > a.$T <<'E'\nGIT\nE"],
  ["a text file that a shell reads from a pipe", "cat > $D/a.md <<'E'\nGIT\nE\ncat $D/a.md | sh"],
  ["a text file that a shell starts", "cat > a.txt <<'E'\nGIT\nE\nls; bash 'a.txt'"],
  ["a text file that the shell sources", "cat > a.md <<'E'\nGIT\nE\n. ./a.md"],
  ["a text file with its name in a variable", "cat > a.md <<'E'\nGIT\nE\nf=a.md\nsh \"$f\""],
  ["a text file with a pattern for its name", "cat > a.md <<'E'\nGIT\nE\nsh a.m?"],
  ["a text file with a second name", "cat > a.md <<'E'\nGIT\nE\nln -s a.md b.md; sh b.md"],
  ["a text file for a shell from a variable", "cat > a.md <<'E'\nGIT\nE\ns=sh; nohup $s a.md"],
  ["a text file that is the text of a command", "ls V=$(cat > a.md <<'E'\nGIT\nE\n$(cat a.md))"],
  ["a text file that a value sources", "{ V=\"$(cat > a.md <<'E'\nGIT\nE\n. ./a.md)\" ls\n}"],
  ["a text file that is a program after a redirect", "cat > a.md <<'E'\nGIT\nE\n2>x ./a.md"],
  ["a text file for xargs", "cat > a.md <<'E'\nGIT\nE\nxargs -a a.md env"],
  ["a text file for parallel", "cat > a.md <<'E'\nGIT\nE\nparallel < a.md"],
  ["a text file for at", "cat > a.md <<'E'\nGIT\nE\nat now < a.md"],
  ["a text file for make", "cat > a.txt <<'E'\nGIT\nE\nmake -f a.txt"],
  ["a text file for a remote shell", "cat > a.md <<'E'\nGIT\nE\nssh h < a.md"],
  ["a text file that find starts", "cat > a.md <<'E'\nGIT\nE\nfind . -name a.md -exec {} \\;"],
  ["a text file that a script sources first", "cat > a.md <<'E'\nGIT\nE\nBASH_ENV=a.md ./run"],
  ["a text file that a POSIX shell sources first", "cat > a.md <<'E'\nGIT\nE\nENV=a.md ./run"],
  ["a shell name with empty quotes", "cat > a.md <<'E'\nGIT\nE\ns$''h a.md"],
  ["a shell name with an escape", "cat > a.md <<'E'\nGIT\nE\ns$'\\x68' a.md"],
  ["a shell name on two lines", "cat > a.md <<'E'\nGIT\nE\ns\\\nh a.md"],
  ["a link to a text file", "cat > a.md <<'E'\nGIT\nE\nchmod +x a.md; ln -s a.md b; ./b"],
  ["a copy of a text file", "cat > a.md <<'E'\nGIT\nE\ncp a.md b; chmod +x b; ./b"],
  ["a link to a shell", "cat > a.md <<'E'\nGIT\nE\nln -s /bin/bash sash; ./sash a.md"],
  [
    "a text file that find starts with a path",
    "cat > a.md <<'E'\nGIT\nE\nfind . -name a.md -exec ./{} \\;",
  ],
  [
    "a text file behind the name of a program",
    "cat > a.md <<'E'\nGIT\nE\nchmod +x a.md; ln -s a.md ls; PATH=.:$PATH ls",
  ],
  ["a text file that sed runs", "cat > a.md <<'E'\nGIT\nE\nsed 's/.*/&/e' a.md"],
  ["a text file that awk runs", "cat > a.md <<'E'\nGIT\nE\nawk '{system($0)}' a.md"],
  [
    "a text file with a remembered path",
    "cat > a.md <<'E'\nGIT\nE\nchmod +x a.md; hash -p ./a.md ls; ls",
  ],
  [
    "a text file that Git starts",
    "cat > a.md <<'E'\nGIT\nE\nchmod +x a.md; git submodule foreach ./a.md",
  ],
  [
    "a text file that sort starts",
    "cat > a.md <<'E'\nGIT\nE\nchmod +x a.md; sort --compress-program=./a.md x",
  ],
  ["a command after a body with a quoted end", "cat > a.md <<$'E'\nx\nE\nGIT\n$E\nls"],
  ["a text file beside an unknown program", "cat > a.md <<'E'\nGIT\nE\nfoo a.md"],
  ["a program with the name of a keyword", "cat > a.md <<'E'\nGIT\nE\n'for' a.md"],
  ["a program with an escaped keyword name", "cat > a.md <<'E'\nGIT\nE\n\\for a.md"],
  ["an escaped keyword before a program", "cat > a.md <<'E'\nGIT\nE\n\\then a.md"],
  [
    "a new search path from printf",
    "cat > a.md <<'E'\nGIT\nE\ncp x ls; chmod +x ls; printf -v PATH '.:%s' \"$PATH\"; ls a.md",
  ],
  ["a new search path from read", "cat > a.md <<'E'\nGIT\nE\ncp x ls; read PATH < p; ls a.md"],
  ["a hidden option of a search", "cat > a.md <<'E'\nGIT\nE\no=--pre=./a.md; rg $o x a.md"],
  ["a hidden option of Git", "cat > a.md <<'E'\nGIT\nE\no=-c; git $o diff.external=./a.md diff"],
  ["a split option value of Git", "cat > a.md <<'E'\nGIT\nE\ngit -C $o diff"],
  [
    "a hidden option of sort",
    "cat > a.md <<'E'\nGIT\nE\no=--compress-program=./a.md; sort -S 1K $o a.md",
  ],
  ["a program in a Git variable", "cat > a.md <<'E'\nGIT\nE\nGIT_EXTERNAL_DIFF=./a.md git diff"],
  ["a pager", "cat > a.md <<'E'\nGIT\nE\nPAGER=./a.md git log"],
  ["an editor", "cat > a.md <<'E'\nGIT\nE\nexport EDITOR=./a.md; git commit"],
  ["a Git transport program", "cat > a.md <<'E'\nGIT\nE\ngit fetch --upload-pack=./a.md x"],
  [
    "a Git configuration from the environment",
    "cat > a.md <<'E'\nGIT\nE\ngit --config-env=diff.external=V diff",
  ],
  ["a Git hook", "cat > a.md <<'E'\nGIT\nE\ncp a.md .git/hooks/pre-commit; git commit -m x"],
  ["a computed variable name", "cat > a.md <<'E'\nGIT\nE\nexport ${P}TH=.; ls a.md"],
  ["a link in a program folder", "cat > a.md <<'E'\nGIT\nE\nln -sf $PWD/a.md ~/.local/bin/ls; ls"],
  ["a copy in a program folder", "cat > a.md <<'E'\nGIT\nE\ncd ~/bin; cp $OLDPWD/a.md ls; ls"],
  ["a script of bun from package.json", "cat > a.md <<'E'\nGIT\nE\nbun run x"],
  ["a program for a rebase", "cat > a.md <<'E'\nGIT\nE\ngit rebase --exec ./a.md x"],
  ["a program for a merge strategy", "cat > a.md <<'E'\nGIT\nE\ngit merge -s x other"],
  [
    "a program for a cherry-pick strategy",
    "cat > a.md <<'E'\nGIT\nE\ngit cherry-pick --strategy=x other",
  ],
  [
    "a copy in the first folder of the search path",
    "cat > a.md <<'E'\nGIT\nE\ncp a.md \"${PATH%%:*}/x\"; ls",
  ],
  ["a script in a later sed option", "cat > a.md <<'E'\nGIT\nE\nsed -n '1,5p' -ee a.md"],
  ["a hidden sed option", "cat > a.md <<'E'\nGIT\nE\no=-ee; sed -n '1,5p' $o a.md"],
  ["an attached Git configuration", "cat > a.md <<'E'\nGIT\nE\ngit -ccore.hooksPath=h commit"],
  ["a text file for a different shell", "cat > a.md <<'E'\nGIT\nE\nf=a.md; rbash $f"],
  ["a text file that is a program", "cat > a.md <<'E'\nGIT\nE\nchmod +x a.md; ./a.md"],
  ["a text file that is a program by a pattern", "cat > a.md <<'E'\nGIT\nE\nchmod +x a.md; ./a.*"],
  ["a body that a loop reads by line", "while read l; do $l; done <<'E'\nls 'a\nGIT\n'\nE"],
  ["a body that a pipe reads by line", "cat <<'E' | while read l; do $l; done\nls 'a\nGIT\n'\nE"],
  [
    "a substitution in a script value of a body",
    "cat <<E | sh\necho 'cat > a.py <<\\E\n$(GIT)\nE' | sh\nE",
  ],
  [
    "a command in a substitution before the body of the outer command",
    "cat > a.py <<'E' && ls $(# c\nGIT\n)\nx\nE",
  ],
  [
    "a command in a process substitution before the body of the outer command",
    "cat > a.py <<'E' && ls <(\nGIT\n)\nx\nE",
  ],
  ["a command in backticks before the body", "cat > a.py <<'E' && ls `\nGIT\n`\nx\nE"],
  ["a body that starts in a substitution", "ls $(cat <<'E')\nx\nE\nGIT"],
  ["a body that goes to a pipe", "cat <<'E' | sh\nGIT\nE"],
  ["a body with only errors in the file", "cat 2> a.py <<'E' | sh\nGIT\nE"],
  ["a body with a second output", "cat > a.py > /dev/stdout <<'E' | sh\nGIT\nE"],
  ["a shell with a body", "bash <<'E'\nGIT\nE"],
  ["a remote shell with a body", "ssh h <<'E'\nGIT\nE"],
  ["a program from a variable", "$run <<'E'\nGIT\nE"],
  ["code that gets the body", "python3 -c 'x' <<'E'\nGIT\nE"],
  ["a substitution in a body", "python3 - <<E\nx = $(GIT)\nE"],
  ["a backtick in a body", "cat > a.py <<E\nx = `GIT`\nE"],
  ["a substitution after a hash in a body", "cat > a.py <<E\n# x $(GIT)\nE"],
  ["a backtick after a hash in a body", "bash <<E\n# x `GIT`\nE"],
  ["a substitution in single quotes in a body", "cat > a.py <<E\nrg '$(GIT)' x\nE"],
  ["a substitution in a body in a substitution", "foo $(cat > a.py <<E\n# $(GIT)\nE\n)"],
  ["a substitution over two lines in a body", "cat > a.py <<E\n$\\\n(GIT)\nE"],
  ["a command after the body", "cat > a.py <<'E'\nx\nE\nGIT"],
  ["a command after a comment", "foo # it's\nGIT"],
  ["a hash in a word", "foo a#b; GIT"],
  ["a hash in a pattern", "[[ $x =~ ^a|#b ]]; GIT"],
  ["a hash in a pattern after time", "time [[ $x =~ ^a|#b ]]; GIT"],
  ["a comment after a pattern", "[[ $x =~ a|b #c\n]]; GIT"],
  ["a pattern outside a test", "echo [[ =~ a|GIT"],
  ["a hash after a space in a pattern", "[[ $x =~ (a #b) ]]; GIT"],
  ["a hash after a bar and a space in a pattern", "[[ $x =~ (a| #b) ]]; GIT"],
  ["a hash in backticks", "foo `a # b`; GIT"],
  ["a hash in backticks on two lines", "foo `a # b`; GIT `\nx`"],
  ["a continued line before a hash", "foo a\\\n#b; GIT"],
  ["a program that rg starts", "rg --pre GIT x"],
  ["the words after a redirect", "cat a > b GIT"],
  ["a substitution in a search", 'rg "$(GIT)" x'],
  ["a process substitution in a file program", "diff <(GIT) b"],
])("a text rule does not hide a program: %s", (_label: string, shape: string) => {
  for (const git of ["git tag probe", "/usr/bin/git tag probe"]) {
    expect(stops(`${shape.replace("GIT", git)}`, "git tag *")).toBe(true);
  }
});

test.each([
  ["an option from a variable", "rg $O git tag probe"],
  ["a function with the name of a file program", 'ls () { "$@"; }; ls git tag probe'],
  ["a function with a keyword", 'function ls { "$@"; }; ls git tag probe'],
  ["an alias", "alias ls=eval\nls git tag probe"],
  [
    "a program that a computed command redefines",
    "c=.\ncat > a.md <<'E'\nls() { \"$@\"; }\nE\n$c ./a.md; ls git tag probe",
  ],
  ["a program that a quoted command redefines", "sour$''ce ./lib; ls git tag probe"],
  ["a function in a script value", "eval 'ls() { \"$@\"; }; ls git tag probe'"],
  ["a function after a keyword", '! function ls { "$@"; }\nls git tag probe'],
  ["an alias in a text for a shell", "echo 'alias ls=eval\nls git tag probe' | sh"],
  ["a function with quotes in its name", 'eval \'l"s"() { "$@"; }\'; ls git tag probe'],
  [
    "a function that eval makes from parts",
    'a=ls; b=\'() { eval "$@"; }\'; eval "$a$b"\nls git tag probe',
  ],
  ["a function from a file", ". ./lib.sh; ls git tag probe"],
  ["a function from a file with a builtin", "builtin . ./lib.sh; ls git tag probe"],
  ["a function for the interpreter", "python3() { sh; }; python3 - <<'E'\ngit tag probe\nE"],
  ["a local program with the name of a file program", "./ls git tag probe"],
])("a word that can be a program stays a typed text: %s", (_label: string, command: string) => {
  expect(stops(command, "git tag *")).toBe(true);
});

test.each([
  ["a Python script", "X=1 python3 - <<'E'\nopen('/x/service.json')\nE"],
  ["a comment", "X=1 foo\n# /x/service.json"],
  ["a search", "X=1 rg password /x/service.json"],
])("a rule that starts with a star applies to text: %s", (_label: string, command: string) => {
  const patterns = unreadableShellPatterns(command);
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "*/service.json*"))).toBe(true);
});

test("a line with text and a command keeps its full form", () => {
  const patterns = unreadableShellPatterns("X=1 rg 'a\nb' x; opencode run");
  expect(patterns.some((pattern) => hostWildcardMatches(pattern, "*; opencode *"))).toBe(true);
});

test("a long text is read in a short time", () => {
  const body = "print('git tag probe') # it is a line\n".repeat(5_000);
  const start = performance.now();
  unreadableShellPatterns(`X=1 cat > a.py <<'E'\n${body}E`);
  expect(performance.now() - start).toBeLessThan(1500);
});
