import { CLI } from "./cli.js";

type Option = {
  names: readonly string[];
  description: string;
  value?: string;
  inline?: boolean;
  valid?: (value: string) => boolean;
  required?: boolean;
};

type Level = {
  path: string;
  description: string;
  aliases?: readonly string[];
  options?: readonly Option[];
  operand?: { label: string; required?: boolean; valid?: (value: string) => boolean };
  json?: string;
};

const flag = (names: string, description: string): Option => ({
  names: names.split(" "),
  description,
});

const value = (name: string, label: string, description: string, inline = false): Option => ({
  names: [name],
  value: label,
  description,
  inline,
});

const help = flag("--help -h", "Show this help.");
const yes = flag("--yes -y", "Confirm without prompting.");
const json = flag("--json", "Print JSON.");
const harness = {
  ...value("--harness", "opencode|pi|omp", "Select a harness."),
  valid: (name: string) => ["opencode", "pi", "omp"].includes(name),
};
const verbose = flag("--verbose", "Also print internal log lines.");
const featureOptions = [
  { ...harness, inline: true },
  verbose,
  flag("--plan", "Print the feature plan as JSON without writing it."),
  flag("--yes -y", "Save the proposed feature defaults without prompting."),
  value("--answers", "file|-", "Save choices from a file or from standard input (-).", true),
];

export const CLI_LEVELS = [
  { path: "", description: "Set up and check Agent Foundational Toolkit." },
  {
    path: "version",
    aliases: ["--version", "-v", "-V"],
    description: "Show CLI, native binary, and plugin versions.",
  },
  {
    path: "setup",
    description: "Register AFT with your harness and choose features.",
    options: featureOptions,
    json: "--plan",
  },
  { path: "index", description: "Build a one-shot snapshot of configured standing index roots." },
  { path: "backups", description: "Manage undo backups." },
  {
    path: "backups purge",
    description:
      "Preview or remove undo backups from this computer's undo history. Specify --path, --session, or both.",
    options: [
      value("--path", "file-or-dir", "Select backups for a file or under a directory.", true),
      value("--session", "id", "Select backups from one session.", true),
      value("--harness", "name", "Select one harness's backup namespace.", true),
      flag("--yes -y", "Remove backups instead of previewing the removal."),
      json,
    ],
    json: "--json",
  },
  { path: "cache", description: "Manage AFT caches." },
  {
    path: "cache clean-old",
    description: "Remove old caches after moving them to a separate device.",
    options: [flag("--yes", "Confirm removal without prompting.")],
  },
  {
    path: "cache clean-local-model",
    description: "Preview or remove AFT's unused local search model, runtime, and vectors.",
    options: [flag("--yes", "Remove instead of previewing the removal."), json],
    json: "--json",
  },
  {
    path: "doctor",
    description: "Check the health of your AFT installation.",
    options: [harness, verbose],
  },
  {
    path: "doctor --profile",
    description: "Profile a running AFT daemon.",
    operand: {
      label: "seconds",
      valid: (input: string) => /^\d+$/.test(input) && BigInt(input) > 0n,
    },
    options: [
      value("--pid", "pid", "Sample a specific process.", true),
      value("--seconds", "seconds", "Set the CPU sampling duration.", true),
      value("--dsym", "path", "Use a local debug-symbol file.", true),
      json,
      flag("--raw", "Include the raw CPU sample."),
      flag("--memory", "Show the daemon's memory census instead of CPU usage."),
      flag(
        "--writes",
        "Show the daemon's writes instead of CPU usage; cannot be used with --memory.",
      ),
      value(
        "--since",
        "duration",
        "Limit --writes to a recent window (for example 30s or 10m).",
        true,
      ),
      value("--root", "path", "Limit --writes to a repository.", true),
      value("--live", "seconds", "Measure --writes over a live interval.", true),
    ],
    json: "--json",
  },
  {
    path: "doctor lsp",
    description: "Inspect the LSP setup for one file.",
    operand: { label: "file", required: true },
    options: [harness],
  },
  {
    path: "doctor filters",
    description: "List filters and their trust status.",
    options: [harness, value("--show", "name", "Show the source of one filter.")],
  },
  {
    path: "doctor filters trust",
    description: "Trust the current project's filters.",
    options: [harness, flag("--list", "List trusted projects without changing trust.")],
  },
  {
    path: "doctor filters untrust",
    description: "Remove trust for the current project's filters.",
    options: [harness],
  },
  {
    path: "doctor reset-build-breaker",
    description: "Reset a suspended build-breaker entry.",
    options: [
      harness,
      { ...value("--root", "root", "Select a repository."), required: true },
      { ...value("--domain", "domain", "Select the build domain."), required: true },
      { ...value("--fingerprint", "fingerprint", "Select the failure to reset."), required: true },
    ],
  },
  {
    path: "doctor --fix",
    description: "Apply common repairs.",
    options: [harness, verbose, yes, flag("--ci", "Run without prompts in CI.")],
  },
  {
    path: "doctor --clear",
    description: "Choose which caches to clear.",
    options: [harness, verbose],
  },
  {
    path: "doctor --force",
    description: "Clear the plugin cache before checking AFT.",
    options: [harness, verbose],
  },
  {
    path: "doctor --issue",
    description: "Collect diagnostics and open a GitHub issue.",
    options: [harness],
  },
  {
    path: "doctor --reconfigure",
    description: "Rerun the feature wizard.",
    options: featureOptions,
    json: "--plan",
  },
] as const satisfies readonly Level[];

