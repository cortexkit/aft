/**
 * Texts of a shell line that the scanner cannot read, for a comparison with the
 * host's permission rules.
 *
 * This is a text comparison, not a shell parser. It cannot find a command that
 * the line builds from variables or reads from a file. A line can hide a command
 * after a separator, a wrapper, a folder name or a Git option, so the host gets
 * the text from each of these positions.
 *
 * A path that a program only receives is not a program: `bun check.js --repo
 * org/opencode` must not match a rule for `opencode`. So a path after a program
 * keeps its folder in the texts, also when the program is not known, such as
 * `strace /usr/bin/git`. A quoted value is read as a script when a program of
 * the line can run it.
 *
 * Where the reader cannot tell what a part of the line is, there are no texts,
 * so the question of the scanner stays.
 */

/** macOS and Windows find `git` for the name `GIT`. */
let foldsCase = false;

/** The name of a program, as the host finds it. */
function basename(word: string): string {
  const name = word.slice(word.lastIndexOf("/") + 1);
  return foldsCase ? name.toLowerCase() : name;
}

const ASSIGNMENT = /^[A-Za-z_][A-Za-z_0-9]*=/;

type WrapperOptions = {
  shortValue?: string;
  shortFlag?: string;
  longValue?: string;
  longFlag?: string;
  positional?: number;
  numericOption?: boolean;
  numericPosition?: boolean;
  assignments?: boolean;
  requiresOption?: boolean;
};

// Options of programs that start a different program.
// Unknown options or modes keep the basename because the program position is not certain.
const WRAPPERS: ReadonlyMap<string, WrapperOptions> = new Map([
  [
    "sudo",
    {
      shortValue: "CDRTacgprtu",
      shortFlag: "ABEHNPSbikns",
      assignments: true,
      longValue:
        "auth-type chdir chroot close-from command-timeout group host login-class prompt role type user",
      longFlag:
        "askpass background bell login no-update non-interactive preserve-groups reset-timestamp set-home shell stdin",
    },
  ],
  ["doas", { shortValue: "au", shortFlag: "n" }],
  [
    "timeout",
    {
      shortValue: "ks",
      shortFlag: "fpv",
      longValue: "kill-after signal",
      longFlag: "foreground preserve-status verbose",
      positional: 1,
    },
  ],
  ["nice", { shortValue: "n", longValue: "adjustment", numericOption: true }],
  [
    "ionice",
    { shortValue: "cn", shortFlag: "t", longValue: "class classdata", longFlag: "ignore" },
  ],
  ["stdbuf", { shortValue: "eio", longValue: "error input output", requiresOption: true }],
  ["setsid", { shortFlag: "cfw", longFlag: "ctty fork wait" }],
  [
    "chrt",
    {
      shortValue: "DPTUX",
      shortFlag: "GORabdefiorv",
      longValue: "clamp-max clamp-min sched-deadline sched-period sched-runtime",
      longFlag: "all-tasks batch deadline ext fifo idle other reset-on-fork rr verbose",
      positional: 1,
      numericPosition: true,
    },
  ],
  ["taskset", { shortFlag: "ac", longFlag: "all-tasks cpu-list", positional: 1 }],
  [
    "flock",
    {
      shortValue: "Ew",
      shortFlag: "Fenosux",
      longValue: "conflict-exit-code length start timeout wait",
      longFlag: "close exclusive fcntl nb no-fork nonblock nonblocking shared unlock verbose",
      positional: 1,
    },
  ],
  [
    "time",
    {
      shortValue: "fo",
      shortFlag: "apqv",
      longValue: "format output output-file",
      longFlag: "append portability quiet verbose",
    },
  ],
]);

const UNCERTAIN_COMMAND =
  /^(?:if|then|else|elif|while|until|for|select|case|do|function|coproc|\.|source|eval|find|sh|dash|zsh|ksh|fish|bun|node|python[0-9.]*|perl|ruby|awk|make|ssh)$/;

function wrapperTarget(
  words: readonly string[],
  start: number,
  program: string,
): number | undefined {
  let next = start + 1;
  const opts = WRAPPERS.get(program);
  if (program === "nohup") return next + Number(words[next] === "--");
  if (program === "xargs") {
    for (let option = words[next]; option?.startsWith("-"); option = words[next]) {
      next++;
      if (option === "--") break;
      if (
        !/^-(?:[0prtx]+|[0prtx]*[aEdILnPs].+)$/.test(option) &&
        !/^--(?:null|interactive|no-run-if-empty|verbose|exit)$/.test(option) &&
        !/^--(?:arg-file|delimiter|eof|max-(?:args|lines|procs|chars)|replace)=/.test(option)
      ) {
        return undefined;
      }
    }
    return next;
  }
  if (start === 0 && words[0] === "time") {
    if (words[next] === "-p") {
      next++;
      if (words[next] === "--") return next + 1;
    }
    return words[next]?.startsWith("-") ? undefined : next;
  }
  if (program === "env" || program === "command" || program === "exec") {
    for (let word = words[next]; word; word = words[next]) {
      if (word === "--") {
        next++;
        break;
      }
      if (program === "env") {
        if (/^(?:-u|--unset|-C|--chdir)$/.test(word)) next += 2;
        else if (
          /^(?:-|-[i0v]|--ignore-environment|--null|--debug)$/.test(word) ||
          /^(?:--(?:unset|chdir)=|-[uC].)/.test(word) ||
          ASSIGNMENT.test(word)
        )
          next++;
        else if (word.startsWith("-")) return undefined;
        else break;
      } else if (program === "command" && word === "-p") next++;
      else if (program === "exec" && /^-(?:c|l|cl|lc)$/.test(word)) next++;
      else if (program === "exec" && word === "-a") next += 2;
      else if (word.startsWith("-")) return undefined;
      else break;
    }
    return next;
  }
  if (!opts) return undefined;
  let sawOption = false;
  for (let word = words[next]; word; word = words[next]) {
    if (word === "--") {
      next++;
      break;
    }
    if (opts.assignments && /^[^/=][^=]*=/.test(word) && !word.startsWith("-")) {
      next++;
      continue;
    }
    if (word === "-" || !word.startsWith("-")) break;
    sawOption = true;
    if (word.startsWith("--")) {
      const [name = "", attached] = word.slice(2).split("=", 2);
      if (opts.longValue?.split(" ").includes(name)) next += attached === undefined ? 2 : 1;
      else if (
        (program === "sudo" && name === "preserve-env") ||
        (attached === undefined && opts.longFlag?.split(" ").includes(name))
      )
        next++;
      else return undefined;
      continue;
    }
    if (opts.numericOption && /^-\d+$/.test(word)) {
      next++;
      continue;
    }
    let step = 1;
    for (let index = 1; index < word.length; index++) {
      const flag = word.charAt(index);
      if (opts.shortValue?.includes(flag)) {
        if (index === word.length - 1) step = 2;
        break;
      }
      if (!opts.shortFlag?.includes(flag)) return undefined;
    }
    next += step;
  }
  if (opts.requiresOption && !sawOption) return undefined;
  if (opts.numericPosition && !/^\d+$/.test(words[next] ?? "")) return undefined;
  next += opts.positional ?? 0;
  if (program === "chrt" && words[next] === "--") next++;
  if (program === "flock" && /^(?:-c|--command)(?:=|$)/.test(words[next] ?? "")) return undefined;
  return next;
}

/** Git options with their value in the next word. Each other word with a hyphen is one option. */
const GIT_VALUE_NAMES =
  "-C|-c|--git-dir|--work-tree|--namespace|--config-env|--super-prefix|--attr-source";
const GIT_VALUE_OPTION = new RegExp(`^(?:${GIT_VALUE_NAMES})$`);
/** An option before the subcommand, at the start of a text without quotes. */
const GIT_OPTION_TEXT = new RegExp(
  `^ (?:(?:${GIT_VALUE_NAMES}) [^ ;&|()\`]+|-[^ ;&|()\`]*)(?=$|[ ;&|()\`])`,
);

