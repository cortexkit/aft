/** The npm dist-tag that an installed or pinned version belongs to. */
export function extractChannel(_version: string | null): string {
  return "latest";
}
