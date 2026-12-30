/** Agreed with CortexKit's new plugin; all its old plugins write into the same set. */
const STEPS_ASIDE = Symbol.for("cortexkit.steps-aside/v1");

const announced = new Map<string, number>();

function entries(): Set<string> {
  const shared = globalThis as Record<symbol, unknown>;
  const known = shared[STEPS_ASIDE];
  if (known instanceof Set) return known;
  const created = new Set<string>();
  shared[STEPS_ASIDE] = created;
  return created;
}

/**
 * Tell CortexKit's new plugin in this process that this old one does nothing.
 * The new plugin leaves all work to an old one that is still listed, so without
 * this nobody would do it. Announce only while the new plugin may work, not
 * while Setup is still moving the data.
 *
 * One OpenCode process serves several folders, and each can list another
 * version of the old plugin. There the entry names the folder as well.
 */
export function announceStepAside(packageName: string, directory?: string): () => void {
  const entry = directory === undefined ? packageName : `${packageName}\n${directory}`;
  announced.set(entry, (announced.get(entry) ?? 0) + 1);
  entries().add(entry);
  let done = false;
  return () => {
    if (done) return;
    done = true;
    // OpenCode can start a folder's plugins again before it stops the old ones.
    const left = (announced.get(entry) ?? 1) - 1;
    if (left > 0) {
      announced.set(entry, left);
      return;
    }
    announced.delete(entry);
    entries().delete(entry);
  };
}

/** Take the entry back in a process that loads the plugin again without a clean-up. */
export function clearStepAside(packageName: string): void {
  announced.delete(packageName);
  entries().delete(packageName);
}
