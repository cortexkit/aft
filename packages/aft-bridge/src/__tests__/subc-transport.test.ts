import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { EventEmitter } from "node:events";
import {
  type BindIdentity,
  type RequestOptions,
  type RouteHandle,
  type RouteTarget,
  SocketClosedError,
  StaleRouteHandleError,
  SubcCallError,
  SubcError,
} from "@cortexkit/subc-client";
import { getActiveLogger, setActiveLogger } from "../active-logger.js";
import { adaptToolError, bashConnectionClosedDisposition } from "../error-contract.js";
import type { Logger, LogMeta } from "../logger.js";
import {
  __dispatchProbeCountForTests,
  __withDeadlineSuffixForTests,
  type SubcClientLike,
  SubcTransportPool,
} from "../subc-transport.js";
import { TEST_OTHER_ROOT, TEST_PROJECT_ROOT } from "./subc-test-roots.js";

/** A controllable held-open subscription handle. */
class FakeSubscription {
  unsubscribed = 0;
  private resolveClosed!: () => void;
  private rejectClosed!: (err: Error) => void;
  readonly closed: Promise<void>;

  constructor(
    readonly channel: number,
    readonly onEvent: (event: Uint8Array) => void,
    private readonly unsubscribeGate: Promise<void> | null = null,
  ) {
    this.closed = new Promise<void>((resolve, reject) => {
      this.resolveClosed = resolve;
      this.rejectClosed = reject;
    });
    // Swallow the rejection if nobody is awaiting yet (the loop attaches its own).
    this.closed.catch(() => undefined);
  }

  /** Fire a bg_events nudge to the subscriber. */
  emit(): void {
    this.onEvent(new TextEncoder().encode(JSON.stringify({ op: "bg_events" })));
  }

  /** Simulate a socket drop / route GOODBYE (non-transient) — resubscribe, keep client. */
  drop(): void {
    this.rejectClosed(new Error("subscription dropped"));
  }

  /** Simulate a dead-CONNECTION drop (transient) — resubscribe AND drop the client. */
  dropTransient(): void {
    this.rejectClosed(new SocketClosedError("subc socket closed"));
  }

  /** Simulate a provider StreamEnd — the loop should resubscribe unless locally stopped. */
  end(): void {
    this.resolveClosed();
  }

  fail(error: Error): void {
    this.rejectClosed(error);
  }

  unsubscribe(): void {
    this.unsubscribed += 1;
    if (this.unsubscribeGate) {
      void this.unsubscribeGate.then(() => this.resolveClosed());
      return;
    }
    this.resolveClosed();
  }
}

function fakeRouteHandle(channel: number): RouteHandle {
  return { channel, epoch: channel } as RouteHandle;
}

/** Records every routeOpen/request/subscribe so a test can assert caching + bodies. */
class FakeClient implements SubcClientLike {
  routeOpens: BindIdentity[] = [];
  routeConsumerIdentities: Array<{ module_id: string; launch_nonce: string } | null | undefined> =
    [];
  requests: {
    route: RouteHandle;
    channel: number;
    body: unknown;
    options?: RequestOptions;
  }[] = [];
  subscriptions: FakeSubscription[] = [];
  closedRoutes: number[] = [];
  closed = 0;
  droppedIngressFrames = 0;
  nextChannel = 1;
  subscriptionUnsubscribeGate: Promise<void> | null = null;
  /** When set, routeOpen awaits this gate before resolving (race control). */
  routeOpenGate: Promise<void> | null = null;
  /** When set, the NEXT routeOpen rejects with this error then clears it. */
  routeOpenError: Error | null = null;
  /** Returns an error while the mock daemon is refusing every route reopen. */
  routeOpenFailure: (() => Error | null) | null = null;
  /**
   * Channel-0 round trip the pool uses as a liveness probe. Left undefined by
   * default so a test opts into a probe outcome explicitly.
   */
  catalogList?: (moduleId?: string) => Promise<unknown>;
  /** Simulates subc-client's one ingress dispatcher shared by all subscriptions. */
  private readonly ingress = new EventEmitter();

  constructor(
    private readonly onRequest: (
      channel: number,
      body: unknown,
      options?: RequestOptions,
    ) => Promise<unknown>,
  ) {}

  get ingressListenerCount(): number {
    return this.ingress.listenerCount("frame");
  }

  async routeOpen(
    _target: RouteTarget,
    identity: BindIdentity,
    opts?: { consumerIdentity?: { module_id: string; launch_nonce: string } | null },
  ): Promise<RouteHandle> {
    this.assertOpen();
    this.routeOpens.push(identity);
    this.routeConsumerIdentities.push(opts?.consumerIdentity);
    const daemonError = this.routeOpenFailure?.();
    if (daemonError) throw daemonError;
    if (this.routeOpenError) {
      const err = this.routeOpenError;
      this.routeOpenError = null;
      throw err;
    }
    if (this.routeOpenGate) await this.routeOpenGate;
    return fakeRouteHandle(this.nextChannel++);
  }

  async request(route: RouteHandle, body: unknown, options?: RequestOptions): Promise<unknown> {
    this.assertOpen();
    this.requests.push({ route, channel: route.channel, body, options });
    return this.onRequest(route.channel, body, options);
  }

  subscribe(
    route: RouteHandle,
    _body: unknown,
    onEvent: (event: Uint8Array) => void,
  ): FakeSubscription {
    this.assertOpen();
    const sub = new FakeSubscription(route.channel, onEvent, this.subscriptionUnsubscribeGate);
    const ingressListener = (event: Uint8Array): void => onEvent(event);
    this.ingress.on("frame", ingressListener);
    // The callback belongs to this subscription lifecycle. Settling `closed` on
    // every StreamEnd/GOODBYE releases it before a reconnect can subscribe again.
    void sub.closed.then(
      () => this.ingress.off("frame", ingressListener),
      () => this.ingress.off("frame", ingressListener),
    );
    this.subscriptions.push(sub);
    return sub;
  }

  async closeRouteChannel(route: RouteHandle): Promise<void> {
    this.closedRoutes.push(route.channel);
  }

  close(): void {
    if (this.closed > 0) return;
    this.closed = 1;
    for (const subscription of this.subscriptions) {
      subscription.fail(new SubcError("client closed"));
    }
  }

  private assertOpen(): void {
    if (this.closed > 0) throw new SubcError("client closed");
  }
}

/** Yield to the microtask/timer queue so the bg loop can advance. */
async function tick(): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, 0));
}

async function settleMicrotasks(turns = 32): Promise<void> {
  for (let turn = 0; turn < turns; turn += 1) await Promise.resolve();
}

test("idle subc carriers evict and replay queued completions after recreation", async () => {
  const pending = new Map<string, Array<{ task_id: string; status: string }>>();
  const delivered: string[] = [];
  const drains: Promise<unknown>[] = [];
  const client = new FakeClient(async (channel, rawBody) => {
    const body = rawBody as { name: string; arguments: { session_id?: string } };
    const session = client.routeOpens[channel - 1].session;
    if (body.name === "bash_drain_completions") {
      return envelope({
        success: true,
        text: "",
        bg_completions: pending.get(session) ?? [],
        pending_matches: [],
      });
    }
    if (body.name === "bash_ack_completions") {
      const acked = (pending.get(session) ?? []).map((item) => item.task_id);
      pending.delete(session);
      return envelope({ success: true, text: "", acked_task_ids: acked });
    }
    return envelope({ success: true, text: "ok" });
  });
  const beforeProbes = __dispatchProbeCountForTests();
  const pool = new SubcTransportPool({
    connectionFile: "/fake/connection.json",
    harness: "opencode",
    connect: async () => client,
    onBgEventsNudge: (root, session) => {
      const drain = pool
        .getBridge(root)
        .send("bash_drain_completions", { session_id: session })
        .then(async (reply) => {
          const items = reply.bg_completions as Array<{ task_id: string }>;
          delivered.push(...items.map((item) => item.task_id));
          if (items.length)
            await pool.getBridge(root).send("bash_ack_completions", {
              session_id: session,
              task_ids: items.map((item) => item.task_id),
            });
        });
      drains.push(drain);
    },
  });
  try {
    for (let i = 0; i < 20; i++) {
      pool.observeSessionStart(TEST_PROJECT_ROOT, `idle-${i}`);
      await pool.toolCall(TEST_PROJECT_ROOT, { sessionID: `idle-${i}` }, "read", {});
      await settleMicrotasks();
    }
    await Promise.all(drains);
    expect(pool.__retainedSessionCountsForTests()).toEqual({
      sessions: 20,
      roots: 1,
      routes: 20,
      subscriptions: 20,
      sweepTimers: 1,
    });
    expect(__dispatchProbeCountForTests() - beforeProbes).toBe(1);
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests()).toEqual({
      sessions: 0,
      roots: 0,
      routes: 0,
      subscriptions: 0,
      sweepTimers: 0,
    });
    expect(__dispatchProbeCountForTests() - beforeProbes).toBe(0);
    expect(client.closedRoutes.length).toBe(40);
    // No subscription exists while the daemon queues this durable completion.
    // Rebind must replay it on subscription startup, not require another event.
    pending.set("idle-3", [{ task_id: "completed-while-evicted", status: "completed" }]);
    await pool.toolCall(TEST_PROJECT_ROOT, { sessionID: "idle-3" }, "read", {});
    await settleMicrotasks();
    await Promise.all(drains);
    expect(delivered).toEqual(["completed-while-evicted"]);
    expect(pending.has("idle-3")).toBe(false);
    expect(client.routeOpens.length).toBe(42);

    await pool.reapIdleSessions(Date.now() + 32 * 60_000);
    expect(pool.__retainedSessionCountsForTests()).toEqual({
      sessions: 0,
      roots: 0,
      routes: 0,
      subscriptions: 0,
      sweepTimers: 0,
    });
    expect(pool.__pendingSessionStartsForTests()).toBe(20);
    await pool.closeSession(TEST_PROJECT_ROOT, "idle-3");
    expect(pool.__pendingSessionStartsForTests()).toBe(19);
  } finally {
    await pool.shutdown();
  }
});

test("idle subc eviction preserves in-flight calls", async () => {
  let release!: () => void;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  const client = new FakeClient(async () => {
    await gate;
    return envelope({ success: true, text: "reply" });
  });
  const { pool } = poolWith(client);
  try {
    const request = pool.toolCall(TEST_PROJECT_ROOT, { sessionID: "active" }, "read", {});
    await settleMicrotasks();
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(1);
    expect(client.closedRoutes).toEqual([]);
    release();
    expect((await request).text).toBe("reply");
  } finally {
    release();
    await pool.shutdown();
  }
});

test("unknown rebound subc sessions retain their subscriptions while idle", async () => {
  const client = new FakeClient(async () => envelope({ success: true, text: "read" }));
  let nudges = 0;
  const pool = new SubcTransportPool({
    connectionFile: "/fake",
    harness: "pi",
    connect: async () => client,
    onBgEventsNudge: () => {
      nudges += 1;
    },
  });
  try {
    await pool.toolCall(TEST_PROJECT_ROOT, { sessionID: "resumed" }, "read");
    await settleMicrotasks();
    const before = nudges;
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().subscriptions).toBe(1);
    client.subscriptions[0].emit();
    expect(nudges).toBe(before + 1);
  } finally {
    await pool.shutdown();
  }
});

for (const work of [
  "running task",
  "running task after pattern ACK",
  "un-ACKed completion",
  "active watch",
] as const) {
  test(`retained idle ${work} wakes immediately without another request`, async () => {
    const client = new FakeClient(async (_channel, rawBody) => {
      const name = (rawBody as { name: string }).name;
      if (name === "bash")
        return envelope({
          success: true,
          text: "running",
          task_id: "task-live",
          status: "running",
        });
      if (name === "bash_notify")
        return envelope({ success: true, text: "registered", watch_id: "watch-live" });
      if (name === "bash_ack_completions")
        return envelope({ success: true, text: "", acked_task_ids: ["task-live"] });
      if (name === "bash_unnotify")
        return envelope({ success: true, text: "", unregistered: true });
      return envelope({
        success: true,
        text: "",
        bg_completions: [{ task_id: "task-live", status: "completed" }],
        pending_matches: [],
      });
    });
    let nudges = 0;
    const pool = new SubcTransportPool({
      connectionFile: "/fake",
      harness: "pi",
      connect: async () => client,
      onBgEventsNudge: () => {
        nudges += 1;
      },
    });
    try {
      pool.observeSessionStart(TEST_PROJECT_ROOT, "fresh");
      const bridge = pool.getBridge(TEST_PROJECT_ROOT);
      await bridge.send("bash", { session_id: "fresh", command: "echo ready", background: true });
      if (!work.startsWith("running task"))
        await bridge.send("bash_drain_completions", { session_id: "fresh" });
      if (work === "running task after pattern ACK") {
        await bridge.send("bash_notify", {
          session_id: "fresh",
          task_id: "task-live",
          pattern: "ready",
        });
        await bridge.send("bash_ack_completions", { session_id: "fresh", task_ids: ["task-live"] });
        await bridge.send("bash_unnotify", {
          session_id: "fresh",
          task_id: "task-live",
          watch_id: "watch-live",
        });
      }
      if (work === "active watch") {
        await bridge.send("bash_ack_completions", { session_id: "fresh", task_ids: ["task-live"] });
        // The real registry allows a watch on a terminal task's cached output;
        // ACKing its completion does not ACK a queued pattern match.
        await bridge.send("bash_notify", {
          session_id: "fresh",
          task_id: "task-live",
          pattern: "ready",
        });
      }
      await settleMicrotasks();
      const before = nudges;
      const requestsBefore = client.requests.length;
      await pool.reapIdleSessions(Date.now() + 16 * 60_000);
      expect(pool.__retainedSessionCountsForTests().subscriptions).toBe(1);
      client.subscriptions[0].emit();
      expect(nudges).toBe(before + 1);
      expect(client.requests.length).toBe(requestsBefore);
      if (work === "active watch") {
        await bridge.send("bash_drain_completions", { session_id: "fresh" });
        await bridge.send("bash_ack_completions", { session_id: "fresh", task_ids: ["task-live"] });
        await pool.reapIdleSessions(Date.now() + 16 * 60_000);
        expect(pool.__retainedSessionCountsForTests().subscriptions).toBe(0);
      }
    } finally {
      await pool.shutdown();
    }
  });
}

