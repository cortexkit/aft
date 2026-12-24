import { describe, expect, mock, test } from "bun:test";
import { callToolCall, settlePermissionDenial } from "../tools/_shared.js";
import { withOutsidePermissions } from "../tools/outside-permissions.js";
import type { PluginContext } from "../types.js";

const ask = (id: string) => ({
  success: false,
  code: "permission_required",
  asks: [
    {
      kind: "external_directory",
      grant_id: `outside:${id}`,
      patterns: ["/outside/*"],
      always: ["/outside/*"],
    },
  ],
});

describe("engine outside-access asks", () => {
  test("continuation cache never forwards write approval to a different tool", async () => {
    const calls: Array<{ name: string; args: Record<string, unknown> }> = [];
    const prompt = mock(async (_ask: unknown) => {});
    const runtime = { directory: process.cwd(), ask: prompt, callID: "one-host-id" };
    const bridge = {
      toolCall: async (
        _session: unknown,
        name: string,
        args: Record<string, unknown>,
        options: { preview?: boolean },
      ) => {
        calls.push({ name, args: structuredClone(args) });
        const grants = args.permissions_granted as string[] | undefined;
        if (options?.preview)
          return grants?.includes("outside:write")
            ? {
                success: true,
                text: "preview",
                permissions_continuation: ["outside:write-renewed"],
              }
            : ask("write");
        return grants?.includes("outside:delete")
          ? { success: true, text: "deleted" }
          : ask("delete");
      },
    };
    const ctx = {
      pool: { getBridge: () => bridge },
      client: {},
      config: {},
    } as unknown as PluginContext;
    await callToolCall(
      ctx,
      runtime,
      "write",
      { path: "/outside/a", content: "x" },
      { preview: true },
    );
    await callToolCall(ctx, runtime, "delete", { files: ["/outside/a"] });
    expect(calls.find((call) => call.name === "delete")?.args).not.toHaveProperty(
      "permissions_granted",
    );
    expect(prompt).toHaveBeenCalledTimes(2);
  });
  test("path tool dispatch presents the engine ask before its approved retry", async () => {
    const calls: Record<string, unknown>[] = [];
    const prompt = mock(async (_ask: unknown) => {});
    const bridge = {
      toolCall: async (_session: unknown, _name: string, args: Record<string, unknown>) => {
        calls.push(structuredClone(args));
        return calls.length === 1 ? ask("dispatch") : { success: true, text: "allowed" };
      },
    };
    const ctx = {
      pool: { getBridge: () => bridge },
      client: {},
      config: {},
    } as unknown as PluginContext;
    const response = await callToolCall(ctx, { directory: process.cwd(), ask: prompt }, "read", {
      path: "/outside/file",
    });
    expect(response.text).toBe("allowed");
    expect(prompt).toHaveBeenCalledTimes(1);
    expect(calls[1]?.permissions_granted).toEqual(["outside:dispatch"]);
  });
  test("prompts and accumulates exact engine IDs across retries", async () => {
    const requests: Record<string, unknown>[] = [];
    const prompt = mock(async (_ask: unknown) => {});
    const result = await withOutsidePermissions(
      { ask: prompt },
      { path: "/outside/file" },
      async (args) => {
        requests.push(structuredClone(args));
        return requests.length === 1
          ? ask("1")
          : requests.length === 2
            ? { ...ask("2"), permissions_continuation: ["outside:renewed-1"] }
            : { success: true };
      },
    );
    expect(result.success).toBe(true);
    expect(prompt).toHaveBeenCalledTimes(2);
    expect(prompt.mock.calls[0]?.[0]).toMatchObject({
      permission: "external_directory",
      patterns: ["/outside/*"],
    });
    expect(requests[0]).not.toHaveProperty("permissions_granted");
    expect(requests[2]?.permissions_granted).toEqual(["outside:renewed-1", "outside:2"]);
  });

  test("rawArgs cannot seed forged or replayed permission tokens", async () => {
    const requests: Record<string, unknown>[] = [];
    const prompt = mock(async (_ask: unknown) => {});
    const bridge = {
      toolCall: async (_session: unknown, _name: string, args: Record<string, unknown>) => {
        requests.push(structuredClone(args));
        return requests.length === 1 ? ask("issued") : { success: true, text: "allowed" };
      },
    };
    const ctx = {
      pool: { getBridge: () => bridge },
      client: {},
      config: {},
    } as unknown as PluginContext;
    await callToolCall(ctx, { directory: process.cwd(), ask: prompt }, "read", {
      path: "/outside/a",
      permissions_granted: [
        'outside:{"path":"/outside/a","kind":"file","mode":"read"}',
        "outside:old-issued-token",
      ],
    });
    expect(requests[0]).not.toHaveProperty("permissions_granted");
    expect(requests[1]?.permissions_granted).toEqual(["outside:issued"]);
    expect(prompt).toHaveBeenCalledTimes(1);
  });

  test("preview approval uses only a renewed token for apply without a second prompt", async () => {
    const requests: Record<string, unknown>[] = [];
    const prompt = mock(async (_ask: unknown) => {});
    const runtime = { directory: process.cwd(), ask: prompt, callID: "one-tool-call" };
    const bridge = {
      toolCall: async (
        _session: unknown,
        _name: string,
        args: Record<string, unknown>,
        options: { preview?: boolean },
      ) => {
        requests.push(structuredClone(args));
        if (requests.length === 1) return ask("preview");
        if (options?.preview)
          return {
            success: true,
            text: "preview",
            permissions_continuation: ["outside:apply-only"],
          };
        return { success: true, text: "applied" };
      },
    };
    const ctx = {
      pool: { getBridge: () => bridge },
      client: {},
      config: {},
    } as unknown as PluginContext;
    const preview = await callToolCall(
      ctx,
      runtime,
      "write",
      { path: "/outside/a", content: "approved" },
      { preview: true },
    );
    expect(preview).not.toHaveProperty("permissions_continuation");
    await callToolCall(ctx, runtime, "write", { path: "/outside/a", content: "approved" });
    expect(requests[2]?.permissions_granted).toEqual(["outside:apply-only"]);
    expect(prompt).toHaveBeenCalledTimes(1);
  });

  test("OpenCode 1 preview and apply share one approval without a call ID", async () => {
    // OpenCode 1's tool context has a session and message but no call ID, and
    // the preview and its apply send different arguments.
    const runtime = { sessionID: "s", messageID: "m", ask: mock(async (_ask: unknown) => {}) };
    const requests: Record<string, unknown>[] = [];
    const send = async (args: Record<string, unknown>) => {
      requests.push(structuredClone(args));
      if (requests.length === 1) return ask("preview");
      if (requests.length === 2)
        return { success: true, permissions_continuation: ["outside:apply"] };
      return { success: true };
    };
    await withOutsidePermissions(runtime, { file: "/outside/a" }, send, true, "undo_preview");
    await withOutsidePermissions(
      runtime,
      { op: "undo", path: "/outside/a" },
      send,
      false,
      "safety",
    );
    expect(runtime.ask).toHaveBeenCalledTimes(1);
    expect(requests).toHaveLength(3);
    expect(requests[2]?.permissions_granted).toEqual(["outside:apply"]);
  });

  test("a rejected prompt never retries", async () => {
    const send = mock(async () => ask("denied"));
    await expect(
      withOutsidePermissions(
        {
          ask: async () => {
            throw new Error("user rejected");
          },
        },
        {},
        send,
      ),
    ).rejects.toThrow("user rejected");
    expect(send).toHaveBeenCalledTimes(1);
  });

  test("missing UI fails closed and command asks stay in the bash loop", async () => {
    await expect(withOutsidePermissions({}, {}, async () => ask("no-ui"))).rejects.toThrow(
      "permission-capable",
    );
    const commandAsk = {
      success: false,
      code: "permission_required",
      asks: [{ kind: "bash", patterns: ["echo *"] }],
    };
    expect(await withOutsidePermissions({}, {}, async () => commandAsk)).toBe(commandAsk);
  });

  test("OpenCode 1 cancellation while the prompt is pending never sends the approved write", async () => {
    // OpenCode 1 cancels a call through its own ToolContext.abort; there is
    // no Effect signal.
    const call = new AbortController();
    const send = mock(async (_args: Record<string, unknown>) => ask("write"));
    await expect(
      withOutsidePermissions(
        {
          abort: call.signal,
          ask: async () => {
            call.abort();
          },
        },
        { path: "/outside/file", content: "late" },
        send,
        false,
        "write",
      ),
    ).rejects.toThrow(/abort/i);
    expect(send).toHaveBeenCalledTimes(1);
    expect(send.mock.calls[0]?.[0]).not.toHaveProperty("permissions_granted");
  });

  test("cancellation during approval never sends the approved retry", async () => {
    const abort = new AbortController();
    const send = mock(async () => ask("cancelled"));
    await expect(
      withOutsidePermissions(
        {
          effectAbort: abort.signal,
          ask: async () => {
            abort.abort();
          },
        },
        {},
        send,
      ),
    ).rejects.toThrow();
    expect(send).toHaveBeenCalledTimes(1);
  });
});

