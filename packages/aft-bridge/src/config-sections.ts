/** What this module needs from a zod schema. */
export interface SettingsSchema<T> {
  safeParse(
    value: unknown,
  ):
    | { success: true; data: T }
    | { success: false; error: { issues: { path: PropertyKey[]; message: string }[] } };
}

/** The settings in `raw` that `schema` accepts; the others are named to `warn`. */
export function keepValidSettings<T>(
  _raw: Record<string, unknown>,
  _schema: SettingsSchema<T>,
  _warn: (message: string) => void,
): T {
  return {} as T;
}