test("per-match ACK releases only removed watches and preserves sibling wake carriers", async () => {
  let registered = 0;
  const client = new FakeClient(async (_channel, rawBody) => {
    const body = rawBody as { name: string; arguments: { matches?: unknown[] } };
    if (body.name === "bash_notify")
      return envelope({ success: true, text: "", watch_id: `watch-${++registered}` });
    if (body.name === "bash_ack_completions")
      return envelope({
        success: true,
        text: "",
        acked_task_ids: [],
        acked_matches: body.arguments.matches?.map((match) => ({
          ...(match as object),
          watch_removed: true,
        })),
      });
    return envelope({ success: true, text: "", bg_completions: [], pending_matches: [] });
  });
  const pool = new SubcTransportPool({
    connectionFile: "/fake",
    harness: "opencode",
    connect: async () => client,
    onBgEventsNudge: () => {},
  });
  try {
    pool.observeSessionStart(TEST_PROJECT_ROOT, "fresh");
    const bridge = pool.getBridge(TEST_PROJECT_ROOT);
    for (let i = 0; i < 2; i++)
      await bridge.send("bash_notify", { session_id: "fresh", task_id: "task", pattern: "READY" });
    await settleMicrotasks();
    for (let i = 1; i <= 2; i++) {
      await bridge.send("bash_ack_completions", {
        session_id: "fresh",
        matches: [{ task_id: "task", watch_id: `watch-${i}`, match_offset: 0 }],
      });
      await pool.reapIdleSessions(Date.now() + 16 * 60_000);
      expect(pool.__retainedSessionCountsForTests().subscriptions).toBe(i === 1 ? 1 : 0);
    }
  } finally {
    await pool.shutdown();
  }
});

test("a native preflight bash refusal leaves an idle session reapable", async () => {
  const client = new FakeClient(async (_channel, rawBody) => {
    if ((rawBody as { name: string }).name === "bash") {
      return envelope({
        success: false,
        code: "invalid_request",
        message: "'command' is required",
        text: "",
      });
    }
    return envelope({ success: true, text: "ok", bg_completions: [], pending_matches: [] });
  });
  const pool = new SubcTransportPool({
    connectionFile: "/fake",
    harness: "pi",
    connect: async () => client,
    onBgEventsNudge: () => undefined,
  });
  try {
    pool.observeSessionStart(TEST_PROJECT_ROOT, "fresh");
    const bridge = pool.getBridge(TEST_PROJECT_ROOT);
    await bridge.send("bash", { session_id: "fresh" });
    await bridge.send("read", { session_id: "fresh" });
    await settleMicrotasks();
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(0);
  } finally {
    await pool.shutdown();
  }
});

test("ambiguous background status pins the carrier until an explicit ACK", async () => {
  let statusFailed = true;
  const client = new FakeClient(async (_channel, rawBody) => {
    if ((rawBody as { name: string }).name === "bash_status") {
      if (statusFailed) throw new Error("outcome unknown");
      return envelope({
        success: true,
        text: "terminal",
        task_id: "task-ambiguous",
        status: "completed",
      });
    }
    return envelope({ success: true, text: "ACKed", acked_task_ids: ["task-ambiguous"] });
  });
  const pool = new SubcTransportPool({
    connectionFile: "/fake",
    harness: "pi",
    connect: async () => client,
    onBgEventsNudge: () => undefined,
  });
  try {
    pool.observeSessionStart(TEST_PROJECT_ROOT, "fresh");
    const bridge = pool.getBridge(TEST_PROJECT_ROOT);
    await expect(
      bridge.send("bash_status", { session_id: "fresh", task_id: "task-ambiguous" }),
    ).rejects.toThrow("outcome unknown");
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(1);
    statusFailed = false;
    await bridge.send("bash_status", { session_id: "fresh", task_id: "task-ambiguous" });
    await bridge.send("bash_ack_completions", {
      session_id: "fresh",
      task_ids: ["task-ambiguous"],
    });
    await settleMicrotasks();
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(0);
  } finally {
    await pool.shutdown();
  }
});

/** Deterministic timer seam for asserting parked reconnect work without real waits. */
class FakeClock {
  private time = 0;
  private nextTimerId = 0;
  private readonly timers = new Map<number, { dueAt: number; resolve: () => void }>();
  readonly scheduledDelays: number[] = [];

  now = (): number => this.time;

  setTimeout = (resolve: () => void, ms: number): number => {
    this.scheduledDelays.push(ms);
    const id = this.nextTimerId++;
    this.timers.set(id, { dueAt: this.time + ms, resolve });
    return id;
  };

  clearTimeout = (id: unknown): void => {
    this.timers.delete(id as number);
  };

  sleep = (ms: number): Promise<void> => new Promise((resolve) => this.setTimeout(resolve, ms));

  get scheduledWorkCount(): number {
    return this.timers.size;
  }

  async advance(ms: number): Promise<void> {
    this.time += ms;
    const ready = [...this.timers.entries()]
      .filter(([, timer]) => timer.dueAt <= this.time)
      .sort(([, left], [, right]) => left.dueAt - right.dueAt);
    for (const [id, timer] of ready) {
      this.timers.delete(id);
      timer.resolve();
    }
    await settleMicrotasks();
  }
}

function poolWith(
  client: FakeClient,
  harness = "opencode",
): { pool: SubcTransportPool; connects: number } {
  const state = { connects: 0 };
  const pool = new SubcTransportPool({
    connectionFile: "/tmp/fake-subc-connection.json",
    harness,
    connect: async () => {
      state.connects += 1;
      return client;
    },
  });
  return {
    pool,
    get connects() {
      return state.connects;
    },
  } as { pool: SubcTransportPool; connects: number };
}

// The Rust module wraps the flat response under structuredContent (S1 envelope).
function envelope(flat: Record<string, unknown>): Record<string, unknown> {
  return {
    content: [{ type: "text", text: flat.text }],
    isError: flat.success === false,
    structuredContent: flat,
  };
}

// This fixture preserves the field order from a real read response: the Rust wire
// serializer emits `text` as the final structured field.
const CAPTURED_FIRST_PARTY_READ_ENVELOPE: Record<string, unknown> = {
  content: [
    {
      type: "text",
      text: "export function readFixture(): string { return 'captured'; }\n",
    },
  ],
  isError: false,
  structuredContent: {
    id: "read-fixture-1",
    success: true,
    bg_completions: [{ task_id: "bash-fixture-1" }],
    text: "export function readFixture(): string { return 'captured'; }\n",
  },
};

function withoutStructuredText(envelopeResponse: Record<string, unknown>): Record<string, unknown> {
  const structuredContent = {
    ...(envelopeResponse.structuredContent as Record<string, unknown>),
  };
  delete structuredContent.text;
  return { ...envelopeResponse, structuredContent };
}

