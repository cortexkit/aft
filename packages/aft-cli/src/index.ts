#!/usr/bin/env node
/**
 * @cortexkit/aft — unified CLI for Agent Foundational Toolkit.
 *
 * Entry point parses argv and dispatches to commands. Harness selection
 * (OpenCode, Pi) is auto-detected from installed config paths; explicit
 * `--harness <name>` overrides detection.
 */

import { cliError, parseCli } from "./lib/argv.js";
import { CLI } from "./lib/cli.js";

const argv = process.argv.slice(2);
const invocation = parseCli(argv);

async function main(): Promise<number> {
  if (invocation.kind === "help") {
    console.log(invocation.text);
    return 0;
  }
  if (invocation.kind === "error") {
    cliError(invocation.path, invocation.message, invocation.json);
    return 2;
  }

  // Enable the proxy only for commands that could fetch something.
  const { enableNodeEnvProxy } = await import("@cortexkit/aft-bridge");
  enableNodeEnvProxy();
  const { path, args } = invocation;
  switch (path) {
    case "version":
      return (await import("./commands/version.js")).runVersion();
    case "setup":
      return (await import("./commands/setup.js")).runSetup(args);
    case "index":
      return (await import("./commands/index.js")).runIndex(args);
    case "backups":
    case "backups purge":
      return (await import("./commands/backups.js")).runBackups(
        path === "backups" ? [] : ["purge", ...args],
      );
    case "cache":
    case "cache prune-legacy":
    case "cache clean-old":
      return (await import("./commands/cache.js")).runCache(
        path === "cache" ? [] : [path.slice("cache ".length), ...args],
      );
    case "doctor --profile":
      return (await import("./commands/doctor.js")).runDoctorProfile(["--profile", ...args]);
    case "doctor lsp":
      return (await import("./commands/lsp.js")).runLspDoctor({ argv: args });
    case "doctor filters":
    case "doctor filters trust":
    case "doctor filters untrust":
      return (await import("./commands/doctor-filters.js")).runDoctorFilters({
        argv: path === "doctor filters" ? args : [path.slice("doctor filters ".length), ...args],
      });
    case "doctor reset-build-breaker":
      return (await import("./commands/doctor.js")).runDoctorBuildBreakerReset(args);
    case "doctor":
    case "doctor --issue":
    case "doctor --reconfigure":
    case "doctor --fix":
    case "doctor --clear":
    case "doctor --force":
      return (await import("./commands/doctor.js")).runDoctor({
        clear: path === "doctor --clear",
        fix: path === "doctor --fix",
        force: path === "doctor --force",
        issue: path === "doctor --issue",
        reconfigure: path === "doctor --reconfigure",
        argv: argv.slice(1),
      });
    case "":
      return 0;
  }
}

/**
 * Last line of defence for setup and doctor: an unexpected error prints one
 * readable line (with the owner and fix command for a permission error)
 * instead of a Node stack trace. `--verbose` keeps the stack for debugging.
 */
async function reportFatal(error: unknown): Promise<number> {
  const { formatFsError } = await import("./lib/fs-errors.js");
  if (invocation.kind === "run" && invocation.json) {
    cliError(invocation.path, formatFsError(error), true);
    return 1;
  }
  const { log, outro } = await import("./lib/prompts.js");
  log.error(formatFsError(error));
  if (argv.includes("--verbose") && error instanceof Error && error.stack) {
    process.stderr.write(`${error.stack}\n`);
  }
  outro(`${CLI} ${argv[0] ?? ""} stopped — see the error above.`.replace(/\s+/g, " "));
  return 1;
}

main()
  .catch(reportFatal)
  .then((code) => {
    process.exitCode = code;
  });