/**
 * A scripted engine for a batch touching `count` distinct outside files: like
 * the real engine it reports only the first refused file per attempt, and
 * renews the approvals it was sent.
 */
function batchEngine(count: number, refuseAgain = false) {
  const sends: Array<Record<string, unknown>> = [];
  const send = async (args: Record<string, unknown>) => {
    sends.push(structuredClone(args));
    const granted = (args.permissions_granted as string[] | undefined) ?? [];
    for (let file = 0; file < count; file++) {
      const id = `outside:file-${file}`;
      if (refuseAgain || !granted.includes(id))
        return {
          success: false,
          code: "permission_required",
          permissions_continuation: granted,
          asks: [
            {
              kind: "external_directory",
              grant_id: id,
              path: `/outside/file-${file}`,
              operation: "write",
              patterns: ["/outside/*"],
              always: ["/outside/*"],
            },
          ],
        } as Record<string, unknown>;
    }
    return { success: true, text: `wrote ${count} files` } as Record<string, unknown>;
  };
  return { send, sends };
}

describe("outside-access batches", () => {
  for (const hostVersion of [1, 2] as const) {
    test(`OpenCode ${hostVersion}: a 32-file outside batch with every ask approved completes`, async () => {
      const engine = batchEngine(32);
      const prompt = mock(async (_ask: unknown) => {});
      const result = await withOutsidePermissions(
        { ask: prompt, ...(hostVersion === 2 ? { hostVersion } : {}) },
        { files: ["/outside/..."] },
        engine.send,
        false,
        "write",
      );
      expect(result.success).toBe(true);
      expect(prompt).toHaveBeenCalledTimes(32);
      expect(engine.sends).toHaveLength(33);
    });

    test(`OpenCode ${hostVersion}: a batch stops at the first denied path`, async () => {
      const engine = batchEngine(32);
      const denial = new Error("user rejected");
      let prompts = 0;
      await expect(
        withOutsidePermissions(
          {
            ask: async () => {
              prompts++;
              if (prompts === 6) throw denial;
            },
            ...(hostVersion === 2 ? { hostVersion } : {}),
          },
          { files: ["/outside/..."] },
          engine.send,
          false,
          "write",
        ),
      ).rejects.toThrow(hostVersion === 2 ? "user rejected" : /denied|rejected/i);
      expect(prompts).toBe(6);
      expect(engine.sends).toHaveLength(6);
    });
  }

  test("an approved path refused again stops with a typed error instead of asking forever", async () => {
    const engine = batchEngine(1, true);
    const prompt = mock(async (_ask: unknown) => {});
    await expect(
      withOutsidePermissions({ ask: prompt }, {}, engine.send, false, "write"),
    ).rejects.toMatchObject({ code: "outside_permission_stalled" });
    expect(prompt).toHaveBeenCalledTimes(1);
    expect(engine.sends).toHaveLength(2);
  });
});