describe("SubcTransport.toolCall", () => {
  test("the SDK client uses the same ten-second sleep grace as the bridge", async () => {
    const client = new FakeClient(async () => envelope({ success: true, text: "ok" }));
    let sleepGraceMs: number | undefined;
    const pool = new SubcTransportPool({
      connectionFile: "/fake/connection.json",
      harness: "opencode",
      connect: async (options) => {
        sleepGraceMs = options.sleepGraceMs;
        return client;
      },
    });
    try {
      await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sleep-grace", "bash", {});
      expect(sleepGraceMs).toBe(10_000);
      expect(client.requests[0]?.options?.sleepGraceMs).toBeUndefined();
    } finally {
      await pool.shutdown();
    }
  });
  for (const stage of ["connect", "route"]) {
    for (const timerFirst of [true, false]) {
      test(`suspend during ${stage} accepts wake delivery with ${timerFirst ? "timer" : "I/O"} first`, async () => {
        const clock = new ManualClock();
        let release!: () => void;
        const gate = new Promise<void>((resolve) => {
          release = resolve;
        });
        const client = new FakeClient(async () =>
          envelope({ success: true, task_id: "bash-wake", status: "running", text: "ok" }),
        );
        if (stage === "route") client.routeOpenGate = gate;
        let connects = 0;
        const pool = new SubcTransportPool({
          connectionFile: "/fake/connection.json",
          harness: "opencode",
          clock,
          connect: async () => {
            connects++;
            if (stage === "connect") await gate;
            return client;
          },
        });
        try {
          const call = pool
            .getBridge(TEST_PROJECT_ROOT)
            .toolCall("sleep", "bash", {}, { transportTimeoutMs: 270_000 });
          await settleMicrotasks();
          clock.advance(250_000);
          clock.suspend(2_000_000);
          if (timerFirst) clock.resume();
          release();
          await settleMicrotasks();
          clock.resume();
          expect(await call).toMatchObject({ task_id: "bash-wake" });
          expect(connects).toBe(1);
          expect(client.requests).toHaveLength(1);
          expect(client.requests[0]?.options?.sleepGraceMs).toBe(0);
        } finally {
          release();
          await pool.shutdown();
        }
      });
    }

    test(`silence during ${stage} times out after one resume allowance without dispatch`, async () => {
      const clock = new ManualClock();
      let release!: () => void;
      const gate = new Promise<void>((resolve) => {
        release = resolve;
      });
      const client = new FakeClient(async () => envelope({ success: true, text: "ok" }));
      if (stage === "route") client.routeOpenGate = gate;
      const pool = new SubcTransportPool({
        connectionFile: "/fake/connection.json",
        harness: "opencode",
        clock,
        connect: async () => {
          if (stage === "connect") await gate;
          return client;
        },
      });
      try {
        const outcome = pool
          .getBridge(TEST_PROJECT_ROOT)
          .toolCall("sleep", "bash", {}, { transportTimeoutMs: 270_000 })
          .then(
            () => null,
            (error) => error,
          );
        await settleMicrotasks();
        clock.suspend(2_000_000);
        clock.resume();
        await settleMicrotasks();
        clock.advance(9_999);
        expect(client.requests).toHaveLength(0);
        clock.suspend(2_000_000);
        clock.resume();
        expect(await outcome).toBeInstanceOf(Error);
        expect(client.requests).toHaveLength(0);
      } finally {
        release();
        await settleMicrotasks();
        await pool.shutdown();
      }
    });
  }
  test("decodes routed progress chunks in order for only the requesting callback", async () => {
    const client = new FakeClient(async (channel, body, options) => {
      expect(body).toHaveProperty("handles_progress", true);
      for (const [kind, chunk] of [
        ["stdout", `route-${channel}:🦀`],
        ["stderr", "\nend"],
      ]) {
        options?.onProgress?.(
          new TextEncoder().encode(
            JSON.stringify({
              type: "progress",
              request_id: `subc-${channel}-44`,
              kind,
              chunk,
            }),
          ),
        );
      }
      return envelope({ success: true, text: "done" });
    });
    const { pool } = poolWith(client);
    const a: Array<{ kind: "stdout" | "stderr"; text: string }> = [];
    const b: Array<{ kind: "stdout" | "stderr"; text: string }> = [];
    try {
      const bridge = pool.getBridge(TEST_PROJECT_ROOT);
      await bridge.toolCall("session-a", "bash", {}, { onProgress: (chunk) => a.push(chunk) });
      await bridge.toolCall("session-b", "bash", {}, { onProgress: (chunk) => b.push(chunk) });
      expect(a).toEqual([
        { kind: "stdout", text: "route-1:🦀" },
        { kind: "stderr", text: "\nend" },
      ]);
      expect(b).toEqual([
        { kind: "stdout", text: "route-2:🦀" },
        { kind: "stderr", text: "\nend" },
      ]);
      const native: Array<{ kind: "stdout" | "stderr"; text: string }> = [];
      await bridge.send(
        "bash",
        { command: "echo native" },
        { onProgress: (chunk) => native.push(chunk) },
      );
      expect(native.length).toBe(2);
      for (const request of client.requests) {
        expect(request.body).toHaveProperty("handles_progress", true);
        expect((request.body as { arguments: unknown }).arguments).not.toHaveProperty(
          "handles_progress",
        );
      }
    } finally {
      await pool.shutdown();
    }
  });

  test("sends {name, arguments} and re-lifts structuredContent to the flat result", async () => {
    const client = new FakeClient(async () =>
      envelope({
        id: "req-1",
        success: true,
        text: "rendered output",
        bg_completions: [{ task_id: "bash-1" }],
      }),
    );
    const { pool } = poolWith(client);

    const result = await pool
      .getBridge(TEST_PROJECT_ROOT)
      .toolCall("sess-1", "read", { filePath: "a.ts" });

    // Body is the tool-route shape, NOT {method, params}.
    expect(client.requests[0]?.body).toEqual({
      name: "read",
      arguments: { filePath: "a.ts" },
      preset: "head",
    });
    // The adapter promotes supported fields to the top-level result, preserving
    // background completions while excluding the retired status_bar field.
    expect(result.success).toBe(true);
    expect(result.text).toBe("rendered output");
    expect(result).not.toHaveProperty("status_bar");
    expect(result.bg_completions).toEqual([{ task_id: "bash-1" }]);
  });

  test("carries plugin edit registration outside agent arguments", async () => {
    const client = new FakeClient(async () => envelope({ success: true, text: "ok" }));
    const { pool } = poolWith(client);
    pool.setConfigureOverride("edit_slot_survives", true);

    await pool
      .getBridge(TEST_PROJECT_ROOT)
      .toolCall("sess", "edit", { patch: "[a.ts#TAG]\nPUT 1:\n+x" });

    expect(client.requests[0]?.body).toEqual({
      name: "edit",
      arguments: { patch: "[a.ts#TAG]\nPUT 1:\n+x" },
      edit_slot_survives: true,
      preset: "head",
    });
  });

  test("carries plugin edit registration on native bash dispatch", async () => {
    const client = new FakeClient(async () => envelope({ success: true, text: "ok" }));
    const { pool } = poolWith(client);
    pool.setConfigureOverride("edit_slot_survives", true);

    await pool.getBridge(TEST_PROJECT_ROOT).send("bash", {
      session_id: "sess",
      command: "cat build.rs",
    });

    expect(client.requests[0]?.body).toEqual({
      name: "bash",
      arguments: { session_id: "sess", command: "cat build.rs" },
      edit_slot_survives: true,
      preset: "head",
    });
  });

  test("forwards an explicit direct consumer identity override to route.open", async () => {
    const client = new FakeClient(async () => envelope({ success: true, text: "ok" }));
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake-subc-connection.json",
      harness: "opencode",
      consumerIdentity: null,
      connect: async () => client,
    });

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess", "read", { filePath: "a.ts" });

    expect(client.routeConsumerIdentities).toEqual([null]);
  });

  test("preview:true is placed at the top level of the request body", async () => {
    const client = new FakeClient(async () =>
      envelope({ id: "r", success: true, text: "preview" }),
    );
    const { pool } = poolWith(client);

    await pool
      .getBridge(TEST_PROJECT_ROOT)
      .toolCall("s", "edit", { oldString: "a" }, { preview: true });

    expect(client.requests[0]?.body).toEqual({
      name: "edit",
      arguments: { oldString: "a" },
      preview: true,
      preset: "head",
    });
  });

  // A delegated worker's role rides beside the call, never inside the agent's
  // arguments: AFT words its replies by it and lifts the default hard kill on
  // a worker's wait:true bash, so an agent must not be able to set it.
  test("the worker role is placed at the top level of a tool call body", async () => {
    const client = new FakeClient(async () => envelope({ success: true, text: "ok" }));
    const { pool } = poolWith(client);

    await pool
      .getBridge(TEST_PROJECT_ROOT)
      .toolCall("s", "bash", { command: "make" }, { workerSession: true });

    expect(client.requests[0]?.body).toEqual({
      name: "bash",
      arguments: { command: "make" },
      worker_session: true,
      preset: "worker",
    });
  });

  test("the worker role moves out of a native command's arguments into the body", async () => {
    const client = new FakeClient(async () => envelope({ success: true, text: "ok" }));
    const { pool } = poolWith(client);

    await pool.getBridge(TEST_PROJECT_ROOT).send("bash", {
      session_id: "sess",
      command: "make",
      worker_session: true,
    });

    expect(client.requests[0]?.body).toEqual({
      name: "bash",
      arguments: { session_id: "sess", command: "make" },
      worker_session: true,
      preset: "worker",
    });
  });

  // RouteBind cannot carry the host's tool names, and routes of different
  // hosts can share a root, so the names ride beside each call like the role.
  test("the host's tool names travel beside each call, never in its arguments", async () => {
    const client = new FakeClient(async () => envelope({ success: true, text: "ok" }));
    const { pool } = poolWith(client);
    const bridge = pool.getBridge(TEST_PROJECT_ROOT);
    const names = { bash: "shell", apply_patch: "patch" };

    await bridge.toolCall("s", "edit", { patch: "p" }, { hostToolNames: names });
    await bridge.send("bash", { session_id: "sess", command: "make", host_tool_names: names });
    await bridge.send("bash", { session_id: "other", command: "make" });

    expect(client.requests[0]?.body).toEqual({
      name: "edit",
      arguments: { patch: "p" },
      host_tool_names: names,
      preset: "head",
    });
    expect(client.requests[1]?.body).toEqual({
      name: "bash",
      arguments: { session_id: "sess", command: "make" },
      host_tool_names: names,
      preset: "head",
    });
    expect(client.requests[2]?.body).not.toHaveProperty("host_tool_names");
  });

  // A route the daemon stamped with a scope refuses a tool call that names no
  // catalog preset, and a plugin route may be scoped, so every call names one:
  // `worker` for a worker session, `head` for a primary.
  test("every tool call and native command names its catalog preset", async () => {
    const client = new FakeClient(async () => envelope({ success: true, text: "ok" }));
    const { pool } = poolWith(client);
    const bridge = pool.getBridge(TEST_PROJECT_ROOT);

    await bridge.toolCall("s", "read", { filePath: "a.ts" });
    await bridge.toolCall("s", "read", { filePath: "a.ts" }, { workerSession: true });
    await bridge.send("bash_status", { session_id: "sess", task_id: "bash-1" });
    await bridge.send("bash_status", {
      session_id: "sess",
      task_id: "bash-1",
      worker_session: true,
    });

    expect(client.requests.map((request) => (request.body as { preset?: string }).preset)).toEqual([
      "head",
      "worker",
      "head",
      "worker",
    ]);
  });

  test("transportTimeoutMs (wait-aware bash budget) reaches the wire request deadline", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "ok" }));
    const { pool } = poolWith(client);
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    // Orchestrated bash passes its wait-aware budget as transportTimeoutMs;
    // it must win over timeoutMs and reach client.request, otherwise long
    // commands die at the client's default unary deadline mid-execution.
    await t.toolCall(
      "s",
      "bash",
      { command: "sleep 100" },
      {
        transportTimeoutMs: 905_000,
        timeoutMs: 60_000,
      },
    );
    // The request carries what is left of that budget once the route is open,
    // so it can be a few milliseconds short of the full amount.
    const bashDeadline = client.requests[0]?.options?.timeoutMs ?? 0;
    expect(bashDeadline).toBeGreaterThan(900_000);
    expect(bashDeadline).toBeLessThanOrEqual(905_000);

    // Plain per-command override still applies when no orchestrated budget.
    await t.toolCall("s", "grep", { query: "x" }, { timeoutMs: 60_000 });
    const grepDeadline = client.requests[1]?.options?.timeoutMs ?? 0;
    expect(grepDeadline).toBeGreaterThan(55_000);
    expect(grepDeadline).toBeLessThanOrEqual(60_000);
  });

  test("caches the route per (root, harness, session) and reuses it", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = poolWith(client);
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    await t.toolCall("sess-A", "read", {});
    await t.toolCall("sess-A", "grep", {}); // same identity -> same channel, no new routeOpen
    await t.toolCall("sess-B", "read", {}); // different session -> new route

    expect(client.routeOpens.length).toBe(2);
    expect(client.routeOpens[0]?.session).toBe("sess-A");
    expect(client.routeOpens[1]?.session).toBe("sess-B");
    // The exact opaque handle is reused for one session; another session gets
    // a different identity even independently of its numeric fields.
    expect(client.requests[0]?.route).toBe(client.requests[1]?.route);
    expect(client.requests[2]?.route).not.toBe(client.requests[0]?.route);
  });

  test("session-less call falls back to the __default__ session", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = poolWith(client);

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall(undefined, "read", {});

    expect(client.routeOpens[0]?.session).toBe("__default__");
  });

  test("a tool-level success:false reply is returned, not thrown", async () => {
    const client = new FakeClient(async () =>
      envelope({ id: "r", success: false, code: "path_not_found", text: "no such file" }),
    );
    const { pool } = poolWith(client);

    const result = await pool.getBridge(TEST_PROJECT_ROOT).toolCall("s", "read", {});
    expect(result.success).toBe(false);
    expect(result.code).toBe("path_not_found");
  });
});

