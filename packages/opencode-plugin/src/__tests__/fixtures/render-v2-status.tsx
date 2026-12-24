/** @jsxImportSource @opentui/solid */

import assert from "node:assert/strict";
import { testRender } from "@opentui/solid";
import { createSignal } from "solid-js";
import { setupV2Tui } from "../../tui/v2.tsx";

type Handler = (event: { data: { sessionID?: string } }) => void | Promise<void>;
type Claim = { append: string; render(input: { sessionID?: string }): unknown };
type Options = { location: unknown; signal?: AbortSignal };
type Read = {
  input: unknown;
  options: Options;
  reply(errors: number): void;
  busy(): void;
  reject(): void;
  resolveFailure(): void;
};

async function mount(name: string) {
  const [location, setLocation] = createSignal({ directory: "/project", workspaceID: name });
  const [footer, setFooter] = createSignal<string | undefined>("one");
  const [sidebar, setSidebar] = createSignal<string | undefined>();
  const slots = new Map<string, Claim>();
  const listeners = new Map<string, Set<Handler>>();
  const reads: Read[] = [];
  const started = Promise.withResolvers<void>();
  let aborts = 0;
  const rpc = {
    getStatus(input: unknown, options: Options) {
      // Record cancellation but deliberately let the response arrive out of order.
      options.signal?.addEventListener("abort", () => aborts++);
      const { promise, resolve, reject } = Promise.withResolvers<Record<string, unknown>>();
      reads.push({
        input,
        options,
        reply: (errors) =>
          resolve({ cache_role: "main", status_bar: { errors, warnings: 0, todos: 0 } }),
        busy: () =>
          resolve({
            cache_role: "main",
            search_index: { status: "ready", files: 43 },
            status_bar: null,
            status_bar_values: {
              diagnostics: "pending",
              diagnostics_reason: "lsp_manager_busy",
              errors: null,
              warnings: null,
              todos: 7,
            },
          }),
        reject: () => reject(new Error("server reloading")),
        resolveFailure: () => resolve({ success: false, message: "transport unavailable" }),
      });
      started.resolve();
      return promise;
    },
    events: {
      on(name: string, handler: Handler) {
        const set = listeners.get(name) ?? new Set<Handler>();
        listeners.set(name, set);
        set.add(handler);
        return () => set.delete(handler);
      },
    },
  };
  const cleanup = await setupV2Tui({
    get location() {
      return { ...location() }; // A new LocationRef need not mean a new Location.
    },
    client: { rpc: () => rpc },
    ui: {
      dialog: { async alert() {} },
      slot(claim: Claim) {
        slots.set(claim.append, claim);
        return () => slots.delete(claim.append);
      },
    },
  } as never);
  const input = (id: () => string | undefined) => ({
    get sessionID() {
      return id();
    },
  });
  const view = await testRender(
    () => (
      <box flexDirection="column">
        {slots.get("prompt.footer.status")!.render(input(footer)) as never}
        {sidebar() && (slots.get("sidebar.content")!.render(input(sidebar)) as never)}
      </box>
    ),
    { width: 50, height: 32 },
  );
  await started.promise; // The footer has read its preferences and mounted.

  return {
    setLocation,
    setFooter,
    setSidebar,
    cleanup,
    reads,
    listeners,
    destroy: () => view.renderer.destroy(),
    emit(name: string, sessionID?: string) {
      return Promise.all([...(listeners.get(name) ?? [])].map((fn) => fn({ data: { sessionID } })));
    },
    next(sessionID = "one") {
      assert.equal(reads.length, 1, "expected exactly one new read");
      const read = reads.shift()!;
      assert.deepEqual(read.input, { sessionID, passive: true });
      assert.deepEqual(read.options.location, location());
      assert.equal(read.options.signal?.aborted, false);
      return read;
    },
    counts(subscriptions: number, aborted: number) {
      assert.equal(listeners.get("statusInvalidated")?.size, subscriptions);
      assert.equal(listeners.get("indexProgress")?.size, subscriptions);
      assert.equal(aborts, aborted);
      assert.equal(reads.length, 0, "unexpected additional read");
    },
    async frame(footerErrors?: number, sidebarErrors?: number) {
      await new Promise<void>((resolve) => setImmediate(resolve));
      await view.renderOnce();
      const text = view.captureCharFrame();
      assert.equal(/AFT E(\d+) W0/.exec(text)?.[1], footerErrors?.toString(), text);
      assert.equal(/Errors\s+(\d+)/.exec(text)?.[1], sidebarErrors?.toString(), text);
      return text;
    },
  };
}