/**
 * A scripted engine that invalidates the first approvals for one outside path.
 * Each invalidated retry gets the supplied reason (expiry by default).
 */
function invalidatingEngine(invalidations: number, reason: string | null = "approval_expired") {
  const sends: Array<Record<string, unknown>> = [];
  let issued = 0;
  const send = async (args: Record<string, unknown>) => {
    sends.push(structuredClone(args));
    const granted = (args.permissions_granted as string[] | undefined) ?? [];
    const latest = `outside:late-${issued}`;
    if (granted.includes(latest) && issued >= invalidations)
      return { success: true, text: "written" } as Record<string, unknown>;
    const presented = granted.includes(latest);
    if (presented) issued++;
    return {
      success: false,
      code: "permission_required",
      asks: [
        {
          kind: "external_directory",
          grant_id: `outside:late-${issued}`,
          path: "/outside/late",
          operation: "write",
          patterns: ["/outside/*"],
          always: ["/outside/*"],
          ...(presented && reason ? { reason } : {}),
        },
      ],
    } as Record<string, unknown>;
  };
  return { send, sends };
}

describe("outside-access approvals invalidated before retry", () => {
  for (const hostVersion of [1, 2] as const) {
    const runtime = (prompt: (ask: unknown) => Promise<void>) => ({
      ask: prompt,
      ...(hostVersion === 2 ? { hostVersion } : {}),
    });

    test(`OpenCode ${hostVersion}: an approval that arrives after its token expired is asked once more`, async () => {
      const engine = invalidatingEngine(1);
      const prompt = mock(async (_ask: unknown) => {});
      const result = await withOutsidePermissions(runtime(prompt), {}, engine.send, false, "write");
      expect(result.success).toBe(true);
      expect(prompt).toHaveBeenCalledTimes(2);
      expect(engine.sends).toHaveLength(3);
    });

    test(`OpenCode ${hostVersion}: an approval refused again without expiry still stalls`, async () => {
      const engine = invalidatingEngine(1, null);
      const prompt = mock(async (_ask: unknown) => {});
      await expect(
        withOutsidePermissions(runtime(prompt), {}, engine.send, false, "write"),
      ).rejects.toMatchObject({ code: "outside_permission_stalled" });
      expect(prompt).toHaveBeenCalledTimes(1);
    });

    test(`OpenCode ${hostVersion}: route replacement asks for a fresh approval`, async () => {
      const engine = invalidatingEngine(1, "approval_route_replaced");
      const prompt = mock(async (_ask: unknown) => {});
      const result = await withOutsidePermissions(runtime(prompt), {}, engine.send, false, "grep");
      expect(result.success).toBe(true);
      expect(prompt).toHaveBeenCalledTimes(2);
      expect(engine.sends).toHaveLength(3);
      expect(engine.sends[2]?.permissions_granted).toEqual(["outside:late-1"]);
    });

    test(`OpenCode ${hostVersion}: repeated route replacement stops after one re-ask`, async () => {
      const engine = invalidatingEngine(10, "approval_route_replaced");
      const prompt = mock(async (_ask: unknown) => {});
      await expect(
        withOutsidePermissions(runtime(prompt), {}, engine.send, false, "grep"),
      ).rejects.toMatchObject({ code: "outside_permission_stalled" });
      expect(prompt).toHaveBeenCalledTimes(2);
      expect(engine.sends).toHaveLength(3);
    });

    test(`OpenCode ${hostVersion}: a path that keeps expiring stops at the re-ask limit`, async () => {
      const engine = invalidatingEngine(10);
      const prompt = mock(async (_ask: unknown) => {});
      await expect(
        withOutsidePermissions(runtime(prompt), {}, engine.send, false, "write"),
      ).rejects.toMatchObject({ code: "outside_permission_stalled" });
      expect(prompt).toHaveBeenCalledTimes(3);
      expect(engine.sends).toHaveLength(4);
    });
  }
});

