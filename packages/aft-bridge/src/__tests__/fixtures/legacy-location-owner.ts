import type { AftTransportPool } from "../../transport.js";
import { createAftTransportPool } from "../../transport-factory.js";

const KEY = Symbol.for("@cortexkit/aft-bridge/location-lifecycle/v1");

interface LegacyOwner {
  pool: AftTransportPool;
  configByRoot: Map<string, Record<string, unknown>>;
  referencesByRoot: Map<string, number>;
  references: number;
}

// Model the released module's shared slot and the identity check in its
// release closure. The production pool supplies the real child lifecycle.
export async function acquireLegacyLocation(root: string, binaryPath: string) {
  const host = globalThis as typeof globalThis & {
    [KEY]?: {
      standalone: LegacyOwner | null;
      subcLeases: Set<AftTransportPool>;
      locks: Map<string, Promise<void>>;
    };
  };
  host[KEY] ??= { standalone: null, subcLeases: new Set(), locks: new Map() };
  const state = host[KEY];
  state.standalone ??= {
    pool: await createAftTransportPool({
      binaryPath,
      harness: "opencode",
      poolOptions: { idleTimeoutMs: Infinity },
      configOverrides: {},
    }),
    configByRoot: new Map(),
    referencesByRoot: new Map(),
    references: 0,
  };
  const owner = state.standalone;
  owner.references += 1;
  owner.referencesByRoot.set(root, (owner.referencesByRoot.get(root) ?? 0) + 1);
  owner.configByRoot.set(root, {});
  let released = false;
  return {
    pool: owner.pool,
    release: async () => {
      if (released || state.standalone !== owner) return;
      released = true;
      owner.references -= 1;
      const remaining = (owner.referencesByRoot.get(root) ?? 1) - 1;
      if (remaining > 0) owner.referencesByRoot.set(root, remaining);
      else {
        owner.referencesByRoot.delete(root);
        owner.configByRoot.delete(root);
      }
      if (owner.references === 0) {
        state.standalone = null;
        await owner.pool.shutdown();
      }
    },
  };
}