export type CommandPath = (typeof CLI_LEVELS)[number]["path"];

function children(level: Level): readonly Level[] {
  return CLI_LEVELS.filter(
    ({ path }) => path !== "" && path.split(" ").slice(0, -1).join(" ") === level.path,
  );
}

function commandLine(path: string): string {
  return path ? `${CLI} ${path}` : CLI;
}

function usage(level: Level): string {
  const subcommands = children(level);
  const parts: string[] = [commandLine(level.path)];
  if (subcommands.length) parts.push("[<command>]");
  if (level.operand) {
    const operand = `<${level.operand.label}>`;
    parts.push(level.operand.required ? operand : `[${operand}]`);
  }
  const options = level.options ?? [];
  for (const option of options.filter((option) => option.required)) {
    parts.push(`${option.names[0]} <${option.value}>`);
  }
  parts.push(options.some((option) => !option.required) ? "[options]" : "[--help|-h]");
  const lines = [`Usage: ${parts.join(" ")}`, "", level.description];
  if (level.aliases?.length) lines.push(`Aliases: ${level.aliases.join(", ")}`);
  if (subcommands.length) {
    lines.push("", "Commands:");
    for (const child of subcommands) {
      lines.push(`  ${child.path.split(" ").at(-1)}  ${child.description}`);
    }
  }
  lines.push("", "Options:");
  for (const option of [...options, help]) {
    const operand = option.value ? ` <${option.value}>` : "";
    const inline = option.inline ? ` (or ${option.names[0]}=<${option.value}>)` : "";
    lines.push(`  ${option.names.join(", ")}${operand}${inline}  ${option.description}`);
  }
  return lines.join("\n");
}

export function cliError(path: CommandPath, error: string, jsonMode = false): void {
  const help = `${commandLine(path)} --help`;
  if (jsonMode) process.stdout.write(`${JSON.stringify({ error, help })}\n`);
  else process.stderr.write(`${error.replace(/\.$/, "")}; see ${help}\n`);
}

type ParseResult =
  | { kind: "help"; text: string }
  | { kind: "error"; path: CommandPath; message: string; json: boolean }
  | { kind: "run"; path: CommandPath; args: string[]; json: boolean };

const looksLikeOption = (arg: string): boolean => arg !== "-" && arg.startsWith("-");
const quoteArg = (arg: string): string => `'${JSON.stringify(arg).slice(1, -1)}'`;

function optionFor(level: Level, arg: string): Option | undefined {
  const equals = arg.indexOf("=");
  const name = equals < 0 ? arg : arg.slice(0, equals);
  return level.options?.find(
    (option) => option.names.includes(name) && (equals < 0 || option.inline),
  );
}

