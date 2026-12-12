export function parseSemver(version: string): { core: string[]; pre: string[] } | null {
  const match =
    /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/.exec(
      version,
    );
  const pre = match?.[4]?.split(".") ?? [];
  if (!match || pre.some((id) => /^\d+$/.test(id) && id.length > 1 && id[0] === "0")) return null;
  return { core: match.slice(1, 4), pre };
}

export function compareSemver(a: string, b: string): number {
  // Compare numeric identifiers as strings so even large valid identifiers
  // retain their order without Number rounding or overflow.
  const numeric = (a: string, b: string): number =>
    a.length !== b.length ? a.length - b.length : a === b ? 0 : a < b ? -1 : 1;
  const left = parseSemver(a);
  if (!left) throw new Error(`Invalid semantic version: ${a}`);
  const right = parseSemver(b);
  if (!right) throw new Error(`Invalid semantic version: ${b}`);
  for (let i = 0; i < 3; i++) {
    const diff = numeric(left.core[i], right.core[i]);
    if (diff !== 0) return diff;
  }
  if (left.pre.length === 0 || right.pre.length === 0) {
    return left.pre.length === right.pre.length ? 0 : left.pre.length === 0 ? 1 : -1;
  }
  for (let i = 0; i < Math.max(left.pre.length, right.pre.length); i++) {
    const ai = left.pre[i];
    const bi = right.pre[i];
    if (ai === undefined) return -1;
    if (bi === undefined) return 1;
    const aNum = /^\d+$/.test(ai);
    const bNum = /^\d+$/.test(bi);
    const diff =
      aNum && bNum
        ? numeric(ai, bi)
        : aNum !== bNum
          ? aNum
            ? -1
            : 1
          : ai === bi
            ? 0
            : ai < bi
              ? -1
              : 1;
    if (diff !== 0) return diff;
  }
  return 0;
}