type Char = { text: string; at: number };
type Word = {
  text: string;
  chars: Char[];
  quoted: boolean;
  expands: boolean;
  /** The line ends in the word, also in a substitution. */
  lineEnds: number[];
  /** A character code gives a letter. The texts have the code, so a rule does not match the word. */
  decoded?: boolean;
  /** The operator, for the word that stands for a redirect. */
  redirect?: string;
};
/** With `placed` false, the position of the command is not clear, and it has no certain argument. */
type Command = {
  words: Word[];
  placed: boolean;
  /** A label of `case`, such as `*)`. */
  label?: boolean;
  /**
   * A here-document body that is not certainly one script. The outer shell runs each substitution
   * in it, also after `#` or in quotes, or a program such as `read` can run each line.
   */
  looseBody?: boolean;
};

/** Offsets in the command text. */
type CommandWords = {
  arguments: Set<number>;
  /** Text that no program of the line runs. */
  text: Set<number>;
  /** The part of `text` that goes to files. */
  fileText: Set<number>;
  /** What makes `text`, or only `fileText`, uncertain. With `unread` or `pattern`, the line gives no texts. */
  doubts: Set<"redefines a program" | "starts a file" | "unread" | "pattern">;
  /** Values that a shell runs, such as the value of `-c`. As one word, a script is not a program. */
  scripts: Set<number>;
  /** The first character of each Git subcommand. */
  gitSubcommands: Set<number>;
  /** The last character of the command of each word. */
  commandEnds: Map<number, number>;
  /** The reading is in a quoted value, which is often a pattern for a search and not a script. */
  inValue?: boolean;
  /** The words after a program that can start them, such as a launcher that this reader does not know. */
  launched: Set<number>;
  /** The line ends in words. */
  lineEnds: Set<number>;
  /** The first character of each word of such a command, up to the first word with a line end. */
  beforeLineEnds: Set<number>;
  /** The scripts as the inner shell gets them, each with the command ends of its reading. */
  sources: Script[];
  /** Quoted values that are scripts only when a program of the line can run them. */
  values: Array<Script & Pick<CommandWords, "doubts">>;
};
type Script = { source: Source } & Pick<CommandWords, "commandEnds">;

function redirectWord(redirect: string): Word {
  return { text: ">", chars: [], quoted: false, expands: false, lineEnds: [], redirect };
}

function withoutRedirects(words: readonly Word[]): Word[] {
  return words.filter((word, at) => {
    const before = words[at - 1]?.redirect;
    return word.redirect === undefined && (before === undefined || before === "<<");
  });
}

const MAX_DEPTH = 50;

/** This reader cannot follow the quoting. */
class Unclear extends Error {}

/** The line takes too much time, so it gives no texts. */
class TooMuchWork extends Error {}

/**
 * One limit for all work on a line, in characters. A script in a script is read
 * again, each word gives the rest of its line, and the host compares each text
 * with each rule. So the time can grow much faster than the line. To read a
 * character takes more time than to compare it, and each text has a fixed cost.
 */
const MAX_WORK = 2_500_000;
const READ_COST = 15;
const TEXT_COST = 700;
let work = 0;

function spend(cost: number): void {
  work += cost;
  if (work > MAX_WORK) throw new TooMuchWork();
}

/** Reads a shell text into simple commands, also those in substitutions and here-documents. */
class ShellText {
  readonly commands: Command[] = [];
  /** Comments, and the bodies of here-documents that no shell reads. */
  readonly text = new Set<number>();
  readonly fileText = new Set<number>();
  /** The bodies that go to text files, or that are not clear. */
  readonly files: Char[][] = [];
  private index = 0;
  private readonly hereDocs: Array<{
    delimiter: string;
    stripTabs: boolean;
    quoted: boolean;
    words: readonly Word[];
  }> = [];

  constructor(
    private readonly chars: readonly Char[],
    private depth = 0,
  ) {
    spend(chars.length * READ_COST);
  }

  read(): void {
    if (this.depth >= MAX_DEPTH) throw new Unclear();
    this.list(false);
    if (this.hereDocs.length) throw new Unclear();
  }

  private include(reader: ShellText): void {
    this.commands.push(...reader.commands);
    this.files.push(...reader.files);
    for (const at of reader.text) this.text.add(at);
    for (const at of reader.fileText) this.fileText.add(at);
  }

  private look(ahead = 0): string {
    return this.chars[this.index + ahead]?.text ?? "";
  }

  private take(): Char {
    const char = this.chars[this.index++];
    if (!char) throw new Unclear();
    return char;
  }

  /** Commands up to the end of the text, or up to `)`. */
  private list(nested: boolean): void {
    let words: Word[] = [];
    let word: Word | undefined;
    let commandsBefore = 0;
    let wordStart = 0;
    let hasProgram = false;
    let inTest = false;
    const open = () => {
      if (!word) {
        word = { text: "", chars: [], quoted: false, expands: false, lineEnds: [] };
        wordStart = this.index;
        words.push(word);
        commandsBefore = this.commands.length;
      }
      return word;
    };
    const push = (char: Char) => {
      open().text += char.text;
      open().chars.push(char);
    };
    const endWord = () => {
      if (word) {
        spend(this.index - wordStart);
        for (const char of this.chars.slice(wordStart, this.index)) {
          if (char.text === "\n") word.lineEnds.push(char.at);
        }
      }
      if (word?.text === "[[") {
        inTest = words.length < 2 || BEFORE_TEST.test(words.at(-2)?.text ?? "");
      } else if (word?.text === "]]") inTest = false;
      if (word && !ASSIGNMENT.test(word.text)) {
        hasProgram = true;
      } else if (word && hasProgram) {
        // After a wrapper, `NAME=$(...)` is in the position of a program.
        for (const command of this.commands.slice(commandsBefore)) command.placed = false;
      }
      word = undefined;
    };
    const endCommand = (label = false) => {
      endWord();
      // The `)` of a pattern would close the substitution too early.
      if (nested && words.some((item) => item.text === "case" && !item.quoted)) throw new Unclear();
      if (!words.length) return;
      this.commands.push({ words, placed: true, label });
      words = [];
      hasProgram = false;
    };

    while (this.index < this.chars.length) {
      const text = this.look();
      if (nested && text === ")") {
        this.index++;
        endCommand();
        return;
      }
      if (inTest && !word && words.at(-1)?.text === "=~" && !/\s/.test(text)) {
        this.pattern(push, open());
      } else if (text === "\\") {
        // `\for` is not a keyword.
        if (this.look(1) !== "\n") open().quoted = true;
        this.escape(push);
      } else if (text === "'" || text === '"') {
        open().quoted = true;
        this.quoted(push, open());
      } else if (text === "$" && this.look(1) === '"') {
        this.index++;
      } else if (text === "$" || text === "`") {
        open().expands = true;
        if (text === "$" && this.look(1) === "'") {
          open().quoted = true;
          this.ansiQuoted(push, open());
        } else this.expansion(push);
      } else if ((text === "<" || text === ">") && this.look(1) === "(") {
        this.index++;
        open().expands = true;
        this.substitution(() => this.nested());
      } else if (text === "<" || text === ">" || (text === "&" && this.look(1) === ">")) {
        // The descriptor in `2>` or `{fd}>` is not a word.
        const descriptor =
          word && !word.quoted && /^(?:\d+|\{\w+\})$/.test(word.text) ? word.text : "";
        if (descriptor) words.pop();
        endWord();
        hasProgram = true;
        this.redirect(words, descriptor);
      } else if (text === "(") {
        const isArray = word?.text.endsWith("=");
        endCommand();
        if (!this.arithmetic()) this.nested();
        // After an array, `#` belongs to the word.
        if (isArray && this.look() === "#") throw new Unclear();
      } else if (text === "\n") {
        // This line end is not a part of the last word.
        endCommand();
        this.index++;
        this.hereDocBodies();
      } else if (";&|)".includes(text)) {
        this.index++;
        // The `)` of a subshell does not come here.
        endCommand(text === ")");
      } else if (text === " " || text === "\t") {
        this.index++;
        endWord();
      } else if (text === "#" && !word) {
        // In a pattern, `#` can be plain.
        if (inTest) throw new Unclear();
        this.comment();
      } else {
        push(this.take());
      }
    }
    if (nested) throw new Unclear();
    endCommand();
  }