describe("SubcTransport Rd reconnect", () => {
  // The raw request() path rejects with REAL error types — base SubcError
  // (timeout / route GOODBYE / daemon Error frame) or a socket error (closed /
  // reset / pre-send write failure) — and NEVER a managed SubcCallError. These
  // tests use those real types so the `isConsumerReconnectTransient` classifier
  // is exercised exactly as it will be in production (a prior version faked
  // SubcCallError, which the classifier treats as transient and so masked the
  // wrong-instanceof bug).

  test("a dead-socket error (transient) drops the channel AND client; next call reconnects", async () => {
    let calls = 0;
    let madeClients = 0;
    const onRequest = async (): Promise<unknown> => {
      calls += 1;
      if (calls === 1) throw new SocketClosedError("subc socket closed");
      return envelope({ id: "r", success: true, text: "recovered" });
    };
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        return new FakeClient(onRequest);
      },
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    // First call surfaces the transport error (Rd never auto-retries).
    await expect(t.toolCall("s", "read", {})).rejects.toBeInstanceOf(SocketClosedError);

    // Second call reconnects (a NEW client from the factory) and recovers.
    const result = await t.toolCall("s", "read", {});
    expect(result.text).toBe("recovered");
    expect(madeClients).toBe(2); // the dead client was dropped, a fresh one connected
  });

  test.each([
    ["bash", { command: "uname -m", runon: "linux" }],
    ["read", { target: "src/index.ts" }],
  ] as const)("a socket closed after the %s request was written has unknown outcome", async (name, args) => {
    let noteRequestWritten!: () => void;
    const requestWritten = new Promise<void>((resolve) => {
      noteRequestWritten = resolve;
    });
    let endSocket!: (error: Error) => void;
    const client = new FakeClient(async () => {
      // The fake records the request before this callback runs, so the socket
      // error occurs after the request was sent.
      noteRequestWritten();
      return await new Promise<never>((_resolve, reject) => {
        endSocket = reject;
      });
    });
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
    });
    const call = pool.getBridge(TEST_PROJECT_ROOT).toolCall("s", name, args);

    await requestWritten;
    expect(client.requests).toHaveLength(1);
    endSocket(new SocketClosedError("subc closed the connection"));

    let rejection: unknown;
    try {
      await call;
    } catch (error) {
      rejection = adaptToolError(name, error);
    }

    expect(rejection).toBeInstanceOf(SocketClosedError);
    expect(rejection).toMatchObject({ kind: "outcome_unknown" });
    if (name === "bash") {
      expect((rejection as Error).message).toContain("AFT keeps commands running");
      expect((rejection as Error).message).toContain("Do not rerun");
    }
  });

  test("a closed transport before route open is a typed refusal and sends no request", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true }));
    client.routeOpenError = new SocketClosedError("subc closed the connection");
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
    });

    let refusal: unknown;
    try {
      await pool.getBridge(TEST_PROJECT_ROOT).toolCall("s", "read", { target: "src/index.ts" });
    } catch (error) {
      refusal = adaptToolError("read", error);
    }

    expect(client.requests).toHaveLength(0);
    expect(refusal).toMatchObject({ code: "aft_module_unavailable", kind: "not_sent" });
    expect((refusal as Error).message).toContain("AFT module connection is down");
    expect((refusal as Error).message).toContain("no host fallback");
    expect((refusal as Error).message).toContain("safe to retry");
  });

  test.each([
    ["unknown_channel", () => new SubcError("unknown channel 1", "unknown_channel")],
    ["stale_route_handle", () => new StaleRouteHandleError(fakeRouteHandle(1))],
  ])("%s reopens the route and resends once", async (_name, routeAbsentError) => {
    let calls = 0;
    const client = new FakeClient(async () => {
      calls += 1;
      if (calls === 1) throw routeAbsentError();
      return envelope({ id: "r", success: true, text: "resent after reopen" });
    });
    const { pool } = poolWith(client);
    const transport = pool.getBridge(TEST_PROJECT_ROOT);

    const result = await transport.toolCall("s", "write", { filePath: "a.txt", content: "ok" });

    expect(result.success).toBe(true);
    expect(result.text).toBe("resent after reopen");
    expect(client.routeOpens.length).toBe(2);
    expect(client.requests.length).toBe(2);
    expect(client.requests[0]?.channel).toBe(1);
    expect(client.requests[1]?.channel).toBe(2);
    expect(client.requests[1]?.body).toEqual(client.requests[0]?.body);
    expect(client.closedRoutes).toEqual([1]);
  });

  test("unknown_channel retries share a 100ms restart-burst delay", async () => {
    let requestAttempts = 0;
    const client = new FakeClient(async () => {
      requestAttempts += 1;
      if (requestAttempts <= 2) throw new SubcError("unknown channel", "unknown_channel");
      return envelope({ id: "r", success: true, text: "recovered" });
    });
    const clock = new FakeClock();
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
      routeRetrySleep: clock.sleep,
    });
    const transport = pool.getBridge(TEST_PROJECT_ROOT);

    const recovered = Promise.all([
      transport.toolCall("restart-1", "read", {}),
      transport.toolCall("restart-2", "read", {}),
    ]);
    await settleMicrotasks();

    // Both route-closing replies arrived together, but they share one floor timer
    // before either request is resent onto the restarted daemon.
    expect(client.routeOpens).toHaveLength(2);
    expect(clock.scheduledWorkCount).toBe(1);
    await clock.advance(99);
    expect(client.routeOpens).toHaveLength(2);
    await clock.advance(1);

    await expect(recovered).resolves.toHaveLength(2);
    expect(client.routeOpens).toHaveLength(4);
    expect(clock.scheduledDelays).toEqual([100]);
  });

  test("reload-window route.open refusals share the restart-burst floor and stay invisible", async () => {
    const reloadErrors: Error[] = [
      new SubcError("module_id 'aft' is reloading", "module_reloading"),
      new SubcError("module_id 'aft' is reloading", "module_reloading"),
      new SubcError("module_id 'aft' is reloading", "module_reloading"),
      Object.assign(new SubcError("module supervised but not available", "module_warming"), {
        state: "running",
        enabled: true,
        live: false,
      }),
      new SubcError("connection closed during route.bind relay", "target_unavailable"),
    ];
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "live" }));
    client.routeOpenFailure = () => reloadErrors.shift() ?? null;
    const clock = new FakeClock();
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
      routeRetrySleep: clock.sleep,
    });
    const transport = pool.getBridge(TEST_PROJECT_ROOT);

    const calls = Promise.all([
      transport.toolCall("reload-1", "read", {}),
      transport.toolCall("reload-2", "read", {}),
    ]);
    await settleMicrotasks();
    expect(clock.scheduledWorkCount).toBe(1);
    await clock.advance(100);
    expect(clock.scheduledWorkCount).toBe(1);
    await clock.advance(200);
    expect(clock.scheduledWorkCount).toBe(1);
    await clock.advance(400);

    await expect(calls).resolves.toHaveLength(2);
    expect(client.requests).toHaveLength(2);
    expect(clock.scheduledDelays).toEqual([100, 200, 400]);
  });

  test("reload-window exhaustion surfaces the final route.open error with a locked suffix", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "never" }));
    client.routeOpenFailure = () =>
      new SubcError("module_id 'aft' is reloading", "module_reloading");
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
      routeRetrySleep: async () => undefined,
    });

    let surfaced: unknown;
    try {
      await pool.getBridge(TEST_PROJECT_ROOT).toolCall("reload-exhausted", "read", {});
    } catch (error) {
      surfaced = error;
    }
    expect((surfaced as Error).message).toBe(
      "module_id 'aft' is reloading The AFT daemon module did not return within this call's 30s deadline.",
    );
  });

  test("an in-flight reload retry can succeed after 45s within the caller's deadline", async () => {
    const clock = new FakeClock();
    const client = new FakeClient(async () => envelope({ success: true, text: "live" }));
    const open = client.routeOpen.bind(client);
    let attempts = 0;
    client.routeOpen = async (...args) => {
      if (++attempts === 1) {
        await clock.sleep(44_000);
        throw new SubcError("module_id 'aft' is reloading", "module_reloading");
      }
      await clock.sleep(2_000);
      return open(...args);
    };
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
      clock,
      routeRetrySleep: clock.sleep,
    });
    try {
      const call = pool
        .getBridge(TEST_PROJECT_ROOT)
        .toolCall("slow-retry", "read", {}, { timeoutMs: 60_000 });
      const result = call.catch((error: unknown) => error);
      await settleMicrotasks();
      expect(attempts).toBe(1);
      await clock.advance(44_000);
      await clock.advance(100);
      expect(attempts).toBe(2);
      await clock.advance(900);
      expect(client.requests).toHaveLength(0);
      await clock.advance(1_100);

      expect(await result).toMatchObject({ success: true, text: "live" });
      expect(client.requests[0]?.options?.timeoutMs).toBe(13_900);
    } finally {
      await pool.shutdown();
    }
  });

  test("slow route opens during a reload cannot outlive the caller's deadline", async () => {
    // Each route.open is held by the daemon's bind relay for 2 s. The first two
    // are refused as reloading and the third would bind. subc-client's
    // routeOpen takes no deadline, so this fake takes none either: the
    // transport alone has to stop waiting once the 5 s call budget is spent.
    const OPEN_MS = 2_000;
    const CALL_BUDGET_MS = 5_000;
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "late" }));
    const reloadErrors: Error[] = [
      new SubcError("module_id 'aft' is reloading", "module_reloading"),
      new SubcError("module_id 'aft' is reloading", "module_reloading"),
    ];
    const slowOpen = client.routeOpen.bind(client);
    client.routeOpen = async (target, identity, opts) => {
      await new Promise((resolve) => setTimeout(resolve, OPEN_MS));
      const refusal = reloadErrors.shift();
      if (refusal) throw refusal;
      return slowOpen(target, identity, opts);
    };
    const { pool } = poolWith(client);

    const started = performance.now();
    let surfaced: unknown;
    try {
      await pool
        .getBridge(TEST_PROJECT_ROOT)
        .toolCall("slow-open", "read", {}, { timeoutMs: CALL_BUDGET_MS });
    } catch (error) {
      surfaced = error;
    }
    const elapsed = performance.now() - started;

    // Without the whole-call deadline this resolved at about 3 x 2 s plus the
    // 100 ms and 200 ms retry sleeps, 6.3 s, well past the caller's 5 s.
    expect(surfaced).toBeInstanceOf(SubcError);
    expect((surfaced as { code?: string }).code).toBe("module_reloading");
    expect((surfaced as Error).message).toContain("within this call's 5s deadline");
    expect(elapsed).toBeGreaterThanOrEqual(CALL_BUDGET_MS - 100);
    expect(elapsed).toBeLessThan(CALL_BUDGET_MS + 500);
    expect(client.routeOpens).toHaveLength(0);
    expect(client.requests).toHaveLength(0);
  }, 20_000);

  test("a dying-route GOODBYE surfaces while a fresh reload-window dispatch is absorbed", async () => {
    let releaseDying!: () => void;
    const dyingGate = new Promise<void>((resolve) => {
      releaseDying = resolve;
    });
    let markDyingRequestStarted!: () => void;
    const dyingRequestStarted = new Promise<void>((resolve) => {
      markDyingRequestStarted = resolve;
    });
    const goodbye = new SubcError("route closed by subc (GOODBYE)", "route_closed");
    let requestCalls = 0;
    const client = new FakeClient(async () => {
      requestCalls += 1;
      if (requestCalls === 1) {
        markDyingRequestStarted();
        await dyingGate;
        throw goodbye;
      }
      return envelope({ id: "fresh", success: true, text: "live" });
    });
    const reloadErrors: Error[] = [
      new SubcError("module_id 'aft' is reloading", "module_reloading"),
      Object.assign(new SubcError("module supervised but not available", "target_unavailable"), {
        state: "running",
        enabled: true,
        live: false,
      }),
    ];
    const clock = new FakeClock();
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
      routeRetrySleep: clock.sleep,
    });
    const transport = pool.getBridge(TEST_PROJECT_ROOT);

    const dying = transport.toolCall("dying-route", "write", { filePath: "a", content: "old" });
    await dyingRequestStarted;
    client.routeOpenFailure = () => reloadErrors.shift() ?? null;
    const fresh = transport.toolCall("fresh-route", "write", { filePath: "a", content: "new" });
    await settleMicrotasks();
    expect(clock.scheduledWorkCount).toBe(1);

    releaseDying();
    await expect(dying).rejects.toBe(goodbye);
    expect(client.requests).toHaveLength(1);

    await clock.advance(100);
    await clock.advance(200);
    await expect(fresh).resolves.toMatchObject({ text: "live" });
    expect(client.requests).toHaveLength(2);
  });

  test("unknown-channel resends and reload-window opens share one restart-burst timer", async () => {
    let requestAttempts = 0;
    const client = new FakeClient(async () => {
      requestAttempts += 1;
      if (requestAttempts <= 2) throw new SubcError("unknown channel", "unknown_channel");
      return envelope({ id: "r", success: true, text: "recovered" });
    });
    const reloadErrors: Error[] = [
      new SubcError("module_id 'aft' is reloading", "module_reloading"),
      new SubcError("module_id 'aft' is reloading", "module_reloading"),
    ];
    const clock = new FakeClock();
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
      routeRetrySleep: clock.sleep,
    });
    const transport = pool.getBridge(TEST_PROJECT_ROOT);
    const calls = Promise.all([
      transport.toolCall("interleaved-1", "read", {}),
      transport.toolCall("interleaved-2", "read", {}),
    ]);
    await settleMicrotasks();
    client.routeOpenFailure = () => reloadErrors.shift() ?? null;

    expect(clock.scheduledWorkCount).toBe(1);
    await clock.advance(100);
    expect(clock.scheduledWorkCount).toBe(1);
    await clock.advance(200);

    await expect(calls).resolves.toHaveLength(2);
    expect(client.requests).toHaveLength(4);
    expect(clock.scheduledDelays).toEqual([100, 200]);
  });

  test("outcome-unknown request failures surface without an in-place retry and keep the shared client", async () => {
    // outcome_unknown is the verdict on one call (its deadline can pass while
    // the socket is healthy), so it fails that call only. Neither the route nor
    // shared client may be closed without evidence that it is gone.
    const outcomeUnknown = new SubcCallError(
      "outcome_unknown",
      "connection dropped after the request was queued",
    );
    const client = new FakeClient(async () => {
      throw outcomeUnknown;
    });
    const { pool } = poolWith(client);
    const transport = pool.getBridge(TEST_PROJECT_ROOT);

    await expect(
      transport.toolCall("s", "write", { filePath: "a.txt", content: "ok" }),
    ).rejects.toBe(outcomeUnknown);
    expect(client.routeOpens.length).toBe(1);
    expect(client.requests.length).toBe(1);
    expect(client.closed).toBe(0);
    expect(client.closedRoutes).toEqual([]);
  });

  test("a not-queued write failure (transient, not_sent-equivalent) drops the client", async () => {
    // SubcWriteNotQueuedError is the raw-path analog of `not_sent`: bytes never
    // left the local socket. isConsumerReconnectTransient classifies it transient.
    let calls = 0;
    let madeClients = 0;
    const notQueued = Object.assign(new Error("write not queued"), { code: "EPIPE" });
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        return new FakeClient(async () => {
          calls += 1;
          if (calls === 1) throw notQueued; // EPIPE -> transient
          return envelope({ id: "r", success: true, text: "ok" });
        });
      },
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);
    await expect(t.toolCall("s", "read", {})).rejects.toBe(notQueued);
    await t.toolCall("s", "read", {});
    expect(madeClients).toBe(2);
  });

  test("a plain timeout keeps both the live route and client without retrying the call", async () => {
    // A lost/late response proves neither the route nor the connection dead.
    // Surface the error without retrying; the next call reuses the live carrier.
    let calls = 0;
    let madeClients = 0;
    const client = new FakeClient(async () => {
      calls += 1;
      if (calls === 1)
        throw new SubcError("request on channel 1 timed out after 30000ms", "request_deadline");
      return envelope({ id: "r", success: true, text: "second" });
    });
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        return client;
      },
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    expect(client.closed).toBe(0); // client kept alive
    // The next call reuses the SAME route and client.
    const result = await t.toolCall("s", "edit", {});
    expect(result.text).toBe("second");
    expect(madeClients).toBe(1); // never reconnected
    expect(client.routeOpens.length).toBe(1); // live route retained
    expect(calls).toBe(2); // exactly two underlying requests — no auto-retry
  });

  test("a bash request that hits the client's own deadline after it was sent gets the unknown-outcome guidance", async () => {
    // subc-client rejects a sent request whose reply did not arrive in time
    // with a bare `request_deadline` error. AFT may already be running the
    // command, so a bash caller must be told not to rerun it, exactly as when
    // the connection drops mid-call.
    const deadline = new SubcError(
      "request on local_port=52801 channel 294 corr 7214 timed out after 25000ms",
      "request_deadline",
    );
    let failure: Error = deadline;
    const client = new FakeClient(async () => {
      throw failure;
    });
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
    });
    const transport = pool.getBridge(TEST_PROJECT_ROOT);

    let bashRejection: unknown;
    try {
      await transport.send("bash", { session_id: "s", command: "cargo test" });
    } catch (error) {
      bashRejection = adaptToolError("bash", error);
    }
    expect(client.requests).toHaveLength(1);
    expect(bashRejection).toBe(deadline);
    expect((bashRejection as SubcError).code).toBe("request_deadline");
    const message = (bashRejection as Error).message;
    expect(message).toStartWith("request on local_port=52801 channel 294 corr 7214");
    expect(message).toContain(bashConnectionClosedDisposition());

    // Another tool's deadline keeps its existing error text.
    const readDeadline = new SubcError(
      "request on channel 1 timed out after 30000ms",
      "request_deadline",
    );
    failure = readDeadline;
    let readRejection: unknown;
    try {
      await transport.toolCall("s", "read", {});
    } catch (error) {
      readRejection = adaptToolError("read", error);
    }
    expect((readRejection as Error).message).toBe("request on channel 1 timed out after 30000ms");
  });

  test("a bash route.open that hits the client's deadline was never sent and gets no unknown-outcome guidance", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true }));
    const openDeadline = new SubcError(
      "request on local_port=50123 channel 0 corr 9 timed out after 30000ms",
      "request_deadline",
    );
    client.routeOpenError = openDeadline;
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
    });
    let rejection: unknown;
    try {
      await pool.getBridge(TEST_PROJECT_ROOT).send("bash", { session_id: "s", command: "ls" });
    } catch (error) {
      rejection = adaptToolError("bash", error);
    }
    expect(client.requests).toHaveLength(0);
    expect((rejection as Error).message).not.toContain(bashConnectionClosedDisposition());
  });

  test("a route GOODBYE carrying kind=outcome_unknown KEEPS the client until the classifier reads it", async () => {
    // A module reload closes the route, not the shared connection. The raw
    // client's typed closeReason is the evidence for retiring this carrier.
    // An additional outcome_unknown kind must not turn that into socket death
    // or justify retrying the possibly-executed request.
    let calls = 0;
    let madeClients = 0;
    const goodbye = Object.assign(
      new SubcError("route closed by subc (GOODBYE)", "route_closed", undefined, "reload"),
      {
        kind: "outcome_unknown",
      },
    );
    const client = new FakeClient(async () => {
      calls += 1;
      if (calls === 1) throw goodbye;
      return envelope({ id: "r", success: true, text: "after-restart" });
    });
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        return client;
      },
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    expect(client.closed).toBe(0); // client kept — reading `kind` would make this 1
    const result = await t.toolCall("s", "edit", {});
    expect(result.text).toBe("after-restart");
    expect(madeClients).toBe(1); // never reconnected — reading `kind` would make this 2
    expect(client.routeOpens.length).toBe(2); // route re-opened on the same client
    expect(calls).toBe(2); // no in-place retry: a GOODBYE mid-call is outcome-unknown
  });
});

