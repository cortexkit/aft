import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { bootV2Host, toolResult, until } from "./v2-host.js";

const binary = process.env.AFT_V2_HOST_BINARY;
const version = binary && spawnSync(binary, ["--version"], { encoding: "utf8" }).stdout?.trim();
const release = /^(?:opencode v)?2\.(\d+)\.(\d+)$/.exec(version || "");
const supported =
  release && (Number(release[1]) > 4 || (Number(release[1]) === 4 && Number(release[2]) >= 4));

// The function is inert: no Git executable, credential helper or remote is used.
const command = "git() { printf 'fixture ran\\n' > shell-fixture-ran; }; eval 'git push'";

for (const fixture of [
  { label: "no-managed-rule", resource: undefined, prompt: false },
  { label: "managed-shell-deny", resource: "shell:git push*", prompt: true },
  { label: "managed-wildcard-limit", resource: "*git push*", prompt: false },
]) {
  test.skipIf(!supported)(
    `OpenCode native opaque shell policy: ${fixture.label}`,
    async () => {
      const host = await bootV2Host(binary!, {
        label: fixture.label,
        removeBuiltins: true,
        userAftConfig: { sandbox: { profile: { head: "off" } } },
        files:
          fixture.resource === undefined
            ? undefined
            : {
                "opencode.json": JSON.stringify({
                  policies: [{ action: "tool.use", effect: "deny", resource: fixture.resource }],
                }),
              },
        script: {
          probe: {
            name: "shell",
            arguments: { command, description: "Check the shell permission" },
          },
        },
      });
      try {
        const session = await host.newSession(fixture.label);
        const turn = host.turn(session.id, "probe");
        void turn.catch(() => {});
        let requests = await host.client.permission.list({ sessionID: session.id });
        await until("the shell prompt or tool result", async () => {
          requests = await host.client.permission.list({ sessionID: session.id });
          return requests.length > 0 || toolResult(host.requests, command) !== undefined;
        });
        expect(host.issued).toEqual([command]);
        const ran = () =>
          readFile(join(host.project, "shell-fixture-ran"), "utf8").catch(() => undefined);
        if (fixture.prompt) {
          expect(requests).toMatchObject([
            { action: "shell", resources: ["*"], metadata: { reason: "", required: true } },
          ]);
          expect(await ran()).toBeUndefined();
          const request = requests[0];
          if (!request) throw new Error("did not receive the shell permission request");
          await host.client.permission.reply({
            sessionID: session.id,
            requestID: request.id,
            reply: "reject",
          });
          await turn;
          expect(await ran()).toBeUndefined();
        } else {
          expect(requests).toEqual([]);
          await turn;
          expect(await ran()).toBe("fixture ran\n");
        }
      } finally {
        await host.stop();
      }
    },
    90_000,
  );
}
