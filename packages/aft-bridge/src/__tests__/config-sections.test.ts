import { describe, expect, test } from "bun:test";
import { keepValidSettings, type SettingsSchema } from "../config-sections.js";

type Settings = Record<string, unknown>;
type Issue = { path: PropertyKey[]; message: string };

const isMap = (value: unknown): value is Settings =>
  typeof value === "object" && value !== null && !Array.isArray(value);

/**
 * A strict schema with the plugin configs' shape, built by hand because this
 * package has no schema library: `checks` read one key each, and `harnesses`
 * holds blocks of the same keys.
 */
function parseSettings(value: Settings, at: PropertyKey[], issues: Issue[]): Settings {
  const parsed: Settings = {};
  for (const [key, setting] of Object.entries(value)) {
    const path = [...at, key];
    if (key === "indent") {
      if (typeof setting === "number") parsed.indent = Math.min(setting, 8);
      else issues.push({ path, message: "expected a number" });
    } else if (key === "server") {
      if (isMap(setting)) parsed.server = { args: [], ...setting };
      else issues.push({ path, message: "expected a map" });
    } else if (key === "retired") {
      parsed.retired = undefined;
    } else if (key === "formatter") {
      if (!isMap(setting)) {
        issues.push({ path, message: "expected a map" });
        continue;
      }
      for (const [language, tool] of Object.entries(setting)) {
        if (!["nixfmt", "gofmt", "none"].includes(tool as string)) {
          issues.push({ path: [...path, language], message: "unknown formatter" });
        } else if (tool === "nixfmt" && language !== "nix") {
          issues.push({ path: [...path, language], message: "nixfmt refused" });
        }
      }
      parsed.formatter = setting;
    } else if (key === "harnesses" && at.length === 0) {
      if (!isMap(setting)) {
        issues.push({ path, message: "expected a map" });
        continue;
      }
      parsed.harnesses = Object.fromEntries(
        Object.entries(setting).map(([name, block]) => {
          if (isMap(block)) return [name, parseSettings(block, [...path, name], issues)];
          issues.push({ path: [...path, name], message: "expected a map" });
          return [name, {}];
        }),
      );
    } else {
      issues.push({ path: at, message: `unknown key ${key}` });
    }
  }
  return parsed;
}

const schema: SettingsSchema<Settings> = {
  safeParse(value) {
    const issues: Issue[] = [];
    const data = parseSettings(value as Settings, [], issues);
    return issues.length === 0 ? { success: true, data } : { success: false, error: { issues } };
  },
};

function keep(raw: Settings) {
  const warnings: string[] = [];
  const kept = keepValidSettings(raw, schema, (message) => warnings.push(message));
  return { kept, warnings };
}

describe("keepValidSettings", () => {
  test("ignores invalid settings by name and keeps the parsed values of the others", () => {
    const { kept, warnings } = keep({
      indent: 20,
      server: { port: 1 },
      formatter: 42,
      misspelled: true,
    });
    expect(kept).toEqual({ indent: 8, server: { args: [], port: 1 } });
    expect(warnings).toEqual([
      "Ignored the setting formatter (formatter: expected a map). The rest of the config file still applies.",
      "Ignored the setting misspelled (unknown key misspelled). The rest of the config file still applies.",
    ]);
  });

  test("leaves out a key that the schema parses to undefined, without a warning", () => {
    const { kept, warnings } = keep({ retired: 1, indent: 2 });
    expect(Object.keys(kept)).toEqual(["indent"]);
    expect(warnings).toEqual([]);
  });

  test("names issues whose path holds a symbol", () => {
    const failing: SettingsSchema<Settings> = {
      safeParse: () => ({
        success: false,
        error: { issues: [{ path: ["indent", Symbol("note")], message: "unexpected" }] },
      }),
    };
    const warnings: string[] = [];
    expect(keepValidSettings({ indent: 2 }, failing, (text) => warnings.push(text))).toEqual({});
    expect(warnings[0]).toContain("indent.Symbol(note): unexpected");
  });
});

describe("keepValidSettings with nixfmt for another language", () => {
  test("drops and names only the refused pairs", () => {
    const { kept, warnings } = keep({
      formatter: { rust: "nixfmt", nix: "nixfmt", go: "gofmt", Nix: "nixfmt" },
    });
    expect(kept).toEqual({ formatter: { nix: "nixfmt", go: "gofmt" } });
    expect(warnings).toEqual([
      'Ignored formatter.rust = "nixfmt": nixfmt only formats Nix files. The rest of the config file still applies.',
      'Ignored formatter.Nix = "nixfmt": nixfmt only formats Nix files. The rest of the config file still applies.',
    ]);
  });

  test("leaves the key unset when no pair is left, but keeps a map written empty", () => {
    expect(keep({ formatter: { rust: "nixfmt" } }).kept).toEqual({});
    expect(keep({ formatter: {} }).kept).toEqual({ formatter: {} });
  });

  test("ignores the whole map when another value in it is wrong", () => {
    const { kept, warnings } = keep({ formatter: { rust: "nixfmt", go: "bogus", nix: "nixfmt" } });
    expect(kept).toEqual({});
    expect(warnings).toHaveLength(1);
    expect(warnings[0]).toStartWith("Ignored the setting formatter (");
    expect(warnings[0]).toContain("formatter.go: unknown formatter");
  });
});

describe("keepValidSettings with harness blocks", () => {
  test("judges each block alone", () => {
    const { kept, warnings } = keep({
      harnesses: {
        good: { indent: 20 },
        repaired: { formatter: { rust: "nixfmt", go: "gofmt" }, indent: 2 },
        emptied: { formatter: { rust: "nixfmt" }, indent: 3 },
        mixed: { formatter: { rust: "nixfmt" }, indent: "wide" },
        text: "none",
      },
    });
    expect(kept).toEqual({
      harnesses: {
        good: { indent: 8 },
        repaired: { formatter: { go: "gofmt" }, indent: 2 },
        emptied: { indent: 3 },
      },
    });
    expect(warnings).toEqual([
      'Ignored harnesses.repaired.formatter.rust = "nixfmt": nixfmt only formats Nix files. The rest of the config file still applies.',
      'Ignored harnesses.emptied.formatter.rust = "nixfmt": nixfmt only formats Nix files. The rest of the config file still applies.',
      "Ignored the setting harnesses.mixed (harnesses.mixed.formatter.rust: nixfmt refused; harnesses.mixed.indent: expected a number). The rest of the config file still applies.",
      "Ignored the setting harnesses.text (harnesses.text: expected a map). The rest of the config file still applies.",
    ]);
  });

  test("leaves harnesses unset when no block is valid or it is no map at all", () => {
    expect(keep({ harnesses: { mixed: { indent: "wide" } }, indent: 2 }).kept).toEqual({
      indent: 2,
    });
    const { kept, warnings } = keep({ harnesses: [], indent: 2 });
    expect(kept).toEqual({ indent: 2 });
    expect(warnings[0]).toStartWith("Ignored the setting harnesses (harnesses: expected a map)");
  });
});