describe("SubcTransport reply envelope (B-#7)", () => {
  test("synthesizes missing structuredContent.text from a single outer text block", async () => {
    const duplicatedClient = new FakeClient(async () => CAPTURED_FIRST_PARTY_READ_ENVELOPE);
    const { pool: duplicatedPool } = poolWith(duplicatedClient);
    const duplicated = await duplicatedPool
      .getBridge(TEST_PROJECT_ROOT)
      .toolCall("sess-1", "read", { filePath: "fixture.ts" });

    const synthesizedClient = new FakeClient(async () =>
      withoutStructuredText(CAPTURED_FIRST_PARTY_READ_ENVELOPE),
    );
    const { pool: synthesizedPool } = poolWith(synthesizedClient);
    const synthesized = await synthesizedPool
      .getBridge(TEST_PROJECT_ROOT)
      .toolCall("sess-1", "read", { filePath: "fixture.ts" });

    const capturedBytes = new TextEncoder().encode(
      JSON.stringify(CAPTURED_FIRST_PARTY_READ_ENVELOPE.structuredContent),
    );
    expect(new TextEncoder().encode(JSON.stringify(duplicated))).toEqual(capturedBytes);
    expect(new TextEncoder().encode(JSON.stringify(synthesized))).toEqual(capturedBytes);
  });

  test("present structuredContent.text wins without inspecting outer content", async () => {
    const response = {
      ...CAPTURED_FIRST_PARTY_READ_ENVELOPE,
      content: [{ type: "image", data: "not inspected" }],
    };
    const client = new FakeClient(async () => response);
    const { pool } = poolWith(client);

    const result = await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {});

    expect(new TextEncoder().encode(JSON.stringify(result))).toEqual(
      new TextEncoder().encode(
        JSON.stringify(CAPTURED_FIRST_PARTY_READ_ENVELOPE.structuredContent),
      ),
    );
  });

  test.each([
    ["zero blocks", []],
    [
      "multiple blocks",
      [
        { type: "text", text: "first" },
        { type: "text", text: "second" },
      ],
    ],
    ["non-text block", [{ type: "image", data: "not text" }]],
  ])("missing structuredContent.text with %s stays fail-closed", async (_name, content) => {
    const client = new FakeClient(async () => ({
      content,
      isError: false,
      structuredContent: { id: "read-1", success: true },
    }));
    const { pool } = poolWith(client);

    await expect(pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {})).rejects.toThrow(
      "subc tool reply structuredContent lacks a boolean `success` / string `text` (protocol violation)",
    );
  });

  test("a reply missing the structuredContent envelope throws (protocol violation)", async () => {
    // No structuredContent → must NOT be coerced to a silent {success:false}.
    const client = new FakeClient(async () => ({ content: [], isError: false }));
    const { pool } = poolWith(client);
    await expect(pool.getBridge(TEST_PROJECT_ROOT).toolCall("s", "read", {})).rejects.toThrow(
      /structuredContent envelope/,
    );
  });

  test("a structuredContent without boolean success throws (cannot read as success)", async () => {
    const client = new FakeClient(async () => ({
      content: [],
      isError: false,
      structuredContent: { text: "x" }, // success is undefined
    }));
    const { pool } = poolWith(client);
    await expect(pool.getBridge(TEST_PROJECT_ROOT).toolCall("s", "read", {})).rejects.toThrow(
      /boolean `success`/,
    );
  });
});

describe("SubcTransportPool route lifecycle (B-#3/#4/#5)", () => {
  test("R4 #2: a stale non-transient failure does not delete a SUCCESSOR route on the same client", async () => {
    // R1 opens route E (channel 1) and is held. closeSession deletes E. R2 opens a
    // SUCCESSOR E2 (channel 2) on the SAME still-current client. R1 then fails LATE
    // with a non-transient error (client kept). Its catch must delete only ITS OWN
    // entry E — not the successor E2 (the client guard alone passes here; the entry
    // token is what protects E2).
    let releaseR1!: () => void;
    const gate = new Promise<void>((r) => {
      releaseR1 = r;
    });
    let calls = 0;
    const client = new FakeClient(async () => {
      calls += 1;
      if (calls === 1) {
        await gate;
        throw new SubcError("R1 late timeout"); // non-transient → client KEPT
      }
      return envelope({ id: "r", success: true, text: "ok" });
    });
    const { pool } = poolWith(client); // no bg sub → routeOpens count is just tool routes
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    const r1 = t.toolCall("sess-1", "read", {}).catch((e) => e); // opens E (ch 1), held
    await tick();
    await pool.closeSession(TEST_PROJECT_ROOT, "sess-1"); // deletes E, closes ch 1
    const r2 = await t.toolCall("sess-1", "read", {}); // opens successor E2 (ch 2)
    expect(r2.text).toBe("ok");
    const opensAfterR2 = client.routeOpens.length; // 2 (E + E2)

    // R1 fails LATE — must NOT delete E2.
    releaseR1();
    await r1;

    // E2 survives: a follow-up reuses it with NO new routeOpen.
    const r3 = await t.toolCall("sess-1", "read", {});
    expect(r3.text).toBe("ok");
    expect(client.routeOpens.length).toBe(opensAfterR2); // E2 was not deleted
  });

  test("R5 #1: close during ensureClient prevents route open and bg subscription", async () => {
    let releaseConnect!: () => void;
    const connectGate = new Promise<void>((resolve) => {
      releaseConnect = resolve;
    });
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        await connectGate;
        return client;
      },
      onBgEventsNudge: () => undefined,
      bgBackoffSleep: async () => undefined,
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    const call = t.toolCall("sess-1", "read", {});
    await tick();
    await pool.closeSession(TEST_PROJECT_ROOT, "sess-1");
    releaseConnect();

    await expect(call).rejects.toBeInstanceOf(Error);
    expect(client.routeOpens.length).toBe(0);
    expect(client.subscriptions.length).toBe(0);
  });

  test("R5 #2: an old-route success still opens bg subscription after route churn", async () => {
    let releaseR1!: () => void;
    const r1Gate = new Promise<void>((resolve) => {
      releaseR1 = resolve;
    });
    let releaseR3!: () => void;
    const r3Gate = new Promise<void>((resolve) => {
      releaseR3 = resolve;
    });
    const clients: FakeClient[] = [];
    let madeClients = 0;
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        const idx = madeClients;
        let calls = 0;
        const client = new FakeClient(async () => {
          calls += 1;
          if (idx === 1) {
            if (calls === 1) {
              await r1Gate;
              return envelope({ id: "r1", success: true, text: "late success" });
            }
            throw new SocketClosedError("client A died");
          }
          if (calls === 1) {
            await r3Gate;
            return envelope({ id: "r3", success: true, text: "successor success" });
          }
          return envelope({ id: "r", success: true, text: "ok" });
        });
        clients.push(client);
        return client;
      },
      onBgEventsNudge: () => undefined,
      bgBackoffSleep: async () => undefined,
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    const r1 = t.toolCall("sess-1", "read", {});
    await tick();
    await expect(t.toolCall("sess-1", "grep", {})).rejects.toBeInstanceOf(SocketClosedError);
    const r3 = t.toolCall("sess-1", "outline", {});
    await tick();
    expect(madeClients).toBe(2);
    expect(clients[1]?.subscriptions.length).toBe(0);

    releaseR1();
    await r1;
    await tick();
    await tick();

    expect(clients[1]?.subscriptions.length).toBe(1);
    releaseR3();
    await r3;
  });

  test("R5 #3: closeSession closes the old route owner after delayed sub stop", async () => {
    let releaseStop!: () => void;
    const stopGate = new Promise<void>((resolve) => {
      releaseStop = resolve;
    });
    const oldClient = new FakeClient(async (_channel, body) => {
      if ((body as { name?: string }).name === "drop") {
        throw new SocketClosedError("old client died");
      }
      return envelope({ id: "old", success: true, text: "old" });
    });
    oldClient.subscriptionUnsubscribeGate = stopGate;
    const successor = new FakeClient(async () =>
      envelope({ id: "successor", success: true, text: "successor" }),
    );
    successor.nextChannel = 1;
    let madeClients = 0;
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        return madeClients === 1 ? oldClient : successor;
      },
      onBgEventsNudge: () => undefined,
      bgBackoffSleep: async () => undefined,
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    await t.toolCall("sess-1", "read", {});
    await tick();
    expect(oldClient.subscriptions.length).toBe(1);

    const closing = pool.closeSession(TEST_PROJECT_ROOT, "sess-1");
    await tick();
    await expect(
      pool.getBridge(TEST_OTHER_ROOT).toolCall("other", "drop", {}),
    ).rejects.toBeInstanceOf(SocketClosedError);
    await t.toolCall("sess-1", "read", {});
    expect(successor.requests[0]?.channel).toBe(1);

    releaseStop();
    await closing;

    expect(oldClient.closedRoutes).toContain(1);
    expect(successor.closedRoutes).not.toContain(1);
  });

  test("R5 #4: close-induced request failures do not trip the client failure budget", async () => {
    let releaseFailure!: () => void;
    let calls = 0;
    const client = new FakeClient(async () => {
      calls += 1;
      if (calls <= 3) {
        await new Promise<void>((resolve) => {
          releaseFailure = resolve;
        });
        throw new SubcError("route GOODBYE during close");
      }
      return envelope({ id: "r", success: true, text: "survived" });
    });
    let madeClients = 0;
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        return client;
      },
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    for (let i = 0; i < 3; i += 1) {
      const call = t.toolCall("sess-1", "edit", {}).catch((err) => err);
      await tick();
      const closing = pool.closeSession(TEST_PROJECT_ROOT, "sess-1");
      releaseFailure();
      const err = await call;
      await closing;
      expect(err).toBeInstanceOf(SubcError);
    }

    expect(madeClients).toBe(1);
    expect(client.closed).toBe(0);
    const res = await t.toolCall("sess-1", "edit", {});
    expect(res.text).toBe("survived");
    expect(madeClients).toBe(1);
  });

  test("singleflight: concurrent first calls for one identity share ONE routeOpen", async () => {
    let release!: () => void;
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    client.routeOpenGate = new Promise<void>((r) => {
      release = r;
    });
    const { pool } = poolWith(client);
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    const a = t.toolCall("sess-1", "read", {});
    const b = t.toolCall("sess-1", "grep", {});
    release();
    await Promise.all([a, b]);

    // Only ONE routeOpen despite two concurrent first calls (no leaked channel).
    expect(client.routeOpens.length).toBe(1);
    expect(client.requests[0]?.channel).toBe(client.requests[1]?.channel);
  });

  test("tombstone: closeSession during an in-flight routeOpen self-closes the route", async () => {
    let release!: () => void;
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    client.routeOpenGate = new Promise<void>((r) => {
      release = r;
    });
    const { pool } = poolWith(client);
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    const call = t.toolCall("sess-1", "read", {}).catch((e) => e);
    await tick(); // let routeOpen start (now gated)
    const close = pool.closeSession(TEST_PROJECT_ROOT, "sess-1");
    release();
    const [err] = await Promise.all([call, close]);

    // The racing open resolved AFTER teardown → channel closed, not cached, call failed.
    expect(err).toBeInstanceOf(Error);
    expect(client.closedRoutes.length).toBe(1);
  });

  test("R2-T1: a stale opener resolving after closeSession does not delete a newer route", async () => {
    // call A opens (gated) → closeSession tombstones A's entry → call B opens a
    // fresh route → A resolves, self-closes, and must NOT delete B's entry.
    let releaseA!: () => void;
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    client.routeOpenGate = new Promise<void>((r) => {
      releaseA = r;
    });
    const { pool } = poolWith(client);
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    const callA = t.toolCall("sess-1", "read", {}).catch((e) => e);
    await tick(); // A's routeOpen is now gated
    await pool.closeSession(TEST_PROJECT_ROOT, "sess-1"); // Mark route A as reclaimed so its late completion can close only its own channel without affecting the newer route opened by call B.

    // call B (same identity) opens a fresh route and succeeds.
    client.routeOpenGate = null; // B opens immediately
    const resB = await t.toolCall("sess-1", "grep", {});
    expect(resB.success).toBe(true);

    // Now A resolves — it must self-close its own channel and leave B's intact.
    releaseA();
    await callA;

    // B's route is still tracked: a follow-up call reuses it (no new routeOpen).
    const openCountBefore = client.routeOpens.length;
    await t.toolCall("sess-1", "outline", {});
    expect(client.routeOpens.length).toBe(openCountBefore); // B's entry survived
  });

  test("R2-T2: the half-open counter does not carry across client generations", async () => {
    // Client A: 2 non-transient timeouts (counter=2), then a TRANSIENT socket drop
    // (replaces A with B). B's first non-transient timeout must NOT trip the
    // backstop — the counter resets on the client swap, so B is kept and recovers.
    let madeClients = 0;
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        const idx = madeClients;
        let calls = 0;
        return new FakeClient(async () => {
          calls += 1;
          if (idx === 1) {
            // client A: two non-transient timeouts, then a transient socket death
            if (calls <= 2) throw new SubcError("A timed out");
            throw new SocketClosedError("A socket closed"); // transient → drop A
          }
          // client B: first call non-transient timeout, then succeeds
          if (calls === 1) throw new SubcError("B timed out");
          return envelope({ id: "r", success: true, text: "B-ok" });
        });
      },
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    // Two non-transient timeouts on A → counter = 2 (A kept, not yet 3).
    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    expect(madeClients).toBe(1);

    // Third call hits A's transient socket death → A dropped, counter reset.
    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SocketClosedError);

    // B's first call is a non-transient timeout — if the counter had carried A's
    // 2, this would be the 3rd and drop B. It must NOT: B is kept.
    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    expect(madeClients).toBe(2); // still B, not a 3rd client
    // B then succeeds — proving B survived its first failure (no carryover).
    const res = await t.toolCall("s", "edit", {});
    expect(res.text).toBe("B-ok");
    expect(madeClients).toBe(2);
  });

  test("R3: a late failure from a REPLACED client does not corrupt the new client's state", async () => {
    // R1 is in flight on client A (held). A second request transient-fails and
    // drops A; a third installs client B. Then R1 fails LATE on the dead A — its
    // catch must NOT touch B's route cache / failure budget (stale generation).
    let releaseR1!: () => void;
    const r1Gate = new Promise<void>((r) => {
      releaseR1 = r;
    });
    const clients: FakeClient[] = [];
    let madeClients = 0;
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        const idx = madeClients;
        let calls = 0;
        const c = new FakeClient(async () => {
          calls += 1;
          if (idx === 1) {
            if (calls === 1) {
              await r1Gate; // R1 held, then fails late, non-transiently
              throw new SubcError("R1 late timeout");
            }
            throw new SocketClosedError("A dead"); // R2 transient → drops A
          }
          return envelope({ id: "r", success: true, text: "B-ok" }); // client B
        });
        clients.push(c);
        return c;
      },
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    const r1 = t.toolCall("s", "read", {}).catch((e) => e); // in flight on A
    await tick();
    await expect(t.toolCall("s", "read", {})).rejects.toBeInstanceOf(SocketClosedError); // drops A
    const r3 = await t.toolCall("s", "read", {}); // installs + uses B
    expect(r3.text).toBe("B-ok");
    expect(madeClients).toBe(2);
    const bRouteOpensAfterR3 = clients[1]?.routeOpens.length;

    // R1 fails LATE on the dead client A — must be a no-op against B's state.
    releaseR1();
    await r1;

    const r4 = await t.toolCall("s", "read", {});
    expect(r4.text).toBe("B-ok");
    expect(madeClients).toBe(2); // R1's stale failure did NOT drop/replace B
    // B's cached route survived (no extra routeOpen): R1 didn't delete it.
    expect(clients[1]?.routeOpens.length).toBe(bRouteOpensAfterR3);
  });

  test("a transient routeOpen failure drops the client so the next call reconnects", async () => {
    let madeClients = 0;
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        const c = new FakeClient(async () => envelope({ id: "r", success: true, text: "ok" }));
        if (madeClients === 1) c.routeOpenError = new SocketClosedError("dead");
        return c;
      },
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    await expect(t.toolCall("s", "read", {})).rejects.toBeInstanceOf(SocketClosedError);
    const res = await t.toolCall("s", "read", {});
    expect(res.text).toBe("ok");
    expect(madeClients).toBe(2); // dead client dropped on the routeOpen failure
  });

  test("half-open backstop: 3 consecutive non-transient throws plus an unanswered liveness probe force a reconnect", async () => {
    let madeClients = 0;
    let calls = 0;
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        const client = new FakeClient(async () => {
          calls += 1;
          if (calls <= 3) throw new SubcError("timed out", "request_deadline");
          return envelope({ id: "r", success: true, text: "recovered" });
        });
        // A half-open socket answers nothing, the probe included.
        client.catalogList = () => new Promise(() => undefined);
        return client;
      },
      livenessProbeTimeoutMs: 5,
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    // Three non-transient timeouts only start the probe; the client is dropped
    // once the probe's window passes with no reply.
    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    expect(madeClients).toBe(1); // not yet reconnected mid-run
    await new Promise((resolve) => setTimeout(resolve, 20));
    const res = await t.toolCall("s", "edit", {});
    expect(res.text).toBe("recovered");
    expect(madeClients).toBe(2); // the silent probe tripped the reconnect
  });

  test("half-open backstop: a probe that fails with socket death drops the client at once", async () => {
    let madeClients = 0;
    let calls = 0;
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        const client = new FakeClient(async () => {
          calls += 1;
          if (calls <= 3) throw new SubcError("timed out", "request_deadline");
          return envelope({ id: "r", success: true, text: "recovered" });
        });
        client.catalogList = async () => {
          throw new SocketClosedError("subc socket closed");
        };
        return client;
      },
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);
    for (let attempt = 0; attempt < 3; attempt += 1) {
      await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    }
    await tick();
    const res = await t.toolCall("s", "edit", {});
    expect(res.text).toBe("recovered");
    expect(madeClients).toBe(2);
  });

  test("a success between failures resets the half-open counter", async () => {
    let madeClients = 0;
    let calls = 0;
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        return new FakeClient(async () => {
          calls += 1;
          // fail, fail, succeed, fail, fail — never 3 in a row → never reconnects.
          if (calls === 3) return envelope({ id: "r", success: true, text: "ok" });
          throw new SubcError("timed out", "request_deadline");
        });
      },
    });
    const t = pool.getBridge(TEST_PROJECT_ROOT);
    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    await t.toolCall("s", "edit", {}); // success resets the counter
    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    await expect(t.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    expect(madeClients).toBe(1); // run was 2-1-2, never 3 consecutive → no reconnect
  });

  test("shutdown during an in-flight connect closes the late client (no leak)", async () => {
    let release!: (c: FakeClient) => void;
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: () =>
        new Promise<SubcClientLike>((r) => {
          release = r as (c: FakeClient) => void;
        }),
    });

    const call = pool
      .getBridge(TEST_PROJECT_ROOT)
      .toolCall("s", "read", {})
      .catch((e) => e);
    await tick(); // connect now in flight
    await pool.shutdown();
    release(client); // connect resolves AFTER shutdown
    await call;

    expect(client.closed).toBe(1); // the late client was closed, not installed
  });
});

