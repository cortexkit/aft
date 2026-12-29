import { realpathSync } from "node:fs";
import { homedir, userInfo } from "node:os";

export function escapeRegex(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function safeRealpath(p: string): string | null {
  try {
    return realpathSync(p);
  } catch {
    return null;
  }
}

const SECRET_PLACEHOLDER = "<REDACTED_SECRET>";
const URL_CREDENTIAL_PLACEHOLDER = "***";
const KEY_NAME = "[A-Za-z_][A-Za-z0-9_.-]*";
const SENSITIVE_KEY_WORD = /(?:token|password|secret|api[_-]?key|passwd|pwd|credential)/i;
const SEGMENTED_KEY_WORD = /(?:^|[_.-])key(?:$|[_.-])/i;
const CAMEL_CASE_KEY_WORD = /[a-z0-9]Key(?:$|[A-Z_.-])/;
const SHORT_PASSWORD_NAME = /(?:^|_)(?:pw|pass)$/i;
const JWT_PATTERN = /\beyJ[A-Za-z0-9_-]+\.eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\b/g;
const AWS_ACCESS_KEY_ID_PATTERN = /\b(?:AKIA|ASIA|AGPA|AIDA|AROA)[A-Z0-9]{16}\b/g;
// Match the service key shapes in crates/aft-base/src/log_redact.rs.
const SERVICE_KEY_PATTERNS = [
  String.raw`glpat-(?:[A-Za-z0-9_-]{27,300}\.[a-z0-9]{9}|[A-Za-z0-9_-]{20})`,
  "glptt-[a-f0-9]{40}",
  "gldt-[A-Za-z0-9_-]{20}",
  "npm_[A-Za-z0-9]{36}",
  "hf_[A-Za-z0-9]{34}",
  "(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{24,}",
  "AIza[A-Za-z0-9_-]{35}",
  String.raw`hvs\.(?:[A-Za-z0-9_-]{90,300}|[A-Za-z0-9]{24})`,
  String.raw`hvb\.[A-Za-z0-9_-]{138,300}`,
  "dckr_(?:pat|oat)_[A-Za-z0-9]{27}",
  // The services don't publish lengths for these keys. The cutoffs keep
  // ordinary names with these prefixes readable.
  "gsk_[A-Za-z0-9]{40,}",
  "xai-[A-Za-z0-9]{60,}",
  "whsec_[A-Za-z0-9+/]{24,}={0,2}",
  "pypi-AgEIcHlwaS5vcmc[A-Za-z0-9_-]{50,1000}",
  "do[op]_v1_[a-f0-9]{64}",
  "shpat_[A-Fa-f0-9]{32}",
  String.raw`SG\.[A-Za-z0-9=_.-]{66}`,
  "lin_api_[A-Za-z0-9]{40}",
  "ntn_[0-9]{11}[A-Za-z0-9]{35}",
  "sbp_(?:oauth_|v0_)?[a-f0-9]{40}",
  "nvapi-[A-Za-z0-9_-]{60,}",
  "AGE-SECRET-KEY-1[QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L]{58}",
];
const SERVICE_KEY_PATTERN = new RegExp(
  String.raw`\b(?:${SERVICE_KEY_PATTERNS.join("|")})(?![A-Za-z0-9_-])`,
  "g",
);
// Credential query parameters inside a URL. The generic key/value passes below
// cannot see these: they match the URL scheme (`https:`) as the key and swallow
// the rest of the URL as its value. Kept identical to the Rust log redactor
// (crates/aft/src/log_redact.rs); both suites read
// crates/aft/tests/fixtures/log_redaction_cases.json.
const CREDENTIAL_QUERY_PATTERN =
  /([?&](?:[a-z0-9_-]*token|api[_-]?key|apikey|[a-z0-9_-]*secret|password|passwd|pwd)=)[^&\s#"'<>]+/gi;
// `key=` is too generic to mask on its name alone; see looksLikeSecret.
const KEY_QUERY_PATTERN = /([?&]key=)([^&\s#"'<>]+)/gi;
const BASH_SPAWN_LOG = /^([^\r\n]*\bbash spawned task=[^\r\n]*? cmd=)([^\r\n]*)/gm;

/**
 * A `key=` query value counts as a secret when it is long, uses only
 * token-safe characters, and mixes digits with upper- and lower-case letters
 * (an API key such as `AIzaSy…`). Words, paths and single-case hex hashes do
 * not qualify.
 */
function looksLikeSecret(value: string): boolean {
  return (
    value.length >= 16 &&
    /^[A-Za-z0-9_\-.~+/=]+$/.test(value) &&
    /[0-9]/.test(value) &&
    /[A-Z]/.test(value) &&
    /[a-z]/.test(value)
  );
}

// Keep assignment paths and URLs readable, but allow base64 slashes inside
// tokens. Identical to looks_like_assignment_secret in the Rust log redactor.
function looksLikeAssignmentSecret(value: string): boolean {
  return (
    !["/", "~/", "./", "../"].some((prefix) => value.startsWith(prefix)) &&
    !value.includes("://") &&
    looksLikeSecret(value)
  );
}

const quotedSensitiveKeyValuePattern = new RegExp(
  String.raw`((['"])(${KEY_NAME})\2[^\S\r\n]*:[^\S\r\n]*)(['"])([^'"\r\n]+)\4`,
  "gi",
);
const unquotedSensitiveKeyValuePattern = new RegExp(
  String.raw`\b((${KEY_NAME})[^\S\r\n]*[=:][^\S\r\n]*)(['"])([^'"\r\n]+)\3`,
  "gi",
);
const bareSensitiveKeyValuePattern = new RegExp(
  String.raw`\b((${KEY_NAME})[^\S\r\n]*[=:][^\S\r\n]*)([^\s,;&|<>()'"]+)`,
  "gi",
);

function isSensitiveKeyName(keyName: string): boolean {
  return (
    keyName !== "PWD" &&
    (SENSITIVE_KEY_WORD.test(keyName) ||
      SEGMENTED_KEY_WORD.test(keyName) ||
      CAMEL_CASE_KEY_WORD.test(keyName) ||
      SHORT_PASSWORD_NAME.test(keyName))
  );
}

function shouldRedactAssignment(
  prefix: string,
  keyName: string,
  value: string,
  offset: number,
  content: string,
  commandContext: boolean,
): boolean {
  // The query-specific pass already decided whether a generic key is secret.
  if (keyName.toLowerCase() === "key" && /[?&]/.test(content[offset - 1] ?? "")) {
    return false;
  }
  return (
    isSensitiveKeyName(keyName) ||
    (commandContext && prefix.trimEnd().endsWith("=") && looksLikeAssignmentSecret(value))
  );
}

function redactAssignments(content: string, commandContext: boolean): string {
  let sanitized = content.replace(
    unquotedSensitiveKeyValuePattern,
    (
      match: string,
      prefix: string,
      keyName: string,
      valueQuote: string,
      value: string,
      offset: number,
      input: string,
    ) =>
      shouldRedactAssignment(prefix, keyName, value, offset, input, commandContext)
        ? `${prefix}${valueQuote}${SECRET_PLACEHOLDER}${valueQuote}`
        : match,
  );
  sanitized = sanitized.replace(
    bareSensitiveKeyValuePattern,
    (
      match: string,
      prefix: string,
      keyName: string,
      value: string,
      offset: number,
      input: string,
    ) =>
      shouldRedactAssignment(prefix, keyName, value, offset, input, commandContext)
        ? `${prefix}${SECRET_PLACEHOLDER}`
        : match,
  );
  return sanitized;
}

function unquoteShellWord(word: string): string {
  return word.replace(
    /\\(.)|'([^']*)'|"((?:[^"\\]|\\.)*)"/g,
    (_match, escaped, single, double) => escaped ?? single ?? double.replace(/\\(.)/g, "$1"),
  );
}

function maskHeaderValue(word: string): string | undefined {
  const first = word[0];
  const quote = (first === '"' || first === "'") && word.endsWith(first) ? first : "";
  const body = quote ? word.slice(1, -1) : word;
  const colon = body.indexOf(":");
  if (colon < 0) return;
  const name = body.slice(0, colon);
  const header = unquoteShellWord(name);
  if (!/^[\w!#$%&'*+.^`|~-]+$/.test(header) || !/token|api-key|secret/i.test(header)) return;
  const value = body.slice(colon + 1);
  if (!value.trim() || value.trim() === SECRET_PLACEHOLDER) return;
  const padding = /^[ \t]*/.exec(value)?.[0] ?? "";
  return `${quote}${name}:${padding}${SECRET_PLACEHOLDER}${quote}`;
}

function maskDockerPassword(word: string): string | undefined {
  const value = word.replace(/^['"]+|['"]+$/g, "");
  return value && !/^[$<-]/.test(value) ? SECRET_PLACEHOLDER : undefined;
}

// Scan only recorded command lines; a header value can contain several words
// inside one quoted argument. The regex below keeps those words together.
function redactLoggedCommandOptions(command: string): string {
  if (!/curl|wget|gh|docker/.test(command)) return command;
  const words = /[;&|()<>]|(?:[^\s;&|()<>'"\\]|\\.|'[^']*'|"(?:[^"\\]|\\.)*")+/g;
  let expectSubcommand = "";
  let afterOption = false;
  let headerOptions: "short-and-long" | "long" | undefined;
  let dockerLogin = false;
  let maskNext: ((word: string) => string | undefined) | undefined;
  let output = "";
  let copied = 0;
  for (const match of command.matchAll(words)) {
    const raw = match[0];
    if (/^[;&|()<>]$/.test(raw)) {
      expectSubcommand = "";
      headerOptions = undefined;
      dockerLogin = false;
      maskNext = undefined;
      continue;
    }
    const word = unquoteShellWord(raw);
    let masked = maskNext?.(raw);
    if (maskNext) {
      maskNext = undefined;
    } else {
      if (expectSubcommand === "docker" && word === "login") {
        dockerLogin = true;
        expectSubcommand = "";
      } else if (expectSubcommand === "gh" && word === "api") {
        headerOptions = "short-and-long";
        expectSubcommand = "";
      } else if (word.startsWith("-")) {
        // The program's own options stand before its subcommand. The word after
        // one can be its value: `docker --context prod login`.
        afterOption = true;
      } else if (afterOption) {
        afterOption = false;
      } else {
        expectSubcommand = "";
      }
      const shortHeader = headerOptions === "short-and-long" && word.startsWith("-H");
      if (word === "--") {
        headerOptions = undefined;
        dockerLogin = false;
      } else if (headerOptions && (word === "--header" || (shortHeader && word === "-H"))) {
        maskNext = maskHeaderValue;
      } else if (dockerLogin && word === "-p") {
        maskNext = maskDockerPassword;
      } else if (
        (headerOptions && (word.startsWith("--header=") || shortHeader)) ||
        (dockerLogin && word.startsWith("-p"))
      ) {
        const prefix = word.startsWith("--header=") ? "--header=" : word.slice(0, 2);
        const mask = prefix === "-p" ? maskDockerPassword : maskHeaderValue;
        if (raw.startsWith(prefix)) {
          const value = mask(raw.slice(prefix.length));
          if (value) masked = prefix + value;
        } else if (mask(word.slice(prefix.length))) {
          masked = SECRET_PLACEHOLDER;
        }
      } else {
        const program = word
          .split("/")
          .at(-1)
          ?.replace(/\.exe$/, "");
        if (program === "curl") headerOptions = "short-and-long";
        if (program === "wget") headerOptions = "long";
        if (program === "docker" || program === "gh") {
          expectSubcommand = program;
          afterOption = false;
        }
      }
    }
    if (masked) {
      output += command.slice(copied, match.index) + masked;
      copied = match.index + raw.length;
    }
  }
  return output + command.slice(copied);
}

// The same rule as in AFT's log: quotes and brackets end a user name, and an
// apostrophe may be part of a password, except where it looks like the end of
// a quoted address (`'https://host:443','me@host'`).
const URL_USER = `[^@\\s/?#"'<>|\\\\:]`;
const URL_PASSWORD = `(?:[^@\\s/?#"'<>|\\\\]|'+[^@\\s/?#"'<>|\\\\,;:)\\]}])*'*`;
const URL_USERINFO = new RegExp(
  `\\b([a-z][a-z0-9+.-]*://)(?:${URL_USER}+(?::${URL_PASSWORD})?|:${URL_PASSWORD})@`,
  "gi",
);

/**
 * Mask credentials only (tokens, URL userinfo, credential key/values, email
 * addresses), leaving paths alone. `sanitizeContent` adds the path and
 * username passes on top.
 */
export function redactSecrets(content: string): string {
  let sanitized = content;
  const hasLoggedCommand = content.includes("bash spawned task=");
  if (hasLoggedCommand) {
    sanitized = content.replace(
      BASH_SPAWN_LOG,
      (_match: string, prefix: string, command: string) =>
        `${prefix}${redactLoggedCommandOptions(command)}`,
    );
  }
  sanitized = sanitized.replace(URL_USERINFO, `$1${URL_CREDENTIAL_PLACEHOLDER}@`);

  sanitized = sanitized.replace(
    /\b((?:Proxy-)?Authorization[^\S\r\n]*:[^\S\r\n]*(?:Bearer|Basic)[^\S\r\n]+)[A-Za-z0-9._~+/-]+=*/gi,
    `$1${SECRET_PLACEHOLDER}`,
  );
  sanitized = sanitized.replace(/\bgithub_pat_[A-Za-z0-9_]+\b/g, SECRET_PLACEHOLDER);
  sanitized = sanitized.replace(/\bgh[pousr]_[A-Za-z0-9_]{16,}\b/g, SECRET_PLACEHOLDER);
  sanitized = sanitized.replace(/cf(?:at|ut|k|oat)_[A-Za-z0-9_-]{16,}/g, SECRET_PLACEHOLDER);
  sanitized = sanitized.replace(
    /\bsk-(?:live-)?[A-Za-z0-9][A-Za-z0-9_-]{7,}\b/g,
    SECRET_PLACEHOLDER,
  );
  sanitized = sanitized.replace(JWT_PATTERN, SECRET_PLACEHOLDER);
  sanitized = sanitized.replace(AWS_ACCESS_KEY_ID_PATTERN, SECRET_PLACEHOLDER);
  sanitized = sanitized.replace(SERVICE_KEY_PATTERN, SECRET_PLACEHOLDER);
  sanitized = sanitized.replace(CREDENTIAL_QUERY_PATTERN, `$1${SECRET_PLACEHOLDER}`);
  sanitized = sanitized.replace(
    KEY_QUERY_PATTERN,
    (match: string, prefix: string, value: string) =>
      looksLikeSecret(value) ? `${prefix}${SECRET_PLACEHOLDER}` : match,
  );
  sanitized = sanitized.replace(
    quotedSensitiveKeyValuePattern,
    (match: string, prefix: string, _keyQuote: string, keyName: string, valueQuote: string) =>
      isSensitiveKeyName(keyName)
        ? `${prefix}${valueQuote}${SECRET_PLACEHOLDER}${valueQuote}`
        : match,
  );
  sanitized = redactAssignments(sanitized, false);
  sanitized = sanitized.replace(/\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}\b/gi, "<EMAIL>");

  // Session and request IDs often look like tokens. Only the shell command
  // after cmd= is eligible for value-shape masking, not the log metadata.
  if (hasLoggedCommand) {
    sanitized = sanitized.replace(
      BASH_SPAWN_LOG,
      (_match: string, prefix: string, command: string) =>
        `${prefix}${redactAssignments(command, true)}`,
    );
  }

  return sanitized;
}

/**
 * Redact known project/home paths and identifying usernames in logs,
 * diagnostic JSON blocks and the final issue body.
 */
export function sanitizeContent(content: string, context: SanitizeContext = {}): string {
  const username = context.username ?? userInfo().username;
  const home = context.home ?? homedir();
  let sanitized = redactSecrets(content);
  const cwd = process.cwd();
  const roots = new Set([
    cwd,
    safeRealpath(cwd),
    ...(context.projectRoots ?? []).flatMap((root) =>
      root.startsWith("~/") ? [root, home + root.slice(1)] : [root],
    ),
    ...reportProjectRoots(decodedView(content).text),
  ]);
  const candidates = [...roots].filter((root): root is string => Boolean(root));
  for (const root of candidates) {
    const real = safeRealpath(root);
    if (real) roots.add(real);
  }
  // A report may include several project roots, not just the CLI's cwd.
  // Replace nested roots first so their private suffixes cannot survive.
  for (const root of [...roots]
    .filter((root): root is string => Boolean(root))
    .sort((a, b) => b.length - a.length)) {
    if (
      /^(?:\/|[A-Za-z]:[/\\]|~\/)/.test(root) &&
      root !== home &&
      !/^(?:[/\\]|[A-Za-z]:[/\\])$/.test(root)
    ) {
      sanitized = replacePath(sanitized, root, "<PROJECT>");
    }
  }
  if (home && home !== "/") sanitized = replacePath(sanitized, home, "~");
  // Profile-directory components identify users even when they name an account
  // other than the active user.
  sanitized = replaceDecoded(
    sanitized,
    /(?:(?<![\p{L}\p{N}_/.-])|(?<=file:\/\/)|(?<=file:\/\/\/))(?:\/(?:home|Users)\/|[A-Za-z]:\/Users\/)([^/\s"'<>`,;:?#&()[\]{}=]+)/gu,
    (match) => ({ offset: match[0].length - match[1].length, value: "<USER>" }),
  );
  return redactUsername(sanitized, username);
}

export interface SanitizeContext {
  projectRoots?: readonly string[];
  home?: string;
  username?: string;
}

/** Decode for matching only; retain source spans so unrelated text stays byte-for-byte intact. */
function decodedView(content: string) {
  let units = Array.from({ length: content.length }, (_, i) => ({
    char: content[i],
    start: i,
    end: i + 1,
  }));
  const decoded: typeof units = [];
  for (let i = 0; i < units.length; ) {
    const byte = content.slice(i, i + 3);
    const first = /^%[\da-f]{2}$/i.test(byte) ? Number.parseInt(byte.slice(1), 16) : -1;
    const width = first < 0x80 ? 1 : first >= 0xc2 && first <= 0xdf ? 2 : first <= 0xef ? 3 : 4;
    const spelling = content.slice(i, i + width * 3);
    if (first >= 0 && /^(?:%[\da-f]{2})+$/i.test(spelling)) {
      try {
        const value = decodeURIComponent(spelling);
        for (const char of value.split(""))
          decoded.push({ char, start: i, end: i + spelling.length });
        i += spelling.length;
        continue;
      } catch {
        // Malformed URL bytes are not paths; keep them unchanged.
      }
    }
    decoded.push(units[i++]);
  }
  units = [];
  for (let i = 0; i < decoded.length; i++) {
    const unit = decoded[i];
    const next = decoded[i + 1];
    if (unit.char === "\\" && next && (next.char === "/" || next.char === "\\")) {
      units.push({ char: "/", start: unit.start, end: next.end });
      i++;
    } else units.push({ ...unit, char: unit.char === "\\" ? "/" : unit.char });
  }
  return { text: units.map((unit) => unit.char).join(""), units };
}

function replaceDecoded(
  content: string,
  pattern: RegExp,
  replacement: (match: RegExpExecArray) => { offset: number; value: string } | null,
): string {
  const view = decodedView(content);
  let result = "";
  let cursor = 0;
  for (const match of view.text.matchAll(pattern)) {
    const change = replacement(match);
    if (!change) continue;
    const { offset, value } = change;
    const start = view.units[match.index + offset].start;
    const end = view.units[match.index + match[0].length - 1].end;
    result += content.slice(cursor, start) + value;
    cursor = end;
  }
  return result + content.slice(cursor);
}

function replacePath(content: string, path: string, value: string): string {
  const normalized = path.replace(/\\/g, "/").replace(/\/+$/, "");
  if (!normalized) return content;
  const pattern = new RegExp(
    `(?:(?<![\\p{L}\\p{N}_/.-])|(?<=file://)|(?<=file:///))${escapeRegex(normalized)}(?=$|[/\\s"'<>\x60,;:)\\]?#&])`,
    /^[A-Za-z]:/.test(path) ? "giu" : "gu",
  );
  return replaceDecoded(content, pattern, () => ({ offset: 0, value }));
}

/** Root metadata is authoritative; arbitrary absolute paths in commands are not project roots. */
function reportProjectRoots(content: string): string[] {
  return [
    ...content.matchAll(/(?:project root set: |watcher started: )([^\r\n]+)/g),
    ...content.matchAll(
      /(?:\broot=|"(?:projectRoot|project_root|canonical_root)"\s*:\s*)("[^"]+"|'[^']+'|[^\s"'<>`,;]+)/g,
    ),
  ]
    .map((match) => match[1].trim().replace(/^["']|["']$/g, ""))
    .filter((root) => /^(?:\/|[A-Za-z]:\/)/.test(root));
}

/**
 * Recursively sanitize any value by deep-walking objects/arrays. Strings are
 * passed through `sanitizeContent`; other primitives are preserved.
 */
export function sanitizeValue(value: unknown, context: SanitizeContext = {}): unknown {
  const scoped = {
    ...context,
    projectRoots: [...(context.projectRoots ?? []), ...projectRootsFromValue(value)],
  };
  return sanitizeNestedValue(value, scoped);
}

function sanitizeNestedValue(value: unknown, context: SanitizeContext): unknown {
  if (typeof value === "string") {
    return sanitizeContent(value, context);
  }
  if (Array.isArray(value)) {
    return value.map((entry) => sanitizeNestedValue(entry, context));
  }
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, entry]) => [key, sanitizeNestedValue(entry, context)]),
    );
  }
  return value;
}

/** Collect only declared root fields, never arbitrary file/config/cache paths. */
export function projectRootsFromValue(value: unknown): string[] {
  if (!value || typeof value !== "object") return [];
  if (Array.isArray(value)) return value.flatMap(projectRootsFromValue);
  const object = value as Record<string, unknown>;
  const roots = [object.projectRoot, object.project_root, object.canonical_root].filter(
    (root): root is string => typeof root === "string",
  );
  const index = object.index as { roots?: { path?: unknown }[] } | undefined;
  if (index && Array.isArray(index.roots)) {
    for (const root of index.roots)
      if (root && typeof root.path === "string") roots.push(root.path);
  }
  return [...roots, ...Object.values(object).flatMap(projectRootsFromValue)];
}

// Common account names are ordinary words outside identity positions. Masking
// those words in prose or system paths would reveal the account name by contrast.
const COMMON_ACCOUNT_NAMES = new Set([
  "root",
  "admin",
  "administrator",
  "user",
  "dev",
  "developer",
  "test",
  "guest",
  "ubuntu",
  "debian",
  "pi",
  "runner",
  "vagrant",
  "ec2-user",
  "centos",
  "git",
  "docker",
  "build",
  "ci",
]);

/** Mask distinctive usernames as whole words; common names only in identity positions. */
export function redactUsername(content: string, username: string): string {
  if (!username) return content;
  if (!COMMON_ACCOUNT_NAMES.has(username.toLowerCase())) {
    return replaceDecoded(
      content,
      new RegExp(`(?<![\\p{L}\\p{N}_])${escapeRegex(username)}(?![\\p{L}\\p{N}_])`, "gu"),
      () => ({ offset: 0, value: "<USER>" }),
    );
  }
  return replaceDecoded(
    content,
    new RegExp(
      `(?<![\\p{L}\\p{N}_/.-])~${escapeRegex(username)}(?![\\p{L}\\p{N}_])|(?<![\\p{L}\\p{N}_/.-])${escapeRegex(username)}(?=@[\\p{L}\\p{N}])`,
      "gu",
    ),
    (match) => ({ offset: match[0].startsWith("~") ? 1 : 0, value: "<USER>" }),
  );
}