export function parseCli(argv: readonly string[]): ParseResult {
  const wantsHelp = argv.some((arg) => help.names.includes(arg));
  const args = argv.filter((arg) => !help.names.includes(arg));
  let level: Level = CLI_LEVELS[0];
  while (true) {
    const subcommands = children(level);
    let index = 0;
    if (level.path === "doctor" && args.includes("--profile")) {
      index = args.indexOf("--profile");
    } else if (
      level.path === "doctor" &&
      !subcommands.some((child) => child.path === `doctor ${args[0]}` && !args[0]?.startsWith("-"))
    ) {
      // These selectors can follow a doctor option, not just the word "doctor".
      const action = ["--issue", "--reconfigure", "--fix", "--clear", "--force"].find((arg) =>
        args.includes(arg),
      );
      if (action) index = args.indexOf(action);
    } else if (level.path === "doctor filters") {
      // A filter action can follow the harness option and its value.
      if (args[0] === "--harness" && args[1] && !args[1].startsWith("-")) index = 2;
    }
    const next = args[index];
    const child = subcommands.find(
      (candidate) =>
        candidate.path === [level.path, next].filter(Boolean).join(" ") ||
        candidate.aliases?.some((alias) => alias === next),
    );
    if (!child) break;
    level = child;
    args.splice(index, 1);
  }

  if (wantsHelp || (level.path === "" && args.length === 0)) {
    return { kind: "help", text: usage(level) };
  }
  const path = level.path as CommandPath;
  const json = level.json !== undefined && args.includes(level.json);
  const error = (message: string): ParseResult => ({ kind: "error", path, message, json });
  const unknown = args.find((arg) => looksLikeOption(arg) && !optionFor(level, arg));
  if (unknown !== undefined) return error(`Unknown option ${quoteArg(unknown)}.`);
  const seen = new Set<Option>();
  let operandSeen = false;
  for (let index = 0; index < args.length; index += 1) {
    const arg = args[index];
    if (arg === undefined) break;
    const option = optionFor(level, arg);
    if (option) {
      const equals = arg.indexOf("=");
      const name = equals < 0 ? arg : arg.slice(0, equals);
      if ((path === "cache clean-old" || path === "cache clean-local-model") && seen.has(option))
        return error(`'${name}' was given more than once.`);
      seen.add(option);
      if (option.value) {
        const given = equals >= 0 ? arg.slice(equals + 1) : args[index + 1];
        if (!given || (equals < 0 && looksLikeOption(given))) {
          return error(`'${name}' needs a value${given ? `, got '${given}'` : ""}.`);
        }
        if (option.valid && !option.valid(given)) {
          return error(`Invalid value '${given}' for '${name}'; expected ${option.value}.`);
        }
        if (equals < 0) index += 1;
      }
    } else if (!level.operand || operandSeen || (path === "doctor --profile" && index !== 0)) {
      if (children(level).length) return error(`Unknown command ${quoteArg(arg)}.`);
      return error(`Unexpected argument '${arg}'.`);
    } else {
      if (level.operand.valid && !level.operand.valid(arg)) {
        return error(
          `Invalid ${level.operand.label} '${arg}' for '--profile'; expected a positive integer.`,
        );
      }
      operandSeen = true;
    }
  }
  for (const option of level.options ?? []) {
    if (option.required && !seen.has(option))
      return error(`Missing required option '${option.names[0]}'.`);
  }
  if (level.operand?.required && !operandSeen) return error(`Missing <${level.operand.label}>.`);
  if (
    path === "backups purge" &&
    ![...seen].some(({ names }) => names.includes("--path") || names.includes("--session"))
  ) {
    return error("Specify --path, --session, or both.");
  }
  if (
    (path === "setup" || path === "doctor --reconfigure") &&
    [...seen].some(({ names }) => names.includes("--yes")) &&
    [...seen].some(({ names }) => names.includes("--answers"))
  ) {
    const yes = args.includes("--yes") ? "--yes" : "-y";
    return error(`${yes} and --answers are mutually exclusive.`);
  }
  return { kind: "run", path, args, json };
}
