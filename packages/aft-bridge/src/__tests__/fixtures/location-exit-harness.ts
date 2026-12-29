import { acquireBridge } from "../../location-lifecycle.js";
import { acquireLegacyLocation } from "./legacy-location-owner.js";

const [, , root, legacyPath, oldPath, newPath] = process.argv;
if (!root || !legacyPath || !oldPath || !newPath) throw new Error("missing fixture paths");

const { pool: legacy } = await acquireLegacyLocation(root, legacyPath);
const options = {
  harness: "opencode",
  poolOptions: { idleTimeoutMs: Infinity },
  configOverrides: {},
};
const old = await acquireBridge(root, { ...options, binaryPath: oldPath });
const current = await acquireBridge(root, { ...options, binaryPath: newPath });
const ready = await Promise.all(
  [legacy, old, current].map((pool) => pool.getBridge(root).send("ping")),
);
console.log(JSON.stringify(ready.map((reply) => reply.binary)));
// Leave all three leases live. The child processes see EOF when the host exits.