describe("SubcTransport.send", () => {
  test("configure is satisfied locally and never hits the wire", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = poolWith(client);

    const res = await pool
      .getBridge(TEST_PROJECT_ROOT)
      .send("configure", { project_root: TEST_PROJECT_ROOT });
    expect(res.success).toBe(true);
    expect(res.subc_local).toBe(true);
    expect(client.requests.length).toBe(0); // no route request issued
  });

  test("a native command rides the route as {name, arguments} scoped to its session", async () => {
    const client = new FakeClient(async () =>
      envelope({ id: "r", success: true, text: "", bg_completions: [] }),
    );
    const { pool } = poolWith(client);

    await pool
      .getBridge(TEST_PROJECT_ROOT)
      .send("bash_drain_completions", { session_id: "sess-Z" });

    expect(client.routeOpens[0]?.session).toBe("sess-Z");
    expect(client.requests[0]?.body).toEqual({
      name: "bash_drain_completions",
      arguments: { session_id: "sess-Z" },
      preset: "head",
    });
  });
});

describe("SubcTransport bg_events subscription (S3)", () => {
  let previousLogger: Logger | undefined;
  let lifecycleLogs: Array<{ message: string; meta?: LogMeta }>;

  beforeEach(() => {
    previousLogger = getActiveLogger();
    lifecycleLogs = [];
    setActiveLogger({
      log: (message, meta) => lifecycleLogs.push({ message, meta }),
      warn: () => undefined,
      error: () => undefined,
    });
  });

  afterEach(() => {
    setActiveLogger(previousLogger as Logger);
  });

  function bgPool(client: FakeClient): {
    pool: SubcTransportPool;
    nudges: { root: string; session: string }[];
  } {
    const nudges: { root: string; session: string }[] = [];
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
      onBgEventsNudge: (root, session) => nudges.push({ root, session }),
      bgBackoffSleep: async () => undefined, // no real delay in tests
    });
    return { pool, nudges };
  }

  test("opens a dedicated bg subscription on a DISTINCT channel after the first tool call", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = bgPool(client);

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {});
    await tick();

    // Two route.opens: the tool route + the dedicated bg_events route.
    expect(client.routeOpens.length).toBe(2);
    expect(client.subscriptions.length).toBe(1);
    // The bg subscription rides a DIFFERENT channel from the tool request.
    const toolChannel = client.requests[0]?.channel;
    expect(client.subscriptions[0]?.channel).not.toBe(toolChannel);
  });

  test("a nudge AND the initial (re)subscribe both fire onBgEventsNudge (forced-drain trigger)", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool, nudges } = bgPool(client);

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {});
    await tick();
    // Immediate replay nudge on subscribe.
    expect(nudges.length).toBe(1);

    // A wake nudge from the module drives another drain.
    client.subscriptions[0]?.emit();
    expect(nudges.length).toBe(2);
    expect(nudges[1]).toEqual({
      root: pool.getBridge(TEST_PROJECT_ROOT).getCwd(),
      session: "sess-1",
    });
    client.subscriptions[0]?.emit();
    expect(nudges.length).toBe(3);
    expect(lifecycleLogs.filter((entry) => entry.message.includes("nudge received"))).toEqual([
      {
        message: "subc bg_events: nudge received channel=2@2 count=1",
        meta: { sessionId: "sess-1" },
      },
    ]);
  });

  test("falls back to the root/session handler when generation provenance is unavailable", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const nudges: Array<{ root: string; session: string }> = [];
    const refs: unknown[] = [];
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
      onBgEventsNudge: (root, session) => nudges.push({ root, session }),
      onBgEventsNudgeRef: (ref) => refs.push(ref),
      bgBackoffSleep: async () => undefined,
    });

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {});
    await tick();
    // The first tool call triggers a setup replay; assert only the emitted wake below.
    nudges.length = 0;
    client.subscriptions[0]?.emit();

    expect(nudges).toEqual([
      {
        root: pool.getBridge(TEST_PROJECT_ROOT).getCwd(),
        session: "sess-1",
      },
    ]);
    expect(refs).toHaveLength(0);
    expect(lifecycleLogs.map((entry) => entry.message)).toContain(
      `subc bg_events: nudge dispatch fallback=root-session-handler cause=generation-provenance-unavailable root=${pool.getBridge(TEST_PROJECT_ROOT).getCwd()}`,
    );
    await pool.shutdown();
  });

  test("delivers a nudge carried by a superseded record to the current session record", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool, nudges } = bgPool(client);

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {});
    await tick();
    // The first tool call triggers a setup replay; assert only the emitted wake below.
    nudges.length = 0;

    const internals = pool as unknown as {
      sessions: Map<
        string,
        {
          bgSub: { stop(): Promise<void> } | null;
          closed: boolean;
        }
      >;
    };
    const [key, carryingRecord] = [...internals.sessions.entries()][0]!;
    const carryingSubscription = carryingRecord.bgSub;
    const currentRecord = { ...carryingRecord, bgSub: null, closed: false };
    internals.sessions.set(key, currentRecord);

    try {
      client.subscriptions[0]?.emit();

      expect(nudges).toEqual([
        {
          root: pool.getBridge(TEST_PROJECT_ROOT).getCwd(),
          session: "sess-1",
        },
      ]);
      expect(lifecycleLogs.map((entry) => entry.message)).toContain(
        `subc bg_events: nudge forwarding cause=superseded-carrying-record root=${pool.getBridge(TEST_PROJECT_ROOT).getCwd()}`,
      );
    } finally {
      await carryingSubscription?.stop();
      await pool.shutdown();
    }
  });

  test("logs subc-client epoch-guard drops while a quiet subscription remains open", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => client,
      onBgEventsNudge: () => undefined,
      bgBackoffSleep: async () => undefined,
      bgDispatchProbeIntervalMs: 1,
    });

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("epoch-drop", "read", {});
    await tick();
    client.droppedIngressFrames = 2;
    await new Promise((resolve) => setTimeout(resolve, 5));

    expect(lifecycleLogs.map((entry) => entry.message)).toContain(
      "subc bg_events: client ingress epoch drops scope=client observed_while_channel=2@2 delta=2 total=2",
    );
    await pool.shutdown();
  });

  test("is idempotent — one subscription per session even across many tool calls", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = bgPool(client);
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    await t.toolCall("sess-1", "read", {});
    await tick();
    await t.toolCall("sess-1", "grep", {});
    await t.toolCall("sess-1", "edit", {});
    await tick();

    expect(client.subscriptions.length).toBe(1); // never re-subscribed for the same session
  });

  test("R4 #1: a late success after closeSession does NOT resurrect the bg subscription", async () => {
    // A tool call is in flight; closeSession tears down the session mid-flight; the
    // request then succeeds LATE. Its success path must NOT re-open a bg_events
    // subscription for the just-closed session (zombie route + nudges + leak).
    let releaseReq!: () => void;
    const gate = new Promise<void>((r) => {
      releaseReq = r;
    });
    let calls = 0;
    const client = new FakeClient(async () => {
      calls += 1;
      if (calls === 1) await gate; // first tool call held in flight
      return envelope({ id: "r", success: true, text: "" });
    });
    const { pool } = bgPool(client);
    const t = pool.getBridge(TEST_PROJECT_ROOT);

    const inflight = t.toolCall("sess-1", "read", {}); // held on `gate`
    await tick();
    expect(client.subscriptions.length).toBe(0); // not subscribed yet (reply pending)

    // Close the session WHILE the request is in flight.
    await pool.closeSession(TEST_PROJECT_ROOT, "sess-1");

    // Now let the held request succeed LATE.
    releaseReq();
    await inflight;
    await tick();

    // The late success must NOT have created a subscription for the closed session.
    expect(client.subscriptions.length).toBe(0);
  });

  test("INDEPENDENT reconnect: a dropped subscription resubscribes + re-drains with NO tool call (idle-stranding fix)", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool, nudges } = bgPool(client);

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {});
    await tick();
    expect(nudges.length).toBe(1); // initial subscribe replay
    const firstSub = client.subscriptions[0];

    // Socket drop — NO tool call follows (idle agent). The loop must resubscribe.
    firstSub?.drop();
    await tick();
    await tick();

    expect(client.subscriptions.length).toBe(2); // resubscribed independently
    // The resubscribe fired another forced-drain replay (recovers a completion
    // that landed while disconnected).
    expect(nudges.length).toBe(2);
    expect(lifecycleLogs.map((entry) => entry.message)).toContain(
      "subc bg_events: stream error channel=2@2 error=Error: subscription dropped",
    );
    expect(lifecycleLogs.map((entry) => entry.message)).toContain(
      "subc bg_events: reconnect attempt=1",
    );
    expect(lifecycleLogs.map((entry) => entry.message)).toContain(
      "subc bg_events: reconnect success attempt=1 channel=3@3",
    );
  });

  test("B-#1: a TRANSIENT subscription drop replaces the dead client before resubscribe", async () => {
    // Two clients from the factory; the bg loop must drop the dead one and
    // reconnect, not resubscribe forever onto the same dead socket (idle-stranding).
    const clients: FakeClient[] = [];
    let madeClients = 0;
    const nudges: { root: string; session: string }[] = [];
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        madeClients += 1;
        const c = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
        clients.push(c);
        return c;
      },
      onBgEventsNudge: (root, session) => nudges.push({ root, session }),
      bgBackoffSleep: async () => undefined,
    });

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {});
    await tick();
    expect(madeClients).toBe(1);

    // Dead-connection drop (transient): the bg loop must drop client #1 and
    // reconnect via a fresh client #2, then resubscribe there.
    clients[0]?.subscriptions[0]?.dropTransient();
    await tick();
    await tick();

    expect(madeClients).toBe(2); // reconnected, not stranded on the dead client
    expect(clients[1]?.subscriptions.length).toBe(1); // resubscribed on the new client
  });

  test("a locally closed shared client is evicted before tool traffic and bg resubscribe", async () => {
    let releaseReconnect!: () => void;
    const reconnectGate = new Promise<void>((resolve) => {
      releaseReconnect = resolve;
    });
    const clients: FakeClient[] = [];
    let connects = 0;
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        connects += 1;
        const client = new FakeClient(async () =>
          envelope({ id: "r", success: true, text: `client-${connects}` }),
        );
        clients.push(client);
        return client;
      },
      onBgEventsNudge: () => undefined,
      bgBackoffSleep: async () => reconnectGate,
    });
    const transport = pool.getBridge(TEST_PROJECT_ROOT);

    await transport.toolCall("sess-closed", "read", {});
    await tick();
    expect(clients[0]?.subscriptions).toHaveLength(1);

    clients[0]?.close();
    await tick();
    expect(connects).toBe(1);

    const result = await transport.toolCall("sess-closed", "read", {});
    expect(result.text).toBe("client-2");
    expect(connects).toBe(2);

    releaseReconnect();
    await tick();
    await tick();
    expect(clients[1]?.subscriptions).toHaveLength(1);
    await pool.shutdown();
  });

  test("B-#2: the dedicated bg route is closed on the drop→resubscribe path (no leak)", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = bgPool(client);

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {});
    await tick();
    const firstBgChannel = client.subscriptions[0]?.channel;

    client.subscriptions[0]?.drop(); // non-transient: keep client, re-open route
    await tick();
    await tick();

    // The first bg route was closed (finally), and a new one opened.
    expect(client.closedRoutes).toContain(firstBgChannel);
    expect(client.subscriptions.length).toBe(2);
  });

  test("provider StreamEnd resubscribes and logs lifecycle while the session remains live", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = bgPool(client);

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {});
    await tick();
    expect(lifecycleLogs.filter((entry) => entry.message.startsWith("subc bg_events:"))[0]).toEqual(
      {
        message: "subc bg_events: subscription open channel=2@2",
        meta: { sessionId: "sess-1" },
      },
    );

    client.subscriptions[0]?.end();
    await tick();
    await tick();

    expect(client.subscriptions.length).toBe(2);
    expect(
      lifecycleLogs
        .filter((entry) => entry.message.startsWith("subc bg_events:"))
        .map((entry) => entry.message),
    ).toEqual([
      "subc bg_events: subscription open channel=2@2",
      "subc bg_events: stream ended channel=2@2",
      "subc bg_events: reconnect attempt=1",
      "subc bg_events: reconnect success attempt=1 channel=3@3",
    ]);
  });

  test("restart burst shares one bg retry schedule and staggers route opens after reconnect", async () => {
    const sessionCount = 9;
    const clock = new FakeClock();
    const clients: FakeClient[] = [];
    let connectAttempts = 0;
    let acceptingConnections = false;
    let finishReconnect!: () => void;
    const reconnect = new Promise<void>((resolve) => {
      finishReconnect = resolve;
    });
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      clock,
      connect: async () => {
        if (++connectAttempts > 1) {
          if (!acceptingConnections) throw new SocketClosedError("daemon is restarting");
          await reconnect;
        }
        const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
        clients.push(client);
        return client;
      },
      onBgEventsNudge: () => undefined,
    });
    const transport = pool.getBridge(TEST_PROJECT_ROOT);

    try {
      await Promise.all(
        Array.from({ length: sessionCount }, (_, index) =>
          transport.toolCall(`restart-${index}`, "read", {}),
        ),
      );
      await settleMicrotasks();

      const firstClient = clients[0]!;
      expect(firstClient.ingressListenerCount).toBe(sessionCount);
      clock.scheduledDelays.length = 0;
      firstClient.close();
      await settleMicrotasks();
      expect(firstClient.ingressListenerCount).toBe(0);
      expect(clock.scheduledWorkCount).toBe(1);

      for (const delay of [100, 200, 400, 800, 1_600, 2_000, 2_000]) {
        await clock.advance(delay);
        expect(clock.scheduledWorkCount).toBe(1);
      }
      expect(connectAttempts).toBe(8);
      expect(clock.scheduledDelays).toEqual([100, 200, 400, 800, 1_600, 2_000, 2_000, 2_000]);

      acceptingConnections = true;
      await clock.advance(2_000);
      // A slow shared connect must not release all the route opens when it settles.
      await clock.advance(500);
      expect(connectAttempts).toBe(9);
      await pool.closeSession(TEST_PROJECT_ROOT, "restart-0");
      finishReconnect();
      await settleMicrotasks();

      const recoveredClient = clients[1]!;
      expect(recoveredClient.routeOpens).toHaveLength(4);
      expect(clock.scheduledWorkCount).toBe(1);
      await clock.advance(19);
      expect(recoveredClient.routeOpens).toHaveLength(4);
      await clock.advance(21);
      expect(recoveredClient.routeOpens).toHaveLength(sessionCount - 1);
      expect(recoveredClient.routeOpens.map(({ session }) => session)).not.toContain("restart-0");
      expect(recoveredClient.ingressListenerCount).toBe(sessionCount - 1);
      expect(clock.scheduledWorkCount).toBe(0);

      await pool.shutdown();
      expect(recoveredClient.ingressListenerCount).toBe(0);
    } finally {
      finishReconnect();
      await pool.shutdown();
    }
  });

  test("closeSession stops the subscription and closes both routes", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = bgPool(client);

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {});
    await tick();
    await pool.closeSession(TEST_PROJECT_ROOT, "sess-1");

    expect(client.subscriptions[0]?.unsubscribed).toBe(1);
    // Both the bg route and the tool route were closed.
    expect(client.closedRoutes.length).toBe(2);
    expect(lifecycleLogs.map((entry) => entry.message)).toContain(
      "subc bg_events: reconnect gave-up attempt=0 reason=stopped",
    );
  });

  test("no bg subscription is opened when onBgEventsNudge is not configured", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = poolWith(client); // no onBgEventsNudge

    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("sess-1", "read", {});
    await tick();

    expect(client.subscriptions.length).toBe(0);
    expect(client.routeOpens.length).toBe(1); // tool route only
  });
});

