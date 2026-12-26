/// <reference path="../bun-test.d.ts" />
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { acquireBridge, captureEditRegistration, releaseBridge } from "../location-lifecycle.js";
import { BridgePool } from "../pool.js";
import type { AftTransportPool, EditRegistration } from "../transport.js";
import type { AftTransportFactoryOptions } from "../transport-factory.js";
import { cachedExecutable } from "./test-utils/cached-executable.js";

interface SessionView {
  tagsOnRead: boolean;
  hashlineEdit: boolean;
}

interface ProgramModel {
  feed(request: Record<string, unknown>): void;
  view(root: string, sessionId: string): SessionView;
}

function sessionKey(root: string, request: Record<string, unknown>): string {
  const session = typeof request.session_id === "string" ? request.session_id : "default";
  return `${root}\n${session}`;
}

/**
 * AFT 0.75.0's `tool_call.rs`: reads `edit_slot_survives` from the call (never
 * `edit_registration`), and `ensure_hashline_registration` binds the session
 * from that boolean when present. `view` applies `effective = configured_enabled
 * && edit_slot_survives && read_slot_survives`, with `configured_enabled` and
 * `read_slot_survives` true because the host registered both hashline tools.
 */
function create0750Program(): ProgramModel {
  const bindings = new Map<string, boolean>();
  return {
    feed(request) {
      if (request.command !== "tool_call") return;
      const raw = request.edit_slot_survives;
      if (raw !== undefined && typeof raw !== "boolean") {
        throw new Error("tool_call: edit_slot_survives must be a boolean");
      }
      const key = sessionKey(String(request.__root ?? ""), request);
      if (typeof raw === "boolean") bindings.set(key, raw);
    },
    view(root, sessionId) {
      const effective = bindings.get(`${root}\n${sessionId}`) ?? false;
      return { tagsOnRead: effective, hashlineEdit: effective };
    },
  };
}

/**
 * This branch's `tool_call.rs` with `edit_registration.rs` and
 * `register_for_lease`: a valid `edit_registration` binds the session to its
 * format and ignores `edit_slot_survives`; without a registration the legacy
 * boolean applies. Two live leases may not hold one session in two formats.
 */
function createCurrentProgram(): ProgramModel {
  const bindings = new Map<string, boolean>();
  const holds = new Map<string, { format: "hashline" | "standard"; leases: Set<string> }>();
  const releasedLeases = new Set<string>();

  const parseRegistration = (value: unknown): EditRegistration => {
    if (!value || typeof value !== "object" || Array.isArray(value)) {
      throw new Error("edit_registration is not valid");
    }
    const obj = value as Record<string, unknown>;
    if (
      Object.keys(obj).some((k) => k !== "lease" && k !== "format") ||
      typeof obj.lease !== "string" ||
      obj.lease.length === 0 ||
      (obj.format !== "hashline" && obj.format !== "standard")
    ) {
      throw new Error("edit_registration is not valid");
    }
    return { lease: obj.lease, format: obj.format };
  };

  return {
    feed(request) {
      if (request.command === "release_edit_registration") {
        const lease = typeof request.lease === "string" ? request.lease : undefined;
        if (lease) {
          releasedLeases.add(lease);
          for (const [key, hold] of [...holds]) {
            hold.leases.delete(lease);
            if (hold.leases.size === 0) holds.delete(key);
          }
        }
        return;
      }
      if (request.command !== "tool_call") return;
      const rawBool = request.edit_slot_survives;
      if (rawBool !== undefined && typeof rawBool !== "boolean") {
        throw new Error("tool_call: edit_slot_survives must be a boolean");
      }
      const key = sessionKey(String(request.__root ?? ""), request);
      if (request.edit_registration !== undefined) {
        const registration = parseRegistration(request.edit_registration);
        const hold = holds.get(key);
        if (hold && hold.format !== registration.format) {
          throw new Error(`edit_registration_conflict: ${key}`);
        }
        bindings.set(key, registration.format === "hashline");
        if (!releasedLeases.has(registration.lease)) {
          holds.set(key, {
            format: registration.format,
            leases: new Set([...(hold?.leases ?? []), registration.lease]),
          });
        }
      } else if (typeof rawBool === "boolean") {
        bindings.set(key, rawBool);
      }
    },
    view(root, sessionId) {
      const effective = bindings.get(`${root}\n${sessionId}`) ?? false;
      return { tagsOnRead: effective, hashlineEdit: effective };
    },
  };
}

let workDir: string;

beforeEach(() => {
  // The pool names a project by its real path; macOS's temporary folder is a link.
  workDir = realpathSync(mkdtempSync(join(tmpdir(), "aft-edit-compat-")));
});

afterEach(() => {
  rmSync(workDir, { recursive: true, force: true });
});

