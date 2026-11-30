import { expect, mock, test } from "bun:test";
import {
  type AftTransportPool,
  acquireBridge,
  releaseBridge,
  SubcRouteClosedMidCallError,
} from "@cortexkit/aft-bridge";
import { Effect } from "effect";
import { executeV2Bash } from "../tools/bash/executor.js";
import { createBashTool } from "../tools/bash.js";
import { projectV2Tool } from "../tools/definitions/v2.js";

const location = { directory: process.cwd() };

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function acquireLocation(send: (name: string) => Promise<unknown>, shutdown = async () => {}) {
  return acquireBridge(
    location.directory,
    {
      harness: "opencode",
      binaryPath: "unused-aft",
      poolOptions: {},
      configOverrides: {},
      subcConnectionFile: "unused-connection.json",
    },
    {
      createPool: async () =>
        ({
          getBridge: () => ({ send }),
          getActiveBridgeForRoot: () => null,
          shutdown,
        }) as unknown as AftTransportPool,
    },
  );
}

function startShell(
  pool: AftTransportPool,
  sessionID: string,
  hostFallback: boolean,
  getSession = () => Effect.void,
) {
  const requestPermission = mock(async () => {
    throw new Error("shell must not fall back to the host during reload");
  });
  const shell = projectV2Tool(
    "bash",
    createBashTool({
      pool,
      client: { location, session: { get: getSession } },
      config: { bash: { host_fallback: hostFallback } },
      hashlineEffective: false,
    }),
    location,
    { executeBash: executeV2Bash, requestPermission },
  );
  expect(shell.name).toBe("shell");
  const failure = Effect.runPromise(
    Effect.flip(
      shell.execute(
        { command: "printf hello", description: "Print a greeting" },
        { sessionID, messageID: "msg", id: "call", agent: "build", progress: () => Effect.void },
      ),
    ),
  );
  return { failure, requestPermission };
}

test.each([
  false,
  true,
])("V2 shell reports safe retry when reload releases its lease before dispatch (host_fallback=%s)", async (hostFallback) => {
  const lookupStarted = deferred();
  const resumeLookup = deferred();
  const send = mock(async () => ({ success: true }));
  const pool = await acquireLocation(send);
  const { failure, requestPermission } = startShell(
    pool,
    `shell-reload-unsent-${hostFallback}`,
    hostFallback,
    () =>
      Effect.promise(async () => {
        lookupStarted.resolve();
        await resumeLookup.promise;
      }),
  );

  await lookupStarted.promise;
  await releaseBridge(pool);
  resumeLookup.resolve();

  const error = await failure;
  expect(error.message).toBe(
    "AFT's plugin reloaded while this call was waiting, so the call was not sent. Nothing was started; it is safe to retry now.",
  );
  expect(send).not.toHaveBeenCalled();
  expect(requestPermission).not.toHaveBeenCalled();
});

test("V2 shell reports an unknown outcome when reload closes its in-flight route", async () => {
  const dispatched = deferred();
  const closed = deferred();
  const send = mock(async (_name: string) => {
    dispatched.resolve();
    await closed.promise;
    throw new SubcRouteClosedMidCallError("pool shutdown", undefined);
  });
  const pool = await acquireLocation(send, async () => closed.resolve());
  const { failure, requestPermission } = startShell(pool, "shell-reload-in-flight", true);

  await dispatched.promise;
  await releaseBridge(pool);

  const error = await failure;
  expect(error.message).toEndWith(
    "The plugin closed this call's route while the call was in flight, so its outcome is UNKNOWN: it may or may not have executed. Verify actual state before re-running, and never blind-retry a mutation.",
  );
  expect(error.message).not.toContain("safe to retry");
  expect(send).toHaveBeenCalledTimes(1);
  expect(send).toHaveBeenCalledWith("bash", expect.anything(), expect.anything());
  expect(requestPermission).not.toHaveBeenCalled();
});