describe("SubcTransportPool lifecycle", () => {
  test("getActiveBridgeForRoot returns null before connect, a transport after", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = poolWith(client);

    expect(pool.getActiveBridgeForRoot(TEST_PROJECT_ROOT)).toBeNull();
    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("s", "read", {});
    expect(pool.getActiveBridgeForRoot(TEST_PROJECT_ROOT)).not.toBeNull();
  });

  test("shutdown closes the client and rejects further calls", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = poolWith(client);
    await pool.getBridge(TEST_PROJECT_ROOT).toolCall("s", "read", {});

    await pool.shutdown();
    expect(client.closed).toBe(1);
    await expect(
      pool.getBridge(TEST_PROJECT_ROOT).toolCall("s", "read", {}),
    ).rejects.toBeInstanceOf(SubcCallError);
  });

  test("setConfigureOverride and replaceBinary are no-ops over subc", async () => {
    const client = new FakeClient(async () => envelope({ id: "r", success: true, text: "" }));
    const { pool } = poolWith(client);
    expect(() => pool.setConfigureOverride("k", "v")).not.toThrow();
    await expect(pool.replaceBinary("/new/path")).resolves.toBe("/new/path");
  });
});

describe("subc AbortSignal transport", () => {
  test("retires the scoped route and rejects promptly, closing only when its request settles", async () => {
    let markRequestStarted!: () => void;
    const requestStarted = new Promise<void>((resolve) => {
      markRequestStarted = resolve;
    });
    const replies: Array<(reply: unknown) => void> = [];
    const client = new FakeClient(async () => {
      markRequestStarted();
      return new Promise((resolve) => replies.push(resolve));
    });
    const transport = poolWith(client);
    const { pool } = transport;
    const controller = new AbortController();
    const request = pool.getBridge(TEST_PROJECT_ROOT).toolCall(
      "session-abort",
      "aft_search",
      { query: "needle" },
      {
        abortSignal: controller.signal,
      },
    );

    await requestStarted;
    controller.abort();

    await expect(request).rejects.toMatchObject({ name: "AbortError" });
    expect(client.closedRoutes).toEqual([]);
    controller.abort();
    await tick();
    expect(client.closedRoutes).toEqual([]);
    replies.shift()!(envelope({ success: true }));
    await tick();
    expect(client.closedRoutes).toEqual([1]);

    for (const expectedRoute of [2, 3]) {
      const nextController = new AbortController();
      const nextRequest = pool.getBridge(TEST_PROJECT_ROOT).toolCall(
        "session-abort",
        "aft_search",
        { query: "needle" },
        {
          abortSignal: nextController.signal,
        },
      );
      await tick();
      nextController.abort();
      await expect(nextRequest).rejects.toMatchObject({ name: "AbortError" });
      expect(client.closedRoutes).not.toContain(expectedRoute);
      replies.shift()!(envelope({ success: true }));
      await tick();
      expect(client.closedRoutes.at(-1)).toBe(expectedRoute);
    }
    expect(transport.connects).toBe(1);

    await pool.shutdown();
  });

  test("cancels one caller during route admission without cancelling its sibling", async () => {
    let release!: () => void;
    const client = new FakeClient(async () => envelope({ success: true, text: "sibling" }));
    client.routeOpenGate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const { pool } = poolWith(client);
    const transport = pool.getBridge(TEST_PROJECT_ROOT);
    const controller = new AbortController();
    const aborted = transport
      .toolCall("session-abort-open", "read", {}, { abortSignal: controller.signal })
      .catch((error: unknown) => error);
    const sibling = transport.toolCall("session-abort-open", "read", {});

    try {
      await tick();
      expect(client.routeOpens).toHaveLength(1);
      controller.abort();
      const outcome = await Promise.race([
        aborted,
        new Promise<string>((resolve) => setTimeout(() => resolve("still pending"), 20)),
      ]);
      expect(outcome).toMatchObject({ name: "AbortError" });
      expect(client.requests).toHaveLength(0);
      expect(client.closedRoutes).toEqual([]);

      release();
      await expect(sibling).resolves.toMatchObject({ text: "sibling" });
      expect(client.requests).toHaveLength(1);
    } finally {
      release();
      await Promise.allSettled([aborted, sibling]);
      await pool.shutdown();
    }
  });

  test("does not dispatch a Rust call when the signal is already aborted", async () => {
    const client = new FakeClient(async () => envelope({ success: true, text: "unexpected" }));
    const { pool } = poolWith(client);
    const controller = new AbortController();
    controller.abort();

    await expect(
      pool
        .getBridge(TEST_PROJECT_ROOT)
        .send("aft_search", { query: "needle" }, { abortSignal: controller.signal }),
    ).rejects.toMatchObject({ name: "AbortError" });
    expect(client.requests).toHaveLength(0);
    expect(client.routeOpens).toHaveLength(0);
    expect(client.closedRoutes).toEqual([]);

    await pool.shutdown();
  });
});