describe("per-request edit format on the wire beside 0.75.0", () => {
  test("both programs give tagged reads to hashline registrations and untagged reads to standard ones", async () => {
    const logPath = join(workDir, "requests.ndjson");
    // Records each NDJSON request with its bridge's configured project_root
    // (`__root`), standing in for `ctx.config().project_root` in `tool_call.rs`.
    const script = cachedExecutable(`#!/usr/bin/env node
const { appendFileSync } = require("node:fs");
let projectRoot = "";
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (typeof req.project_root === "string") projectRoot = req.project_root;
    appendFileSync(${JSON.stringify(logPath)}, JSON.stringify({ ...req, __root: projectRoot }) + "\\n");
    process.stdout.write(JSON.stringify({ id: req.id, success: true, text: "ok", warnings: [] }) + "\\n");
  }
});
`);
    const pools: BridgePool[] = [];
    let poolCount = 0;
    const createPool = async (factory: AftTransportFactoryOptions): Promise<AftTransportPool> => {
      poolCount++;
      const pool = new BridgePool(
        script,
        {
          ...factory.poolOptions,
          idleTimeoutMs: Infinity,
          timeoutMs: 5_000,
          maxRestarts: 0,
        },
        factory.configOverrides,
      );
      pools.push(pool);
      return pool;
    };

    const projectOne = join(workDir, "project-one");
    const projectTwo = join(workDir, "project-two");
    const projectHashOnly = join(workDir, "project-hash");
    for (const dir of [projectOne, projectTwo, projectHashOnly]) mkdirSync(dir);

    const makeOptions = (): AftTransportFactoryOptions => ({
      harness: "opencode",
      binaryPath: script,
      poolOptions: {
        projectConfigLoader: (projectRoot) => ({
          project_root: projectRoot,
          harness: "opencode",
        }),
      },
      configOverrides: {},
    });

    const hashLeaseOne = await acquireBridge(projectOne, makeOptions(), { createPool });
    const stdLeaseOne = await acquireBridge(projectOne, makeOptions(), { createPool });
    const hashLeaseTwo = await acquireBridge(projectTwo, makeOptions(), { createPool });
    const hashLeaseOnlyA = await acquireBridge(projectHashOnly, makeOptions(), { createPool });
    const hashLeaseOnlyB = await acquireBridge(projectHashOnly, makeOptions(), { createPool });
    const leases = [hashLeaseOne, stdLeaseOne, hashLeaseTwo, hashLeaseOnlyA, hashLeaseOnlyB];

    try {
      const hashRegOne = captureEditRegistration(hashLeaseOne, true)!;
      const stdRegOne = captureEditRegistration(stdLeaseOne, false)!;
      const hashRegTwo = captureEditRegistration(hashLeaseTwo, true)!;
      const hashRegOnlyA = captureEditRegistration(hashLeaseOnlyA, true)!;
      const hashRegOnlyB = captureEditRegistration(hashLeaseOnlyB, true)!;

      const calls: Array<{
        lease: AftTransportPool;
        registration: EditRegistration;
        root: string;
        session: string;
        hashline: boolean;
      }> = [
        {
          lease: hashLeaseOne,
          registration: hashRegOne,
          root: projectOne,
          session: "ses-hash-1",
          hashline: true,
        },
        {
          lease: stdLeaseOne,
          registration: stdRegOne,
          root: projectOne,
          session: "ses-std-1",
          hashline: false,
        },
        {
          lease: hashLeaseTwo,
          registration: hashRegTwo,
          root: projectTwo,
          session: "ses-hash-2",
          hashline: true,
        },
        {
          lease: hashLeaseOnlyA,
          registration: hashRegOnlyA,
          root: projectHashOnly,
          session: "ses-hash-a",
          hashline: true,
        },
        {
          lease: hashLeaseOnlyB,
          registration: hashRegOnlyB,
          root: projectHashOnly,
          session: "ses-hash-b",
          hashline: true,
        },
      ];

      for (const call of calls) {
        // A fresh session's first call is read, as when OpenCode opens a file.
        for (const tool of ["read", "edit", "read"] as const) {
          await call.lease.toolCall(
            call.root,
            { sessionID: call.session },
            tool,
            tool === "read" ? { path: "a.ts" } : { patch: "p" },
            { editRegistration: call.registration },
          );
        }
      }

      // Close one of two leases on projectHashOnly while the other stays live.
      await releaseBridge(hashLeaseOnlyA);
      await hashLeaseOnlyB.toolCall(
        projectHashOnly,
        { sessionID: "ses-hash-b" },
        "read",
        { path: "b.ts" },
        { editRegistration: hashRegOnlyB },
      );

      expect(poolCount).toBe(1);
      const requests = readFileSync(logPath, "utf8")
        .trim()
        .split("\n")
        .filter(Boolean)
        .map((line) => JSON.parse(line) as Record<string, unknown>);

      const toolCalls = requests.filter((r) => r.command === "tool_call");
      expect(toolCalls.length).toBe(calls.length * 3 + 1);
      for (const request of toolCalls) {
        const registration = request.edit_registration as EditRegistration;
        expect(registration).toBeDefined();
        expect(typeof request.edit_slot_survives).toBe("boolean");
        expect(request.edit_slot_survives).toBe(registration.format === "hashline");
        const args = request.arguments as Record<string, unknown>;
        expect(args.edit_registration).toBeUndefined();
        expect(args.edit_slot_survives).toBeUndefined();
      }

      // View 1: a 0.75.0 program reads only the boolean and tags hashline reads.
      const oldProgram = create0750Program();
      for (const request of requests) oldProgram.feed(request);
      for (const call of calls) {
        expect(oldProgram.view(call.root, call.session)).toEqual({
          tagsOnRead: call.hashline,
          hashlineEdit: call.hashline,
        });
      }

      // View 2: this branch's program prefers each call's registration.
      const currentProgram = createCurrentProgram();
      for (const request of requests) currentProgram.feed(request);
      for (const call of calls) {
        expect(currentProgram.view(call.root, call.session)).toEqual({
          tagsOnRead: call.hashline,
          hashlineEdit: call.hashline,
        });
      }
    } finally {
      for (const pool of pools) await pool.shutdown();
      for (const lease of leases) {
        await releaseBridge(lease).catch(() => {});
      }
    }
  }, 20_000);
});
