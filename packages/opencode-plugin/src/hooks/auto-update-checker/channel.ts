import { parseSemver } from "@cortexkit/aft-bridge";

/**
 * A prerelease that starts with one of these names, optionally with a number
 * attached (`beta10`), is published under the dist-tag of that name.
 */
const CHANNEL_IDENTIFIER = /^(alpha|beta|rc|canary|next)\d*$/;

/**
 * The npm dist-tag that an installed or pinned version belongs to.
 *
 * `version` is what stands after the `@` of a plugin entry, or an installed
 * version: a tag name, a version, or a range such as `^1.2.0-beta.1`, which
 * belongs to the channel of the version in it.
 */
export function extractChannel(version: string | null): string {
  // Range operators and a leading "v" say nothing about the channel. The "v" is
  // only dropped before a digit, because a tag name may start with it, too.
  const wanted = (version ?? "").trim().replace(/^[\^~<>=\s]*(?:v(?=\d))?/, "");
  if (/^[A-Za-z][\w.-]*$/.test(wanted)) return wanted;

  // Of a range with several parts, the first one counts.
  const [first = ""] = wanted.split(/\s/, 1);
  const identifier = parseSemver(first)?.pre[0] ?? "";
  return CHANNEL_IDENTIFIER.exec(identifier)?.[1] ?? "latest";
}
