/** What this module needs from a zod schema. */
export interface SettingsSchema<T> {
  safeParse(
    value: unknown,
  ):
    | { success: true; data: T }
    | { success: false; error: { issues: { path: PropertyKey[]; message: string }[] } };
}

type Settings = Record<string, unknown>;

/** Ends every warning: one refused setting never turns the others off. */
const REST_APPLIES = "The rest of the config file still applies.";

function isSettings(value: unknown): value is Settings {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * `settings` without the `"<language>": "nixfmt"` pairs that name another
 * language than Nix, and the languages of those pairs. When no other pair is
 * left, the `formatter` key goes too: an empty map means "clear the
 * formatters", which the user did not ask for.
 */
function withoutForeignNixfmt(settings: unknown): { rest: unknown; languages: string[] } {
  if (!isSettings(settings) || !isSettings(settings.formatter)) {
    return { rest: settings, languages: [] };
  }
  const { formatter, ...others } = settings;
  const isForeign = ([language, tool]: [string, unknown]) =>
    tool === "nixfmt" && language !== "nix";
  const pairs = Object.entries(formatter as Settings);
  const accepted = pairs.filter((pair) => !isForeign(pair));
  return {
    rest: accepted.length > 0 ? { ...others, formatter: Object.fromEntries(accepted) } : others,
    languages: pairs.filter(isForeign).map(([language]) => language),
  };
}

/**
 * The settings in `raw` that `schema` accepts, as the schema parsed them; the
 * others are named to `warn`.
 *
 * Each top-level key is parsed as if it stood alone in the file, and so is each
 * block under `harnesses`. A formatter map whose only mistakes are `nixfmt`
 * pairs for other languages loses those pairs instead of being ignored whole.
 * The Rust resolver reads the same file (`config_resolve.rs`) and has to keep
 * the same formatter pairs.
 */
export function keepValidSettings<T>(
  raw: Record<string, unknown>,
  schema: SettingsSchema<T>,
  warn: (message: string) => void,
): T {
  /**
   * What the schema makes of a file that holds only `section`, either at the
   * top level or as the block of `harness`. `name` is what a warning calls it.
   */
  const parseAlone = (name: string, section: unknown, harness?: string): Settings | undefined => {
    const place = (content: unknown) =>
      harness === undefined ? content : { harnesses: { [harness]: content } };
    const parsed = schema.safeParse(place(section));
    if (parsed.success) return parsed.data as Settings;

    const { rest, languages } = withoutForeignNixfmt(section);
    if (languages.length > 0) {
      const repaired = schema.safeParse(place(rest));
      if (repaired.success) {
        const formatter = harness === undefined ? name : `${name}.formatter`;
        for (const language of languages) {
          warn(
            `Ignored ${formatter}.${language} = "nixfmt": nixfmt only formats Nix files. ${REST_APPLIES}`,
          );
        }
        return repaired.data as Settings;
      }
    }

    const reasons = parsed.error.issues.map((issue) =>
      // Keys can be symbols, which only String() turns into text.
      [issue.path.map(String).join("."), issue.message].filter(Boolean).join(": "),
    );
    warn(`Ignored the setting ${name} (${reasons.join("; ")}). ${REST_APPLIES}`);
    return undefined;
  };

  const kept: Settings = {};
  for (const [key, value] of Object.entries(raw)) {
    if (key === "harnesses" && isSettings(value)) {
      const blocks = Object.entries(value).map(([name, block]) =>
        parseAlone(`harnesses.${name}`, block, name),
      );
      const accepted = blocks.filter((block) => block !== undefined);
      if (accepted.length > 0 || blocks.length === 0) {
        kept.harnesses = Object.assign({}, ...accepted.map((block) => block.harnesses));
      }
      continue;
    }
    const parsed = parseAlone(key, { [key]: value });
    if (parsed && Object.hasOwn(parsed, key) && parsed[key] !== undefined) kept[key] = parsed[key];
  }
  return kept as T;
}