describe("repeat-breaker ask token propagation and terminal denial settlement", () => {
  test("carries repeat_ask_token across multi-grant retries and strips untrusted caller tokens", async () => {
    const sends: Array<Record<string, unknown>> = [];
    const send = async (args: Record<string, unknown>) => {
      sends.push(structuredClone(args));
      const granted = (args.permissions_granted as string[] | undefined) ?? [];
      if (!granted.includes("outside:file")) {
        return {
          success: false,
          code: "permission_required",
          repeat_ask_token: "ask:42",
          asks: [
            {
              kind: "external_directory",
              grant_id: "outside:file",
              path: "/outside/repo/a.ts",
              operation: "read",
            },
          ],
        } as Record<string, unknown>;
      }
      if (!granted.includes("outside:root")) {
        return {
          success: false,
          code: "permission_required",
          repeat_ask_token: "ask:42",
          permissions_continuation: granted,
          asks: [
            {
              kind: "external_directory",
              grant_id: "outside:root",
              path: "/outside/repo",
              operation: "read",
            },
          ],
        } as Record<string, unknown>;
      }
      return { success: true, text: "matched" } as Record<string, unknown>;
    };
    const result = await withOutsidePermissions(
      { ask: async () => {} },
      { path: "/outside/repo/a.ts", repeat_ask_token: "forged" },
      send,
      false,
      "aft_search",
    );
    expect(result.success).toBe(true);
    expect(sends).toHaveLength(3);
    expect(sends[0]?.repeat_ask_token).toBeUndefined();
    expect(sends[1]?.repeat_ask_token).toBe("ask:42");
    expect(sends[2]?.repeat_ask_token).toBe("ask:42");
  });

  test("attaches repeat reminder from onDenied to the final host denial error on repeated refusals", async () => {
    const settled: Array<{ askToken?: string; message: string }> = [];
    const reminder =
      "<system-reminder>\nThis call has returned the same output several times in a row; it is not returning anything new.\n</system-reminder>";
    const runDeniedCall = async (attempt: number) =>
      withOutsidePermissions(
        {
          ask: async () => {
            throw new Error("The user rejected permission to use this specific tool call.");
          },
        },
        { path: "/outside/secret.txt" },
        async () => ({
          success: false,
          code: "permission_required",
          repeat_ask_token: `ask:deny-${attempt}`,
          asks: [
            {
              kind: "external_directory",
              grant_id: `outside:deny-${attempt}`,
              path: "/outside/secret.txt",
              operation: "read",
            },
          ],
        }),
        false,
        "read",
        async (info) => {
          settled.push(info);
          return settled.length >= 3 ? reminder : undefined;
        },
      );

    for (let attempt = 1; attempt <= 2; attempt++) {
      const error = await runDeniedCall(attempt).catch((e) => e as Error);
      expect(error.message).toContain("rejected permission");
      expect(error.message).not.toContain("<system-reminder>");
    }
    const thirdError = await runDeniedCall(3).catch((e) => e as Error);
    expect(thirdError.message).toContain("rejected permission");
    expect(thirdError.message).toContain(
      "This call has returned the same output several times in a row",
    );
    expect(settled.map((s) => s.askToken)).toEqual(["ask:deny-1", "ask:deny-2", "ask:deny-3"]);
  });

  test("OpenCode 2 puts reminder into the inner error text shown to the model and leaves PermissionStepAbort untouched", async () => {
    class BlockedError extends Error {
      readonly _tag = "Permission.BlockedError";
      readonly rules: unknown;
      readonly permission: unknown;
      readonly resources: unknown;
      readonly reason?: string;
      constructor(props: {
        rules?: unknown;
        permission?: unknown;
        resources?: unknown;
        reason?: string;
      }) {
        super(props.reason ?? "blocked");
        this.rules = props.rules;
        this.permission = props.permission;
        this.resources = props.resources;
        this.reason = props.reason;
      }
    }
    class CorrectedError extends Error {
      readonly _tag = "Permission.CorrectedError";
      readonly feedback: string;
      constructor(props: { feedback: string }) {
        super(props.feedback);
        this.feedback = props.feedback;
      }
    }
    class ToolError extends Error {
      readonly _tag = "Tool.Error";
      readonly error: Error;
      readonly metadata?: unknown;
      constructor(props: { message: string; error: Error; metadata?: unknown }) {
        super(props.message);
        this.error = props.error;
        this.metadata = props.metadata;
      }
    }

    const reminder =
      "<system-reminder>\nThis call has returned the same output several times in a row.\n</system-reminder>";
    const askResponse = {
      success: false,
      code: "permission_required",
      repeat_ask_token: "ask:oc2",
      asks: [
        {
          kind: "external_directory",
          grant_id: "outside:oc2",
          path: "/outside/secret.txt",
          operation: "read",
        },
      ],
    };

    // 1) BlockedError: reminder goes into rebuilt inner error's message/reason.
    const blockedThrown = await withOutsidePermissions(
      {
        hostVersion: 2,
        ask: async () => {
          const inner = new BlockedError({
            rules: [],
            permission: "external_directory",
            resources: ["/outside/secret.txt"],
            reason: "denied by rule",
          });
          throw new ToolError({ message: "outer", error: inner, metadata: { keep: true } });
        },
      },
      { path: "/outside/secret.txt" },
      async () => askResponse,
      false,
      "read",
      async () => reminder,
    ).catch((e) => e as ToolError);
    expect(blockedThrown).toBeInstanceOf(ToolError);
    expect(blockedThrown._tag).toBe("Tool.Error");
    expect(blockedThrown.error).toBeInstanceOf(BlockedError);
    expect(blockedThrown.error.message).toContain("denied by rule");
    expect(blockedThrown.error.message).toContain("<system-reminder>");
    expect(blockedThrown.metadata).toEqual({ keep: true });

    // 2) CorrectedError: reminder goes into rebuilt inner feedback.
    const correctedThrown = await withOutsidePermissions(
      {
        hostVersion: 2,
        ask: async () => {
          const inner = new CorrectedError({ feedback: "use project files instead" });
          throw new ToolError({ message: "outer", error: inner });
        },
      },
      { path: "/outside/secret.txt" },
      async () => askResponse,
      false,
      "read",
      async () => reminder,
    ).catch((e) => e as ToolError);
    expect(correctedThrown).toBeInstanceOf(ToolError);
    expect(correctedThrown.error).toBeInstanceOf(CorrectedError);
    expect((correctedThrown.error as CorrectedError).feedback).toContain(
      "use project files instead",
    );
    expect((correctedThrown.error as CorrectedError).feedback).toContain("<system-reminder>");

    // 3) PermissionStepAbort (reject without feedback): settled, but the exact
    //    PermissionStepAbort object is preserved untouched.
    const stepAbort = new Error("OpenCode ended the current step");
    stepAbort.name = "PermissionStepAbort";
    const settledTokens: Array<string | undefined> = [];
    const abortThrown = await withOutsidePermissions(
      {
        hostVersion: 2,
        ask: async () => {
          throw stepAbort;
        },
      },
      { path: "/outside/secret.txt" },
      async () => askResponse,
      false,
      "read",
      async (info) => {
        settledTokens.push(info.askToken);
        return reminder;
      },
    ).catch((e) => e);
    expect(abortThrown).toBe(stepAbort);
    expect(settledTokens).toEqual(["ask:oc2"]);
  });

  test("denial on a second prompt after approving the first settles the active ask token", async () => {
    const settled: Array<{ askToken?: string; message: string }> = [];
    const reminder = "<system-reminder>\nRepeated denial reminder\n</system-reminder>";
    let promptRound = 0;
    const error = await withOutsidePermissions(
      {
        ask: async () => {
          promptRound++;
          if (promptRound === 2) {
            throw new Error("The user rejected permission to use this specific tool call.");
          }
        },
      },
      { path: "/outside/repo/a.ts" },
      async (args) => {
        const granted = (args.permissions_granted as string[] | undefined) ?? [];
        if (!granted.includes("outside:file")) {
          return {
            success: false,
            code: "permission_required",
            repeat_ask_token: "ask:two-stage",
            asks: [
              {
                kind: "external_directory",
                grant_id: "outside:file",
                path: "/outside/repo/a.ts",
                operation: "read",
              },
            ],
          };
        }
        return {
          success: false,
          code: "permission_required",
          repeat_ask_token: "ask:two-stage-r2",
          permissions_continuation: granted,
          asks: [
            {
              kind: "external_directory",
              grant_id: "outside:root",
              path: "/outside/repo",
              operation: "read",
            },
          ],
        };
      },
      false,
      "aft_search",
      async (info) => {
        settled.push(info);
        return reminder;
      },
    ).catch((e) => e as Error);
    expect(promptRound).toBe(2);
    expect(settled).toHaveLength(1);
    expect(settled[0]?.askToken).toBe("ask:two-stage-r2");
    expect(error.message).toContain("Repeated denial reminder");
  });

  test("real plugin settlePermissionDenial still records a real refusal when caller abort signal is already aborted, while plain cancellation skips settlement", async () => {
    const sentPayloads: Array<{ command: string; payload: Record<string, unknown> }> = [];
    const fakeCtx = {
      projectRoot: "/tmp/project",
      pool: {
        getBridge: () => ({
          send: async (command: string, payload: Record<string, unknown>) => {
            sentPayloads.push({ command, payload });
            return {
              success: true,
              reminder: "<system-reminder>\nSettled even after caller abort\n</system-reminder>",
            };
          },
        }),
      },
    } as unknown as PluginContext;

    const aborted = new AbortController();
    const askResponse = {
      success: false,
      code: "permission_required",
      repeat_ask_token: "ask:race-oc2",
      asks: [
        {
          kind: "external_directory",
          grant_id: "outside:race",
          path: "/outside/secret.txt",
          operation: "read",
        },
      ],
    };

    // 1) Real refusal (PermissionStepAbort with interrupted=false) racing with
    //    caller abort: must call `repeat_permission_denied` through the real
    //    `settlePermissionDenial` helper and still rethrow PermissionStepAbort untouched.
    const stepAbort = Object.assign(new Error("OpenCode ended the current step"), {
      name: "PermissionStepAbort",
      original: new Error("RejectedError"),
      interrupted: false,
    });
    const runtime = {
      hostVersion: 2 as const,
      directory: process.cwd(),
      sessionID: "oc2-race-sess",
      effectAbort: aborted.signal,
      ask: async () => {
        aborted.abort();
        throw stepAbort;
      },
    };
    const thrown = await withOutsidePermissions(
      runtime,
      { path: "/outside/secret.txt" },
      async () => askResponse,
      false,
      "read",
      (info) => settlePermissionDenial(fakeCtx, runtime, "read", {}, info, false),
    ).catch((e) => e);
    expect(thrown).toBe(stepAbort);
    expect(sentPayloads).toHaveLength(1);
    expect(sentPayloads[0]?.command).toBe("repeat_permission_denied");
    expect(sentPayloads[0]?.payload.ask_token).toBe("ask:race-oc2");
    expect(sentPayloads[0]?.payload.session_id).toBe("oc2-race-sess");

    // 2) Plain cancellation (interrupted=true on PermissionStepAbort) must NOT
    //    invoke `repeat_permission_denied`.
    const cancelAbort = new AbortController();
    const interruptedAbort = Object.assign(new Error("OpenCode ended the current step"), {
      name: "PermissionStepAbort",
      original: { _tag: "Interrupt" },
      interrupted: true,
    });
    const cancelRuntime = {
      hostVersion: 2 as const,
      directory: process.cwd(),
      sessionID: "oc2-cancel-sess",
      effectAbort: cancelAbort.signal,
      ask: async () => {
        cancelAbort.abort();
        throw interruptedAbort;
      },
    };
    const thrownCancel = await withOutsidePermissions(
      cancelRuntime,
      { path: "/outside/secret.txt" },
      async () => askResponse,
      false,
      "read",
      (info) => settlePermissionDenial(fakeCtx, cancelRuntime, "read", {}, info, false),
    ).catch((e) => e);
    expect(thrownCancel).toBe(interruptedAbort);
    expect(sentPayloads).toHaveLength(1);
  });
});