const a = await mount("A");
const b = await mount("B");
function burst() {
  for (let i = 0; i < 100; i++) {
    void a.emit("statusInvalidated", "one");
    void a.emit("indexProgress");
  }
}

try {
  const first = a.next();
  b.next().reply(20);
  a.setSidebar("one");
  a.setLocation({ directory: "/project", workspaceID: "A" });
  burst();
  a.counts(1, 0);
  first.reply(1);
  await a.frame(1, 1); // Do not starve the UI while new invalidations arrive.
  for (const failure of ["reject", "resolveFailure"] as const) {
    const trailing = a.next();
    burst();
    a.counts(1, 0);
    trailing[failure]();
    await a.frame(1, 1);
  }
  a.next().busy();
  const busy = await a.frame(1, 1);
  assert.match(busy, /AFT E1 W0 \| T7/);
  assert.match(busy, /Warnings\s+0\b/);
  assert.match(busy, /TODOs\s+7\b/);
  assert.match(busy, /Files\s+43\b/);
  await a.emit("statusInvalidated", "one");
  a.next().reply(2);
  await a.frame(2, 2);
  a.setSidebar(undefined);
  a.setSidebar("one");
  await a.frame(2, 2); // A late reader shares the settled snapshot, too.
  await a.emit("indexProgress", "other");
  a.counts(1, 0);

  burst();
  const old = a.next();
  a.setSidebar("two");
  const other = a.next("two");
  a.counts(2, 0); // The footer still owns the old read.
  a.setFooter("two");
  a.counts(1, 1);
  await a.frame();
  other.busy();
  assert.match(await a.frame(), /AFT E\? W\? \| T7/); // No counts from session one.
  await a.emit("statusInvalidated", "two");
  const retry = a.next("two");
  a.setFooter("one");
  a.next().reply(3);
  retry.reply(4);
  await a.frame(3, 4);
  old.reply(99);
  await a.frame(3, 4);
  a.counts(2, 1); // No trailing work for the abandoned "one".

  await a.emit("indexProgress", "two");
  const unmounted = a.next("two");
  a.setSidebar(undefined);
  a.counts(1, 2); // The last reader of "two" left; "one" stays live.
  unmounted.reply(96);
  await a.frame(3);
  burst();
  const previousLocation = a.next();
  a.setLocation({ directory: "/project", workspaceID: "C" });
  const current = a.next();
  await a.frame();
  previousLocation.reply(98);
  await a.frame();
  a.counts(1, 3);
  const dialog = a.emit("showStatusDialog", "one");
  const explicit = a.reads.shift()!;
  assert.deepEqual(explicit.input, { sessionID: "one" });
  assert.deepEqual(explicit.options, { location: { directory: "/project", workspaceID: "C" } });
  explicit.reply(5);
  await dialog;
  await a.frame();
  burst();
  a.cleanup();
  current.reply(97);
  await a.frame();
  a.counts(0, 4);
  for (const set of a.listeners.values()) assert.equal(set.size, 0);
  await b.frame(20);
  b.counts(1, 0);
  b.setLocation({ directory: "/other", workspaceID: "B" });
  await b.frame();
  b.next().busy();
  assert.match(await b.frame(), /AFT E\? W\? \| T7/); // No counts from the old Location.
  await b.emit("statusInvalidated", "one");
  b.next().reply(21);
  await b.frame(21);
  b.setFooter(undefined);
  assert.deepEqual(b.reads.shift()?.input, { passive: true });
  await b.frame();
  process.stdout.write("status checks passed");
} finally {
  a.destroy();
  b.cleanup();
  b.destroy();
}