describe("SubcTransportPool shared connection vs per-route failures", () => {
  let previousLogger: Logger | undefined;
  let logs: string[];

  beforeEach(() => {
    previousLogger = getActiveLogger();
    logs = [];
    setActiveLogger({
      log: (message) => logs.push(message),
      warn: (message) => logs.push(message),
      error: (message) => logs.push(message),
    });
  });

  afterEach(() => {
    setActiveLogger(previousLogger as Logger);
  });

  /** A pool whose factory mints a fresh client per connect, with bg streams enabled. */
  function sharedPool(
    onRequest: (clientIndex: number, calls: number) => Promise<unknown>,
    configure: (client: FakeClient) => void = () => undefined,
    livenessProbeTimeoutMs?: number,
  ): { pool: SubcTransportPool; clients: FakeClient[] } {
    const clients: FakeClient[] = [];
    const pool = new SubcTransportPool({
      connectionFile: "/tmp/fake",
      harness: "opencode",
      connect: async () => {
        const index = clients.length + 1;
        let calls = 0;
        const client = new FakeClient(async () => {
          calls += 1;
          return onRequest(index, calls);
        });
        configure(client);
        clients.push(client);
        return client;
      },
      onBgEventsNudge: () => undefined,
      bgBackoffSleep: async () => undefined,
      livenessProbeTimeoutMs,
    });
    return { pool, clients };
  }

  const liveReply = async (clientIndex: number): Promise<unknown> =>
    envelope({ id: "r", success: true, text: `client-${clientIndex}` });

  test.each([
    [
      "outcome_unknown (managed deadline, no drop observed)",
      () =>
        new SubcCallError(
          "outcome_unknown",
          "managed call deadline exceeded after request bytes were queued to the local socket; no terminal response was observed; outcome unknown",
          "deadline_exceeded_no_drop_observed",
        ),
    ],
    [
      "not_sent (route closed during open)",
      () =>
        new SubcCallError(
          "not_sent",
          "route was closed before route.open completed",
          "route_closed",
        ),
    ],
    [
      "raw route.open deadline",
      () =>
        new SubcError(
          "request on local_port=50123 channel 0 corr 9 timed out after 30000ms",
          "request_deadline",
        ),
    ],
    [
      "route.bind cap refusal",
      () =>
        new SubcError(
          "module_id 'aft' already has 16 route.bind relays in flight; retry after one settles",
          "route_bind_capacity",
        ),
    ],
  ])("a %s on one session's route.open leaves every other route and bg stream on the shared client", async (_name, makeError) => {
    const { pool, clients } = sharedPool(liveReply);
    const transport = pool.getBridge(TEST_PROJECT_ROOT);
    await transport.toolCall("holder-a", "read", {});
    await transport.toolCall("holder-b", "read", {});
    await tick();
    const client = clients[0]!;
    expect(client.subscriptions).toHaveLength(2);
    const opensBefore = client.routeOpens.length;

    const slowOpen = makeError();
    client.routeOpenError = slowOpen;
    await expect(transport.toolCall("slow", "read", {})).rejects.toBe(slowOpen);
    await tick();
    await tick();

    // No reconnect: the shared client and both held bg streams are untouched.
    expect(clients).toHaveLength(1);
    expect(client.closed).toBe(0);
    expect(client.subscriptions).toHaveLength(2);
    expect(client.subscriptions.map((sub) => sub.unsubscribed)).toEqual([0, 0]);
    expect(logs.some((line) => line.includes("dropping shared client"))).toBe(false);

    // The holders keep their cached routes (only the slow session's attempt was added).
    await transport.toolCall("holder-a", "read", {});
    await transport.toolCall("holder-b", "read", {});
    expect(client.routeOpens.length).toBe(opensBefore + 1);

    // The slow session retries on its own, on the same client.
    const retried = await transport.toolCall("slow", "read", {});
    expect(retried.text).toBe("client-1");
    expect(clients).toHaveLength(1);
    await pool.shutdown();
  });

  test.each([
    "empty",
    "stopped",
    "running",
    "legacy",
  ])("per-call timeouts keep the shared client when the liveness probe answers with a %s catalog", async (catalog) => {
    let probes = 0;
    const { pool, clients } = sharedPool(
      async (clientIndex, calls) => {
        // Call 1 (holder) succeeds; calls 2-4 (three different sessions) time out.
        if (calls >= 2 && calls <= 4) {
          throw new SubcError(
            `request on channel ${calls} corr 1 timed out after 5000ms`,
            "request_deadline",
          );
        }
        return liveReply(clientIndex);
      },
      (client) => {
        client.catalogList = async () => {
          probes += 1;
          if (catalog === "empty") return [];
          const entry = { module_id: "aft", roles: [{ role: "tool_provider" }], control_ops: [] };
          return [catalog === "legacy" ? entry : { ...entry, state: catalog }];
        };
      },
    );
    const transport = pool.getBridge(TEST_PROJECT_ROOT);
    await transport.toolCall("holder", "read", {});
    await tick();
    for (const session of ["slow-1", "slow-2", "slow-3"]) {
      await expect(transport.toolCall(session, "read", {})).rejects.toBeInstanceOf(SubcError);
    }
    await tick();
    await tick();

    expect(probes).toBe(1);
    expect(clients).toHaveLength(1);
    expect(clients[0]?.closed).toBe(0);
    expect(clients[0]?.subscriptions.map((sub) => sub.unsubscribed)).toEqual([0]);
    expect(logs).toContain(
      "subc pool: keeping shared client after 3 consecutive unanswered calls; last request failed with SubcError/request_deadline; the connection answered",
    );
    const result = await transport.toolCall("slow-1", "read", {});
    expect(result.text).toBe("client-1");
    expect(clients).toHaveLength(1);
    await pool.shutdown();
  });

  test("a real socket death drops the client, logs the cause, and reconnects every session", async () => {
    let socketDead = false;
    const { pool, clients } = sharedPool(async (clientIndex) => {
      if (clientIndex === 1 && socketDead) {
        throw new SocketClosedError("subc socket closed: read ECONNRESET");
      }
      return liveReply(clientIndex);
    });
    const transport = pool.getBridge(TEST_PROJECT_ROOT);
    await transport.toolCall("sess-a", "read", {});
    await transport.toolCall("sess-b", "read", {});
    await tick();
    expect(clients[0]?.subscriptions).toHaveLength(2);

    socketDead = true;
    await expect(transport.toolCall("sess-a", "read", {})).rejects.toBeInstanceOf(
      SocketClosedError,
    );
    await tick();
    await tick();

    expect(clients[0]?.closed).toBe(1);
    expect(clients).toHaveLength(2);
    // Both sessions' bg streams resubscribed on the replacement client.
    expect(clients[1]?.subscriptions).toHaveLength(2);
    const [dropLine, ...otherDrops] = logs.filter((line) =>
      line.includes("dropping shared client"),
    );
    expect(otherDrops).toEqual([]);
    expect(dropLine).toBe(
      'subc pool: dropping shared client cause=SocketClosedError trigger=request session=sess-a route=1@1 sessions=2 routes=4 message="subc socket closed: read ECONNRESET"',
    );

    // Session b had a route on the dead client; its next call opens one on the new client.
    const opensOnNew = clients[1]?.routeOpens.length ?? 0;
    const result = await transport.toolCall("sess-b", "read", {});
    expect(result.text).toBe("client-2");
    expect(clients[1]?.routeOpens.length).toBe(opensOnNew + 1);
    await pool.shutdown();
  });

  test("a silent liveness probe after a run of unanswered calls drops the client and names the probe", async () => {
    const { pool, clients } = sharedPool(
      async (clientIndex, calls) => {
        if (clientIndex === 1 && calls <= 3) {
          throw new SubcError(
            "request on channel 1 corr 1 timed out after 5000ms",
            "request_deadline",
          );
        }
        return liveReply(clientIndex);
      },
      (client) => {
        client.catalogList = () => new Promise(() => undefined);
      },
      5,
    );
    const transport = pool.getBridge(TEST_PROJECT_ROOT);
    for (let attempt = 0; attempt < 3; attempt += 1) {
      await expect(transport.toolCall("s", "edit", {})).rejects.toBeInstanceOf(SubcError);
    }
    expect(clients[0]?.closed).toBe(0);
    await new Promise((resolve) => setTimeout(resolve, 20));

    expect(clients[0]?.closed).toBe(1);
    expect(logs.filter((line) => line.includes("dropping shared client"))).toEqual([
      'subc pool: dropping shared client cause=SubcLivenessProbeTimeoutError/liveness_probe_timeout trigger=liveness probe session=s route=1@1 sessions=1 routes=1 after 3 consecutive unanswered calls; last request failed with SubcError/request_deadline message="no reply to a channel-0 catalog.list probe within 5ms"',
    ]);
    const result = await transport.toolCall("s", "edit", {});
    expect(result.text).toBe("client-2");
    await pool.shutdown();
  });

  test("a reply on the connection during the probe window outweighs a probe that timed out", async () => {
    const { pool, clients } = sharedPool(
      async (clientIndex, calls) => {
        if (clientIndex === 1 && calls >= 2 && calls <= 4) {
          throw new SubcError(
            "request on channel 1 corr 1 timed out after 5000ms",
            "request_deadline",
          );
        }
        return liveReply(clientIndex);
      },
      (client) => {
        // The probe queues behind other channel-0 work and misses its window.
        client.catalogList = () => new Promise(() => undefined);
      },
      15,
    );
    const transport = pool.getBridge(TEST_PROJECT_ROOT);
    await transport.toolCall("holder", "read", {});
    for (const session of ["slow-1", "slow-2", "slow-3"]) {
      await expect(transport.toolCall(session, "read", {})).rejects.toBeInstanceOf(SubcError);
    }
    // Another session's call is answered while the probe is still waiting.
    await transport.toolCall("holder", "read", {});
    await new Promise((resolve) => setTimeout(resolve, 40));

    expect(clients).toHaveLength(1);
    expect(clients[0]?.closed).toBe(0);
    expect(logs.some((line) => line.includes("dropping shared client"))).toBe(false);
    await pool.shutdown();
  });
});

test("throwing provenance nudge callback does not suppress the legacy callback", async () => {
  let delivered = 0;
  const client = new FakeClient(async () => envelope({ success: true, text: "live" }));
  const pool = new SubcTransportPool({
    connectionFile: "/fake",
    harness: "pi",
    connect: async () => client,
    demandCheck: () => true,
    reapingEnabled: true,
    onBgEventsNudgeRef: () => {
      throw new Error("host callback failed");
    },
    onBgEventsNudge: () => {
      delivered++;
    },
  });
  try {
    await pool.getBridge(TEST_PROJECT_ROOT).send("ping", { session_id: "s" });
    await settleMicrotasks();
    const before = delivered;
    client.subscriptions[0].emit();
    expect(delivered).toBe(before + 1);
  } finally {
    await pool.shutdown();
  }
});

test("deadline suffix wraps shared SDK errors without changing their metadata", () => {
  const detail = { reason: "reload" };
  const original = new SubcError("refused", "module_reloading", detail);
  const wrapped = __withDeadlineSuffixForTests(original, "; deadline") as SubcError & {
    cause?: unknown;
  };
  expect(original.message).toBe("refused");
  expect(wrapped).not.toBe(original);
  expect(wrapped.message).toBe("refused; deadline");
  expect(wrapped.code).toBe("module_reloading");
  expect(wrapped.detail).toBe(detail);
  expect(wrapped.cause).toBe(original);
  const managed = new SubcCallError("refused", "managed", "module_reloading", original);
  const next = __withDeadlineSuffixForTests(managed, "; deadline") as SubcCallError;
  expect(next.kind).toBe(managed.kind);
  expect(next.detail).toBe(detail);
  expect(managed.message).toBe("managed");
});

test("session detach deletes its nudge log state without scanning other sessions", async () => {
  const client = new FakeClient(async () => envelope({ success: true, text: "live" }));
  const pool = new SubcTransportPool({
    connectionFile: "/fake",
    harness: "pi",
    connect: async () => client,
  });
  try {
    const bridge = pool.getBridge(TEST_PROJECT_ROOT);
    for (const session of ["s1", "s2"]) await bridge.send("ping", { session_id: session });
    const internals = pool as any;
    for (const record of internals.sessions.values())
      internals.logNudgeDelivery("drop", record, "test nudge");
    let scans = 0;
    const logs = internals.nudgeDeliveryLogState;
    const keys = logs.keys.bind(logs);
    logs.keys = () => {
      scans++;
      return keys();
    };
    await pool.closeSession(TEST_PROJECT_ROOT, "s1");
    expect(scans).toBe(0);
    expect(logs.size).toBe(1);
    await pool.closeSession(TEST_PROJECT_ROOT, "s2");
    expect(logs.size).toBe(0);
  } finally {
    await pool.shutdown();
  }
});

test("per-match ACK of the last terminal watch releases the finished task carrier", async () => {
  let registered = 0;
  let acknowledged = 0;
  const client = new FakeClient(async (_channel, rawBody) => {
    const body = rawBody as { name: string; arguments: { matches?: unknown[] } };
    if (body.name === "bash_status")
      return envelope({ success: true, text: "terminal", task_id: "task", status: "completed" });
    if (body.name === "bash_notify")
      return envelope({ success: true, text: "", watch_id: `watch-${++registered}` });
    if (body.name === "bash_ack_completions")
      return envelope({
        success: true,
        text: "",
        acked_task_ids: [],
        acked_matches: body.arguments.matches?.map((match) => ({
          ...(match as object),
          watch_removed: true,
          task_settled: ++acknowledged === 2,
        })),
      });
    return envelope({ success: true, text: "", bg_completions: [], pending_matches: [] });
  });
  const pool = new SubcTransportPool({
    connectionFile: "/fake",
    harness: "opencode",
    connect: async () => client,
    onBgEventsNudge: () => {},
  });
  try {
    pool.observeSessionStart(TEST_PROJECT_ROOT, "fresh");
    const bridge = pool.getBridge(TEST_PROJECT_ROOT);
    await bridge.send("bash_status", { session_id: "fresh", task_id: "task" });
    for (let i = 0; i < 2; i++)
      await bridge.send("bash_notify", { session_id: "fresh", task_id: "task", pattern: "READY" });
    await settleMicrotasks();
    for (let i = 1; i <= 2; i++) {
      await bridge.send("bash_ack_completions", {
        session_id: "fresh",
        matches: [{ task_id: "task", watch_id: `watch-${i}`, match_offset: 0 }],
      });
      await pool.reapIdleSessions(Date.now() + 16 * 60_000);
      expect(pool.__retainedSessionCountsForTests().sessions).toBe(i === 1 ? 1 : 0);
    }
  } finally {
    await pool.shutdown();
  }
});

import { ManualClock } from "./test-utils/manual-clock.js";