  /** A pattern after `=~`. In it, `#`, `|` and parentheses are plain, also a blank in parentheses. */
  private pattern(push: (char: Char) => void, word: Word): void {
    let open = 0;
    for (let text = this.look(); text; text = this.look()) {
      if (!open && /[\s;&<>)]/.test(text)) return;
      if (text === "\\") this.escape(push);
      else if (text === "'" || text === '"') this.quoted(push, word);
      else if (text === "$" || text === "`") this.expansion(push);
      else {
        open += Number(text === "(") - Number(text === ")");
        push(this.take());
      }
    }
  }

  private comment(): void {
    while (this.index < this.chars.length && this.look() !== "\n") {
      const char = this.take();
      this.text.add(char.at);
    }
  }

  private nested(): void {
    if (this.depth >= MAX_DEPTH) throw new Unclear();
    this.depth++;
    this.index++;
    this.list(true);
    this.depth--;
  }

  /** The shell reads the bodies of the outer command after the substitution. */
  private substitution(read: () => void): void {
    const outer = this.hereDocs.splice(0);
    read();
    if (this.hereDocs.length) throw new Unclear();
    this.hereDocs.push(...outer);
  }

  private escape(push: (char: Char) => void): void {
    this.index++;
    const char = this.take();
    if (char.text === "\r") throw new Unclear();
    if (char.text !== "\n") push(char);
  }

  private quoted(push: (char: Char) => void, word?: Word): void {
    const quote = this.take().text;
    while (this.look() !== quote) {
      const text = this.look();
      if (quote === '"' && text === "\\" && '$`"\\\n'.includes(this.look(1))) {
        this.escape(push);
      } else if (quote === '"' && (text === "$" || text === "`")) {
        if (word) word.expands = true;
        this.expansion(push, true);
      } else {
        push(this.take());
      }
    }
    this.index++;
  }

  /** `$'...'`. In double quotes, these characters are plain text. */
  private ansiQuoted(push: (char: Char) => void, word: Word): void {
    this.index += 2;
    const from = this.index;
    while (this.look() !== "'") {
      if (this.look() === "\\") this.index++;
      this.take();
    }
    const raw = this.chars.slice(from, this.index++);
    const codes = raw.filter(
      (char, at) => char.text === "\\" && /[xuU0-7]/.test(raw[at + 1]?.text ?? ""),
    );
    const hidden = new Set(codes.map((char) => char.at));
    const text = unescaped(raw, true);
    if (text.some((char) => hidden.has(char.at) && /[!-~]/.test(char.text))) word.decoded = true;
    text.forEach(push);
  }

  private expansion(push: (char: Char) => void, inQuotes = false): void {
    const start = this.chars[this.index] as Char;
    // An old form of `$((...))`, where `<<` starts no here-document.
    if (start.text === "$" && this.look(1) === "[") throw new Unclear();
    // An inner shell gets the output. For its reader, that is one more expansion.
    if (start.text === "`" || this.look(1) === "(") push({ text: "$", at: start.at });
    if (start.text === "`") {
      this.index++;
      // The outer shell removes these backslashes before the inner shell reads the text.
      const escapes = inQuotes ? '\\$`"' : "\\$`";
      const inner: Char[] = [];
      while (this.look() !== "`") {
        if (this.look() === "\\") {
          if (escapes.includes(this.look(1))) this.index++;
          else inner.push(this.take());
        }
        inner.push(this.take());
      }
      this.index++;
      const reader = new ShellText(inner, this.depth + 1);
      reader.read();
      this.include(reader);
      return;
    }
    if (this.look(1) === "(") {
      this.index++;
      if (!this.arithmetic()) this.substitution(() => this.nested());
      return;
    }
    push(this.take());
    if (this.look() !== "{") return;
    if (this.depth++ >= MAX_DEPTH) throw new Unclear();
    while (this.look() !== "}") {
      const text = this.look();
      if (/[$`]/.test(text)) this.expansion(push, inQuotes);
      else if (text === "\\") this.escape(push);
      else if (/[<>]/.test(text) && this.look(1) === "(" && !inQuotes) {
        this.index++;
        this.substitution(() => this.nested());
      }
      // In double quotes, the operator tells if a single quote is plain text.
      else if (text === "'" && inQuotes) throw new Unclear();
      else if (text === "'" || text === '"') this.quoted(push);
      else push(this.take());
    }
    push(this.take());
    this.depth--;
  }

  /** Skip `$((...))`, whose `<<` starts no here-document, if it has no command in it. */
  private arithmetic(): boolean {
    if (this.look(1) !== "(") return false;
    let open = 0;
    for (let at = this.index; at < this.chars.length; at++) {
      spend(1);
      const text = this.chars[at]?.text ?? "";
      if (/['"`;\n]/.test(text)) return false;
      if (text === "$" && this.chars[at + 1]?.text === "(") return false;
      if (text === "(") open++;
      if (text === ")" && --open === 1) {
        if (this.chars[at + 1]?.text !== ")") return false;
        this.index = at + 2;
        return true;
      }
    }
    return false;
  }

  private redirect(words: Word[], descriptor: string): void {
    const from = this.index;
    const start = this.take().text;
    if (start === "<" && this.look() === "<" && this.look(1) !== "<") {
      this.index++;
      const stripTabs = this.look() === "-";
      if (stripTabs) this.index++;
      while (this.look() === " " || this.look() === "\t") this.index++;
      let delimiter = "";
      let quote = "";
      let quoted = false;
      while (this.index < this.chars.length && (quote || !/[\s;&|()<>]/.test(this.look()))) {
        const text = this.take().text;
        // `<<$'E'` ends at `E`, and `<<$E` ends at `$E`.
        if (/[$`\n]/.test(text) || (text === "\\" && this.look() === "\n")) throw new Unclear();
        if (/['"\\]/.test(text)) quoted = true;
        if (text === quote) quote = "";
        else if (!quote && (text === "'" || text === '"')) quote = text;
        else if (!quote && text === "\\") delimiter += this.take().text;
        else delimiter += text;
      }
      if (!delimiter) throw new Unclear();
      this.hereDocs.push({ delimiter, stripTabs, quoted, words });
      words.push(redirectWord("<<"));
      return;
    }
    while (/^[<>&|]$/.test(this.look())) this.index++;
    const operator = this.chars.slice(from, this.index).map((char) => char.text);
    words.push(redirectWord(descriptor + operator.join("")));
  }

  /** The outer shell runs the substitutions of a body, also after `#` or in quotes. */
  substitutions(): readonly Command[] {
    while (this.index < this.chars.length) {
      const text = this.look();
      if (text === "\\") this.index += 2;
      else if (text === "$" || text === "`") this.expansion(() => {});
      else this.index++;
    }
    return this.commands;
  }

  private hereDocBodies(): void {
    for (const { delimiter, stripTabs, quoted, words } of this.hereDocs.splice(0)) {
      spend(words.length * READ_COST);
      const lines: Char[][] = [];
      let continued = false;
      for (;;) {
        if (this.index >= this.chars.length) {
          // The end of the text ends a body too, but not in a substitution.
          if (this.depth) throw new Unclear();
          break;
        }
        const start = this.index;
        while (this.index < this.chars.length && this.look() !== "\n") this.index++;
        const line = this.chars.slice(start, ++this.index);
        const text = line
          .map((char) => char.text)
          .join("")
          .replace(/\n$/, "");
        if (text.includes("\r")) throw new Unclear();
        const end = stripTabs ? text.replace(/^\t+/, "") : text;
        if (end === delimiter && !continued) break;
        continued = !quoted && /(?:^|[^\\])(?:\\\\)*\\$/.test(text);
        // In a substitution, Bash also ends the body at `E)`.
        if (
          this.depth &&
          end.startsWith(`${delimiter})`) &&
          end.indexOf(")") === end.lastIndexOf(")")
        ) {
          this.index = start + text.length - end.length + delimiter.length;
          break;
        }
        lines.push(line);
      }
      const body = lines.flat();
      const runs = !quoted && body.some((char, at) => startsSubstitution(char, body[at + 1]));
      const receiver = runs ? undefined : textReceiver(words);
      if (runs) this.commands.push(...new ShellText(body).substitutions());
      if (receiver) {
        if (receiver === "file") this.files.push(body);
        for (const { at } of body) {
          this.text.add(at);
          if (receiver === "file") this.fileText.add(at);
        }
        continue;
      }
      const reader = readerOf(body);
      if (!reader) {
        this.files.push(body);
        continue;
      }
      for (const at of reader.fileText) this.fileText.add(at);
      this.files.push(...reader.files);
      for (const command of reader.commands) this.commands.push({ ...command, looseBody: true });
    }
  }
}

function startsSubstitution(char: Char, next: Char | undefined): boolean {
  // A continued line can stand between the two characters.
  return char.text === "`" || (char.text === "$" && /^[(\\]$/.test(next?.text ?? ""));
}

/** `undefined` when the quoting is not clear. */
function readerOf(chars: readonly Char[]): ShellText | undefined {
  try {
    const reader = new ShellText(chars);
    reader.read();
    return reader;
  } catch (error) {
    if (error instanceof Unclear) return undefined;
    throw error;
  }
}

const LEADING_KEYWORD = /^(?:then|else|do|if|elif|while|until|!|\{)$/;
const BEFORE_TEST = /^(?:then|else|do|if|elif|while|until|!|\{|time|-p|coproc)$/;
const PLAIN_NAME = /^[\w.~+/-]+$/;
const SHELL = /^(?:r?ba|da|a|z|k|mk|ya|c|tc|fi|pw)?sh$/;
const SHELL_FLAGS = /^-[enlixuv]+$/;
const SHELL_SCRIPT_FLAG = /^-[elixuv]*c$/;
const RUNNER = /^(?:python[0-9.]*|node|bun|perl|ruby)$/;
const RUNNER_FLAGS = /^(?:-[BuIEsSO]+|--no-env-file)$/;
const SCRIPT_NAME = /\.(?:sh|py|[cm]?[jt]s|tsx|pl|rb)$/;
/** Files that a shell does not run. */
const TEXT_FILE =
  /[^/]\.(?:py|[cm]?[jt]sx?|jsonc?|jsonl|md|txt|toml|ya?ml|rs|go|css|html|svg|sql|csv|tsv|patch|diff)$/;
/** Programs that do not start a command after `--`. */
const OPERANDS_ONLY =
  /^(?:rm|rmdir|cp|mv|ln|ls|cat|mkdir|touch|chmod|chown|stat|du|test|head|tail|wc|sort|cut|sed|grep|rg|diff|cmp|tar|readlink|realpath|basename|dirname|sha256sum|git)$/;

/** Programs that read or change files and start no other program, except `rg` with one of two options. */
const FILE_PROGRAM =
  /^(?:\/usr)?(?:\/bin\/)?(?:rm|rmdir|cp|mv|ln|ls|cat|mkdir|touch|chmod|chown|stat|du|test|head|tail|wc|cut|grep|rg|diff|cmp|readlink|realpath|basename|dirname|sha256sum)$/;

/** An alias, or a function with the name of a program that this reader knows or with a computed name. */
const KNOWN_NAME = [
  "rm|rmdir|cp|mv|ln|ls|cat|mkdir|touch|chmod|chown|stat|du|test|head|tail|wc|cut|grep|rg|diff|cmp",
  "readlink|realpath|basename|dirname|sha256sum|python[0-9.]*|node|bun|perl|ruby",
  "env|command|exec|nohup|xargs|find|git|sed|sort|tar|tee|echo|printf|read|export|local|set",
  "df|uniq|tr|jq|date|sleep|cd|pwd|umask|true|false|exit|return|break|continue|wait",
  "trap|watch|builtin|eval|source|(?:r?ba|da|a|z|k|mk|ya|c|tc|fi|pw)?sh",
  ...WRAPPERS.keys(),
  String.raw`\$\w+|\$\{[^{}]*\}`,
].join("|");
const STARTS_SHELL = /(?<![\w.-])(?:(?:r?ba|da|a|z|k|mk|ya|c|tc|fi|pw)?sh|coproc)(?![\w./-])/;
/** Programs that do not run the text of a file that the line writes. An interpreter reads its own language. */
const RUNS_NO_FILE = new RegExp(
  String.raw`^(?:${[
    "rm|rmdir|cp|mv|ln|ls|cat|mkdir|touch|chmod|chown|stat|du|df|test|head|tail|wc|cut|grep|diff|cmp",
    "readlink|realpath|basename|dirname|sha256sum|uniq|tr|jq|date|sleep",
    "echo|cd|pwd|umask|true|false|exit|return|break|continue|wait",
    "python[0-9.]*|node|perl|ruby",
  ].join("|")})$`,
);
/** Words of the shell language that stand where a program can stand. */
const SHELL_SYNTAX = /^(?::|\[\[?|\(\(|\}|for|select|case|esac|done|fi|in)$/;
const REDEFINES = /^(?:\.|source|eval|builtin|enable|hash|alias)$/;
/** Git subcommands that start no program that the command line names. */
const GIT_RUNS_NO_FILE =
  /^(?:add|apply|blame|branch|cat-file|check-ignore|checkout|commit|describe|diff|hash-object|log|ls-files|ls-tree|merge-base|mv|reset|restore|rev-list|rev-parse|rm|shortlog|show|show-ref|stash|status|switch|tag|worktree)$/;
const GIT_PLAIN_OPTION = /^(?:--no-pager|-P|--no-optional-locks|--(?:git-dir|work-tree)=.*)$/;
/** Variables that name a program or a file with commands. */
const RUNS_FILE =
  /(?<![\w${])(?:BASH_ENV|ENV|PAGER|EDITOR|VISUAL|RIPGREP_CONFIG_PATH|LD_\w+|GIT_\w+)(?!\w)/;
/** With a changed `PATH` or in a program folder, a link or a copy can take the place of a program. */
const PROGRAM_FOLDER = /(?<!\w)PATH(?!\w)|(?<![\w.-])s?bin(?![\w.-])|\.git\/|\bhooks\b/;
const MAKES_PROGRAM = /(?<![\w.-])(?:ln|cp|mv|install|chmod)(?![\w./-])/;
// Each search stops at the next `alias` or `eval`, so many of them do not take much time.
const EVAL = String.raw`(?<![\w./-])eval\s`;
const REDEFINITION = new RegExp(
  String.raw`\bBASH_ALIASES\b|\balias\s(?:(?!\balias\s)[^\n])*=|${EVAL}(?:(?!${EVAL})[^\n;&|])*[$\`]|\bfunction\s+(?:${KNOWN_NAME})(?![\w.-])|(?<![\w.-])(?:${KNOWN_NAME})\s*\(\s*\)`,
);

/** The index of the program after keywords, assignments and wrappers, or of the word where it is not certain. */
function programAt(
  words: readonly Word[],
  from = 0,
  texts: readonly string[] = words.map((word) => word.text),
): { index: number; certain: boolean } {
  // `function f { ls; }`
  let index = texts[from] === "function" && !words[from]?.quoted ? from + 2 : from;
  const skipAssignments = () => {
    while (ASSIGNMENT.test(texts[index] ?? "")) index++;
  };
  while (LEADING_KEYWORD.test(texts[index] ?? "") && !words[index]?.quoted) index++;
  skipAssignments();
  for (let word = words[index]; word; word = words[index]) {
    if (word.expands || !PLAIN_NAME.test(word.text) || /^[-\d]/.test(word.text)) break;
    const program = basename(word.text);
    if (!WRAPPERS.has(program) && !/^(?:env|command|exec|nohup|xargs)$/.test(program)) {
      return { index, certain: true };
    }
    const target = wrapperTarget(texts, index, program);
    if (target === undefined) break;
    index = target;
    if (program === "env") skipAssignments();
  }
  return { index, certain: false };
}

/** What gets the body of a here-document when no shell reads it. */
function textReceiver(allWords: readonly Word[]): "file" | "interpreter" | undefined {
  const words = withoutRedirects(allWords);
  const { index, certain } = programAt(words);
  if (!certain) return undefined;
  const program = basename(words[index]?.text ?? "");
  let next = index + 1;
  if (program === "cat" && next === words.length) {
    const outputs = allWords.filter((word) => /^(?:1?>|&)/.test(word.redirect ?? ""));
    const [output] = outputs;
    if (!output || outputs.length > 1 || !/^1?>[>|]?$/.test(output.redirect ?? ""))
      return undefined;
    return TEXT_FILE.test(allWords[allWords.indexOf(output) + 1]?.text ?? "") ? "file" : undefined;
  }
  if (!RUNNER.test(program)) return undefined;
  while (RUNNER_FLAGS.test(words[next]?.text ?? "")) next++;
  const script = words[next]?.text ?? "-";
  return script === "-" || (SCRIPT_NAME.test(script) && !/\.sh$/.test(script))
    ? "interpreter"
    : undefined;
}

/** An operand that stands for the input of the shell. The text of `<(...)` is empty. */
const SHELL_INPUT = /^(?:$|\/dev\/(?:stdin|fd\/))/;
/** Shell options with their value in the next word. */
const SHELL_VALUE_OPTION = /^(?:[-+][oO]|--(?:rcfile|init-file))$/;
/** With a different option, or after a word that expands, the module does not read the script after `-c`. */
const READ_SHELL_OPTION = /^(?:-[bcefhlmnprstuvxBC]+|--(?:login|noprofile|norc|restricted))$/;

/**
 * Whether a shell gets a script that the module does not read. It reads only a
 * literal script after `-c`, so it does not know the folders of these scripts.
 */
function hidesFolders(words: readonly Word[]): boolean {
  const texts = words.map((word) => word.text);
  let { index, certain } = programAt(words, 0, texts);
  while (basename(texts[index] ?? "") === "builtin") {
    ({ index, certain } = programAt(words, index + 1, texts));
  }
  const name = basename(texts[index] ?? "");
  const first = texts[index + 1];
  if (/^(?:eval|coproc|su|script)$/.test(name)) return true;
  // `sudo -s` and `sudo -i` start a shell. Their options stand before the program.
  const sudo = texts.findIndex((text) => /^(?:sudo|doas)$/.test(basename(text)));
  if (
    sudo >= 0 &&
    texts.slice(sudo, index).some((text) => /^(?:-\w*[si]|--(?:shell|login)$)/.test(text))
  )
    return true;
  // One word after `-S`, or an alias of Git without `!`, continues with the next words.
  const splits = texts.findIndex((text) => /^(?:-\w*S|--split)/.test(text));
  if (name === "env" && splits >= 0) {
    const value = texts[splits]?.replace(/^(?:-\w*S|--split-string=?)/, "") || texts[splits + 1];
    if (!/\s/.test(value ?? "")) return true;
  }
  if (name === "git" && texts.some((text) => /^alias\.[^=]*=(?!!)/.test(text))) return true;
  if (name === "trap") return !/^-?$/.test(first ?? "");
  if (/^(?:\.|source)$/.test(name)) return first !== undefined && SHELL_INPUT.test(first);
  // These programs start no shell, such as `command -v bash`.
  if (certain ? RUNS_NO_FILE.test(name) : name === "command") return false;
  const shell = words.findIndex((word, at) => at >= index && SHELL.test(basename(word.text)));
  if (shell < 0) return false;
  let next = shell + 1;
  for (let text = words[next]?.text; /^[-+]/.test(text ?? ""); text = words[next]?.text) {
    if (SHELL_SCRIPT_FLAG.test(text ?? "")) {
      // After other programs, the module does not know that this is a shell.
      if (!certain || (shell !== index && name !== "find")) return false;
      const isRead =
        /^(?:ba|da)?sh$/.test(basename(words[shell]?.text ?? "")) &&
        words.slice(shell + 1, next + 1).every(({ text }) => READ_SHELL_OPTION.test(text)) &&
        !words.slice(0, next + 2).some((item) => item.expands && !ASSIGNMENT.test(item.text));
      return !isRead;
    }
    if (text === "-s") return true;
    next += SHELL_VALUE_OPTION.test(text ?? "") ? 2 : 1;
  }
  // `bash $options -c '...'`, but `bash $file` reads a file.
  if (words[next]?.expands && words.slice(next).some(({ text }) => SHELL_SCRIPT_FLAG.test(text)))
    return true;
  return SHELL_INPUT.test(words[next]?.text ?? "");
}

function gitRunsNoFile(operands: readonly Word[]): boolean {
  let next = 0;
  for (let word = operands[0]; word; word = operands[next]) {
    // Without quotes, a value can become more than one word.
    if (word.text === "-C" && !(operands[next + 1]?.expands && !operands[next + 1]?.quoted))
      next += 2;
    else if (GIT_PLAIN_OPTION.test(word.text) && !word.expands) next++;
    else return GIT_RUNS_NO_FILE.test(word.text);
  }
  return true;
}

/** The shell expands these words to names that this reader does not know. An array element is no such word. */
function isPattern(word: Word): boolean {
  const text = word.text.replace(/\$(?:\{[^{}]*\}|[*?@])/g, "");
  return (
    /[*?]|\[[^[]*\]|\{(?=[^{}]*\})[^{}]*(?:,|\.\.)[^{}]*\}/s.test(text) &&
    !/^(?:\[\[?$|\w+\[[^\]]*\]\+?=)/.test(text)
  );
}

/** Whether a program does not run the text of a file with these operands. */
function runsNoFile(name: string, operands: readonly Word[]): boolean {
  const texts = operands.map((word) => word.text);
  // An expansion can hold an option.
  const expands = operands.some((word) => word.expands);
  if (name === "git") return gitRunsNoFile(operands);
  // It runs a command from `package.json`.
  if (name === "node" && texts.some((text) => text.startsWith("--run"))) return false;
  if (name === "rg") return !expands && !startsProgram(name, operands);
  if (name === "sort") return !expands && !texts.some((text) => text.startsWith("--c"));
  // `sed -n '1,5p'` prints lines. Other `sed` scripts can run a line of the file.
  if (name === "sed") {
    const prints = texts[0] === "-n" && /^[\d$,;p ]+$/.test(texts[1] ?? "");
    return prints && !expands && !texts.slice(1).some((text) => text.startsWith("-"));
  }
  // `printf -v`, `read` and `export` can set each variable, also `PATH`.
  if (/^(?:printf|read|export|local|set)$/.test(name)) {
    const names = name === "printf" && texts[0] !== "-v" ? [] : texts;
    return !names.some((text) => /^[^=]*[$`]/.test(text));
  }
  return RUNS_NO_FILE.test(name);
}

/** A text of the line is left out only when each command that the shell starts permits it. */
function addDoubts(words: readonly Word[], found: CommandWords): void {
  const { index, certain } = programAt(words);
  const word = words[index];
  if (!word) {
    // `xargs env` gets its program from the input.
    const starts = words.some(({ text }) => !ASSIGNMENT.test(text) && !LEADING_KEYWORD.test(text));
    if (starts) found.doubts.add("starts a file");
    return;
  }
  const name = basename(word.text);
  const isSyntax = !word.quoted && SHELL_SYNTAX.test(word.text);
  // A computed name without a folder can be `.` or `eval`.
  const computed = !PLAIN_NAME.test(word.text) && !word.text.includes("/");
  const replaces =
    MAKES_PROGRAM.test(name) && words.some((operand) => PROGRAM_FOLDER.test(operand.text));
  if (replaces || REDEFINES.test(name) || (computed && !isSyntax)) {
    found.doubts.add("redefines a program");
  }
  if (isSyntax) return;
  if (!certain || word.text.startsWith("./") || !runsNoFile(name, words.slice(index + 1))) {
    found.doubts.add("starts a file");
  }
}

/** In a quoted value or a body, many texts are not scripts. There, only these names are certainly patterns. */
const CLEAR_PATTERN = /^(?:\{[\w./-]+(?:,[\w./-]*)+\}|[\w./~-]*\/s?bin\/[^\s/]+)$/;
/** Whether a pattern or braces give the name of the program or of the Git subcommand. */
function hasPatternName(words: readonly Word[], inValue: boolean): boolean {
  const { index } = programAt(words);
  const program = words[index];
  if (!program || SHELL_SYNTAX.test(program.text)) return false;
  if (basename(program.text) === "find") {
    spend(words.length * READ_COST);
    const at = words.findIndex(({ text }) => /^-(?:exec|ok)/.test(text));
    return at >= 0 && hasPatternName(words.slice(at + 1), inValue);
  }
  if (basename(program.text) !== "git")
    return isPattern(program) && (!inValue || CLEAR_PATTERN.test(program.text));
  const operand = words.slice(index + 1).find(({ text }) => !text.startsWith("-"));
  return operand !== undefined && isPattern(operand);
}

function readCommand(
  allWords: readonly Word[],
  found: CommandWords,
  looseBody: boolean,
  placed = true,
): void {
  // Each `--` starts a new reading of the words after it.
  spend(allWords.length * READ_COST);
  // The words after a redirect stay possible programs.
  const end = allWords.findIndex((word) => word.redirect !== undefined);
  const words = end < 0 ? allWords : allWords.slice(0, end);
  const texts = words.map((word) => word.text);
  let { index, certain } = programAt(words);
  if (placed) addDoubts(words, found);

  const markArgument = (word: Word) => {
    if (looseBody && /\$\(|[`\n]/.test(word.text)) return;
    for (const char of word.chars) found.arguments.add(char.at);
  };
  const markText = (word: Word) => {
    markArgument(word);
    if (looseBody) return;
    for (const char of word.chars) found.text.add(char.at);
  };
  const prints = printsText(words);
  /** A quoted value can be a script or plain text. */
  const readValues = (values: readonly Word[]) => {
    for (const value of values) {
      readValueScripts(scriptsOf(value, prints), found, looseBody);
    }
  };
  /** The command can start a value that holds a command, and the words after `--`. */
  const markArguments = (from: number) => {
    const divider = texts.indexOf("--", from);
    const values = words.slice(from, divider < 0 ? undefined : divider);
    for (const value of values) {
      if (!/[\s;&|()`]/.test(value.text) && !scriptsOf(value, prints).length) markArgument(value);
    }
    readValues(values);
    if (divider >= 0) readCommand(words.slice(divider + 1), found, looseBody);
  };

  if (!placed) {
    readValues(words);
    return;
  }
  while (certain) {
    const name = texts[index++] ?? "";
    const program = basename(name);
    if (SHELL.test(program)) {
      while (SHELL_FLAGS.test(texts[index] ?? "")) index++;
      const script = words[index + 1];
      if (script && SHELL_SCRIPT_FLAG.test(texts[index] ?? "")) {
        found.sources.push({ ...found, source: sourceOf(script.chars) });
        readScript(script.chars, found, looseBody);
        // `$1` or `$@` in the script can run the words after it.
        if (!script.text.includes("$")) markArguments(index + 2);
        else readValues(words.slice(index + 2));
        return;
      }
    } else if (RUNNER.test(program)) {
      while (RUNNER_FLAGS.test(texts[index] ?? "")) index++;
    } else if (program === "find") {
      // `-exec` starts a program, and an expansion can hold `-exec`.
      const last = words.findIndex(
        (arg, at) => at >= index && (arg.expands || /^-(?:exec|ok)/.test(arg.text)),
      );
      words.slice(index, last < 0 ? undefined : last).forEach(markArgument);
      if (last >= 0) readValues(words.slice(last));
      return;
    } else {
      if (/^(?:for|select)$/.test(program) && texts[index + 1] === "in") index += 2;
      else if (UNCERTAIN_COMMAND.test(program) || program === "trap" || program === "watch") break;
      const operands = words.slice(index);
      if (startsProgram(program, operands)) break;
      const isText =
        FILE_PROGRAM.test(name) && !(program === "rg" && operands.some((word) => word.expands));
      if (isText) operands.forEach(markText);
      else if (OPERANDS_ONLY.test(program)) {
        const runs = (word: Word) => program === "git" && GIT_ALIAS.test(word.text);
        for (const word of operands) if (!runs(word)) markArgument(word);
        readValues(operands.filter(runs));
      } else markArguments(index);
      return;
    }
    const script = words[index];
    if (!script || script.text.startsWith("-")) break;
    if (
      !SCRIPT_NAME.test(script.text) &&
      (SHELL.test(program) || script.expands || !script.text.includes("/"))
    )
      break;
    markArguments(index + 1);
    return;
  }
  readValues(words.slice(index));
}

/** `eval >log '...'` and `bash <<<'...'`. The command reads the text of a here-string. */
function readAfterRedirect(words: readonly Word[], found: CommandWords, looseBody: boolean): void {
  const from = words.findIndex((word) => word.redirect !== undefined);
  const prints = printsText(words);
  for (const [at, word] of words.entries()) {
    if (from < 0 || at <= from) continue;
    const input = words[at - 1]?.redirect?.endsWith("<<<");
    const scripts = input ? [word.chars] : scriptsOf(word, prints);
    readValueScripts(scripts, found, looseBody);
  }
}

/** With more than one reading, no word is certainly an argument or a comment. */
function readValueScripts(
  scripts: ReadonlyArray<readonly Char[]>,
  found: CommandWords,
  looseBody: boolean,
): void {
  for (const script of scripts) {
    readValue(script, scripts.length > 1 ? withoutMarks(found) : found, looseBody);
  }
}

function withoutMarks(found: CommandWords): CommandWords {
  return { ...found, arguments: new Set(), text: new Set() };
}

function readValue(chars: readonly Char[], found: CommandWords, looseBody: boolean): void {
  const value = {
    source: sourceOf(chars),
    commandEnds: new Map(),
    doubts: new Set() as CommandWords["doubts"],
    inValue: true,
  };
  readScript(chars, { ...found, ...value }, looseBody);
  found.values.push(value);
}

function startsProgram(program: string, operands: readonly Word[]): boolean {
  return (
    program === "rg" && operands.some((word) => /^--(?:pre|hostname-bin)(?:=|$)/.test(word.text))
  );
}

function readScript(chars: readonly Char[], found: CommandWords, looseBody: boolean): void {
  for (const char of chars) found.scripts.add(char.at);
  readText(chars, looseBody ? { ...found, text: new Set() } : found);
}

/** `alias.x=!git stash`: Git starts the text after `!` in a shell. */
const GIT_ALIAS = /^(?:[\w.-]+=)?!/;
/** The part of a value before a script: a Git alias, or `-S` of `env`. */
const BEFORE_SCRIPT = /^(?:(?:[\w.-]+=)?!|-\w*S|--split-string=)/;

/** The scripts that a quoted value can hold. `echo` can decode its escapes or keep them. */
function scriptsOf({ quoted, chars, text }: Word, prints: boolean): Array<readonly Char[]> {
  if (!quoted) return [];
  const script = chars.slice(BEFORE_SCRIPT.exec(text)?.[0].length ?? 0);
  const texts = prints && text.includes("\\") ? [script, unescaped(script, false)] : [script];
  const isName = CLEAR_PATTERN.test(text);
  return texts.filter((item) => isName || item.some((char) => /\s/.test(char.text)));
}

function printsText(words: readonly Word[]): boolean {
  return words.some((word) => /^(?:echo|printf)$/.test(basename(word.text)));
}

function sourceOf(chars: readonly Char[]): Source {
  return { text: chars.map((char) => char.text).join(""), at: chars.map((char) => char.at) };
}

const escapes = (octal: string) =>
  new RegExp(
    String.raw`\\(?:x(?:\{([\da-fA-F]+)\}?|([\da-fA-F]{1,2}))|(${octal})|u([\da-fA-F]{1,4})|U([\da-fA-F]{1,8})|(c)(\\\\|.)?|([abeEfnrtv\\'"?]))`,
    "sy",
  );
const ANSI_ESCAPE = escapes("[0-7]{1,3}");
/** `echo -e` has a zero before the three digits. */
const PRINTED_ESCAPE = escapes("0?[0-7]{1,3}");
const CONTROL: Record<string, string> = { a: "\x07", b: "\b", e: "\x1b", E: "\x1b", n: "\n" };

/** The text of `$'...'`, or the output of `printf` and `echo -e`. An unknown escape stays as it is. */
function unescaped(chars: readonly Char[], ansi: boolean): Char[] {
  const { text, at } = sourceOf(chars);
  const pattern = ansi ? ANSI_ESCAPE : PRINTED_ESCAPE;
  const result: Char[] = [];
  for (let index = 0; index < text.length; ) {
    pattern.lastIndex = index;
    const match = pattern.exec(text);
    const [, braces, hex, octal, short, long, stop, control = "", name] = match ?? [];
    let decoded = text.charAt(index);
    if (name) {
      // A line end stays a line end. Each other blank separates words.
      decoded = CONTROL[name] ?? (/[frtv]/.test(name) ? " " : name);
    } else if (match) {
      // `\c` ends the output of `echo`.
      if (stop && !ansi) break;
      const byte = braces ?? hex;
      let code = Number.parseInt(short ?? long ?? "0", 16);
      if (byte) code = Number.parseInt(byte, 16) & 0xff;
      else if (octal) code = Number.parseInt(octal, 8) & 0xff;
      else if (stop) code = control === "?" ? 0x7f : control.toUpperCase().charCodeAt(0) & 0x1f;
      // NUL ends `$'...'`. A shell that reads printed text ignores it.
      if (!code && ansi) break;
      decoded = code && code <= 0x10ffff ? String.fromCodePoint(code) : "";
    }
    for (const unit of decoded.split("")) result.push({ text: unit, at: at[index] as number });
    index += match?.[0].length ?? 1;
  }
  return result;
}

/** A substitution in an option value can hide the subcommand from a text comparison. */
function findGitSubcommand(allWords: readonly Word[], git: number, found: CommandWords): void {
  spend(allWords.length - git);
  const words = withoutRedirects(allWords.slice(git + 1));
  let next = 0;
  for (let text = words[0]?.text; text !== undefined; text = words[next]?.text) {
    if (GIT_VALUE_OPTION.test(text)) next += 2;
    else if (text.startsWith("-")) next++;
    else break;
  }
  const subcommand = words[next]?.chars[0];
  // An option or a redirect stands before the subcommand.
  if (subcommand && words[next] !== allWords[git + 1]) found.gitSubcommands.add(subcommand.at);
}

function readText(chars: readonly Char[], found: CommandWords): void {
  const reader = readerOf(chars);
  if (!reader) {
    found.doubts.add("unread");
    return;
  }
  for (const at of reader.text) found.text.add(at);
  for (const at of reader.fileText) found.fileText.add(at);
  // `while read` can run each line of a file.
  for (const body of reader.files) readValue(body, found, true);
  for (const { words, placed, looseBody, label } of reader.commands) {
    readCommand(words, found, looseBody === true, placed);
    readAfterRedirect(words, found, looseBody === true);
    const plain = withoutRedirects(words);
    addDoubts(plain, found);
    if (hidesFolders(plain)) found.doubts.add("unread");
    const { index } = programAt(plain);
    const program = plain[index];
    const name = basename(program?.text ?? "");
    if (name && !OPERANDS_ONLY.test(name) && !runsNoFile(name, plain.slice(index + 1))) {
      for (const { chars: letters } of plain.slice(index + 1)) {
        if (letters[0]) found.launched.add(letters[0].at);
      }
    }
    // A quoted script is read with its decoded letters.
    const decoded = plain.some((word) => word.decoded && !/\s/.test(word.text));
    const inValue = found.inValue === true || looseBody === true;
    if (!label && (decoded || hasPatternName(plain, inValue))) found.doubts.add("pattern");
    const end = words.flatMap((word) => word.chars).at(-1)?.at;
    const long = words.findIndex((word) => word.lineEnds.length);
    for (const [at, word] of words.entries()) {
      if (long < 0) break;
      for (const lineEnd of word.lineEnds) found.lineEnds.add(lineEnd);
      if (at <= long && word.chars[0]) found.beforeLineEnds.add(word.chars[0].at);
    }
    for (const [at, word] of words.entries()) {
      const start = word.chars[0]?.at;
      if (start === undefined || end === undefined) continue;
      // A script value is one word of the outer command. Its own commands end earlier.
      found.commandEnds.set(start, Math.min(end, found.commandEnds.get(start) ?? end));
      if (basename(word.text) !== "git") continue;
      // An unknown program or a function such as `run() { "$@"; }` can start `git` too.
      if (!found.arguments.has(start) || found.launched.has(start)) {
        findGitSubcommand(words, at, found);
      }
    }
  }
}

/** Reads `command` with shell quoting. A word that it cannot place is in no set. */
export function commandWords(command: string): CommandWords {
  work = 0;
  const found: CommandWords = {
    arguments: new Set(),
    text: new Set(),
    fileText: new Set(),
    doubts: new Set(),
    scripts: new Set(),
    gitSubcommands: new Set(),
    commandEnds: new Map(),
    launched: new Set(),
    lineEnds: new Set(),
    beforeLineEnds: new Set(),
    sources: [],
    values: [],
  };
  try {
    readLine(command, found);
  } catch (error) {
    if (!(error instanceof TooMuchWork)) throw error;
    found.doubts.add("unread");
  }
  return found;
}

function readLine(command: string, found: CommandWords): void {
  const chars = Array.from({ length: command.length }, (_, at) => ({
    text: command.charAt(at),
    at,
  }));
  readText(chars, found);
  const shellText = chars
    .map(({ text, at }) => (found.text.has(at) ? " " : text))
    .join("")
    .replace(/\\\n|\$(?=['"])|['"\\]/g, "");
  // `cat > a.md <<E`, then `cat a.md | sh`.
  const runsText =
    found.doubts.has("starts a file") ||
    [STARTS_SHELL, RUNS_FILE].some((rule) => rule.test(shellText));
  // `echo 'git stash; ls'` is a text, but `echo 'git stash; ls' | sh` runs it.
  for (const value of found.values) {
    for (const at of value.commandEnds.keys()) {
      if (!found.commandEnds.has(at)) found.commandEnds.set(at, Infinity);
    }
    if (!runsText) continue;
    found.sources.push(value);
    for (const doubt of value.doubts) found.doubts.add(doubt);
  }
  const replacesProgram = PROGRAM_FOLDER.test(shellText) && MAKES_PROGRAM.test(shellText);
  const defines = [shellText, ...found.sources.map(({ source }) => source.text)].some((text) =>
    REDEFINITION.test(text.replace(/['"\\]/g, "")),
  );
  // After this, each word of the line can be a program.
  if (defines) found.doubts.add("unread");
  const unseen = found.doubts.has("redefines a program") || /\b(?:eval|source)\b/.test(shellText);
  if (replacesProgram || unseen) found.text.clear();
  if (runsText) for (const at of found.fileText) found.text.delete(at);
  // A script in this file is a value in JSON.
  if (runsText && found.fileText.size && /\bpackage\.json\b/.test(shellText)) {
    found.doubts.add("unread");
  }
}

const TOKEN = /[^ ;&|()`]+/g;
const REDIRECT_OPERATOR = String.raw`(?:&>>?|>[>|&]?|<(?:<<|<-?|[>&])?)`;
const REDIRECTION = new RegExp(
  String.raw`(?:(?<![^ ;&|()\`<>])(?:\d+|\{\w+\}))?(?:[<>]&(?:\d+|-)(?=$|[ ;&|()\`<>])|${REDIRECT_OPERATOR} *[^ ;&|()\`<>]+)`,
  "g",
);
function compact(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

function withoutGitGlobals(tail: string): string {
  let rest = tail;
  for (let option = GIT_OPTION_TEXT.exec(rest); option; option = GIT_OPTION_TEXT.exec(rest)) {
    rest = rest.slice(option[0].length);
  }
  return `git${rest}`;
}

function addPattern(patterns: Set<string>, pattern: string): void {
  patterns.add(pattern);
  // An expression such as `[)]+$` takes too long when a text has many `)` before its end.
  let end = pattern.length;
  while (end > 0 && ")`".includes(pattern.charAt(end - 1))) end--;
  const withoutClosers = pattern.slice(0, end).trimEnd();
  if (withoutClosers) patterns.add(withoutClosers);
}

function addSuffixForms(
  patterns: Set<string>,
  suffix: string,
  hereDoc: boolean,
  programPosition: boolean,
): void {
  if (!suffix) return;
  addPattern(patterns, suffix);
  const first = /^[^ ;&|()`]+/.exec(suffix)?.[0];
  if (!first) return;
  const program = basename(first);
  const tail = suffix.slice(first.length);
  const addBasename = programPosition && !ASSIGNMENT.test(first);
  if (addBasename && program) addPattern(patterns, program + tail);
  if (first === "git" || (addBasename && program === "git")) {
    addPattern(patterns, withoutGitGlobals(tail));
  }
  if (hereDoc) {
    const bare = first.split("<<", 1)[0];
    const bareName = bare && programPosition && basename(bare);
    if (bare) patterns.add(bare);
    if (bareName) patterns.add(bareName);
  }
}

function addSuffixVariants(
  patterns: Set<string>,
  suffix: string,
  hereDoc: boolean,
  programPosition: boolean,
): void {
  addSuffixForms(patterns, suffix, hereDoc, programPosition);
  const noRedirections = compact(suffix.replace(REDIRECTION, " "));
  if (noRedirections !== suffix) addSuffixForms(patterns, noRedirections, hereDoc, programPosition);
}

function firstUnmatchedCloser(suffix: string): number {
  let depth = 0;
  for (let index = 0; index < suffix.length; index++) {
    if (suffix[index] === "(") depth++;
    if (suffix[index] === ")") {
      if (!depth) return index;
      depth--;
    }
    if (suffix[index] === "`") return index;
  }
  return -1;
}

type Source = { text: string; at: number[] };

/** Replace each match and keep the command offset of each character. */
function edit(source: Source, pattern: RegExp, replacement: (part: string) => string): Source {
  let text = "";
  const at: number[] = [];
  const copy = (from: number, to: number) => {
    text += source.text.slice(from, to);
    for (let index = from; index < to; index++) at.push(source.at[index] as number);
  };
  let last = 0;
  for (const match of source.text.matchAll(pattern)) {
    copy(last, match.index);
    const replaced = replacement(match[0]);
    text += replaced;
    let from = 0;
    for (let index = 0; index < replaced.length; index++) {
      const found = match[0].indexOf(replaced.charAt(index), from);
      at.push(source.at[match.index + Math.max(found, 0)] as number);
      if (found >= 0) from = found + 1;
    }
    last = match.index + match[0].length;
  }
  copy(last, source.text.length);
  return { text, at };
}

function compactSource(source: Source): Source {
  return edit(
    edit(source, /\s+/g, () => " "),
    /^ | $/g,
    () => "",
  );
}

function linesOf(source: Source): Source[] {
  const lines: Source[] = [];
  let start = 0;
  for (const end of [...source.text.matchAll(/\r?\n/g), undefined]) {
    const stop = end?.index ?? source.text.length;
    lines.push({ text: source.text.slice(start, stop), at: source.at.slice(start, stop) });
    if (end) start = stop + end[0].length;
  }
  return lines.filter((line) => line.text.trim());
}

/** The lines after the shell joins continued lines, with and without a space at the join. */
function joinedLinesOf(source: Source): Source[] {
  if (!/\\\r?\n/.test(source.text)) return linesOf(source);
  return ["", " "].flatMap((space) => linesOf(edit(source, /\\\r?\n/g, () => space)));
}

/** `suffix` without the commands after its first command. */
function firstCommand(source: Source, index: number, end: number | undefined): string {
  if (end === undefined) return source.text.slice(index).split(/[;&|]/, 1)[0]?.trimEnd() ?? "";
  if (end === Infinity) return source.text.slice(index);
  // The search starts at the command, because a line can have many commands.
  let after = index;
  while (after < source.at.length && (source.at[after] as number) <= end) after++;
  const text = source.text.slice(index, after);
  return after < source.at.length ? text.trimEnd() : text;
}

/** The texts of a command. */
class Texts extends Set<string> {
  override add(text: string): this {
    if (!this.has(text)) spend(text.length + TEXT_COST);
    return super.add(text);
  }
}

/** With `only`, these words give their texts, but not the full line. */
function addLineVariants(
  patterns: Texts,
  source: Source,
  words: CommandWords,
  only?: ReadonlySet<number>,
): void {
  const normalized = source.text;
  if (normalized && !only) patterns.add(normalized);
  const hereDoc = normalized.includes("<<");
  for (const token of normalized.matchAll(TOKEN)) {
    const offset = source.at[token.index] as number;
    if (words.text.has(offset) || (only && !only.has(offset))) continue;
    const programPosition = !words.arguments.has(offset);
    const gitSubcommand = words.gitSubcommands.has(offset);
    const texts = [normalized.slice(token.index)];
    // A rule for `git stash *` does not match `git stash; ls`.
    if (programPosition || gitSubcommand) {
      const command = firstCommand(source, token.index, words.commandEnds.get(offset));
      if (command !== texts[0]) texts.push(command);
    } else if (words.launched.has(offset)) {
      // An unknown program can start this word, and `git stash;` does not match either.
      const command = firstCommand(source, token.index, words.commandEnds.get(offset));
      if (/^[;&|]/.test(normalized.slice(token.index + command.length))) texts.push(command);
    }
    if (gitSubcommand) texts.push(...texts.map((text) => `git ${text}`));
    for (const text of texts) {
      addSuffixVariants(patterns, text, hereDoc, programPosition);
      const closer = firstUnmatchedCloser(text);
      if (closer >= 0 && closer < text.length - 1) {
        addSuffixVariants(patterns, text.slice(0, closer + 1), hereDoc, programPosition);
      }
    }
  }
}

/**
 * Give the host policy more text to match without claiming to parse the shell.
 * The result is empty when the reader cannot tell what a part of the line is,
 * or when the line takes too much time.
 */
export function unreadableShellPatterns(
  command: string,
  platform: NodeJS.Platform = process.platform,
): string[] {
  foldsCase = platform === "darwin" || platform === "win32";
  try {
    return textsOf(command);
  } catch (error) {
    if (error instanceof TooMuchWork) return [];
    throw error;
  }
}

function textsOf(command: string): string[] {
  const words = commandWords(command);
  if (words.doubts.has("unread") || words.doubts.has("pattern")) return [];
  const whole: Source = { text: command, at: Array.from({ length: command.length }, (_, i) => i) };
  const lines = joinedLinesOf(whole);
  const isText = (line: Source) =>
    line.at.every((at, index) => words.text.has(at) || /[\s'"\\]/.test(line.text.charAt(index)));
  const patterns = new Texts();
  const quotedVariants: Source[] = [];
  const bare = (line: Source) => compactSource(edit(line, /\$(?=["'])|['"\\]/g, () => ""));
  // A line end in a word does not end a command, but a rule compares one line. So
  // a command with such a line end also gives a text with a blank in its place.
  const addLongCommands = ({ text, at }: Source, found: CommandWords) => {
    if (!words.lineEnds.size) return;
    const joined = Array.from(at, (offset, index) =>
      text[index] === "\n" && words.lineEnds.has(offset) ? " " : text.charAt(index),
    );
    for (const line of joinedLinesOf({ text: joined.join(""), at })) {
      addLineVariants(patterns, bare(line), found, words.beforeLineEnds);
    }
  };
  for (const { source, commandEnds } of words.sources) {
    const inner = { ...words, commandEnds };
    for (const line of joinedLinesOf(source)) addLineVariants(patterns, bare(line), inner);
    addLongCommands(source, inner);
  }
  addLongCommands(whole, words);
  for (const line of lines) {
    const normalized = bare(line);
    if (isText(line)) {
      // A rule that starts with `*` also applies to text. A rule for a program does not match after `<<`.
      for (const text of [line.text, normalized.text]) patterns.add(`<< ${text}`);
      continue;
    }
    patterns.add(line.text);
    // Spaces inside a quoted Git option value do not start another argument.
    const joined = edit(line, /\\.|'[^']*'|"(?:\\.|[^"\\])*"/g, (part) =>
      part.startsWith("\\") ? part : part.replace(/\s/g, ""),
    );
    addLineVariants(patterns, normalized, words);
    if (joined.text === line.text) continue;
    const joinedNormalized = bare(joined);
    if (joinedNormalized.text !== normalized.text) quotedVariants.push(joinedNormalized);
  }
  const joinedWords = {
    ...words,
    arguments: new Set([...words.arguments, ...words.scripts]),
  };
  for (const variant of quotedVariants) addLineVariants(patterns, variant, joinedWords);
  return patterns.size ? [...patterns] : [command];
}
