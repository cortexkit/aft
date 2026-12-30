import { expect, test } from "bun:test";
import { NdjsonClient } from "../ndjson";

test("matches a flat response to its request and ignores unrelated frames", async () => {
  const client = new NdjsonClient(`${import.meta.dir}/fake-aft`, import.meta.dir);
  try {
    for (const [id, command] of [["1", "configure"], ["2", "grep"]]) {
      expect(await client.send(command!, { project_root: "/test/project" }, 2000)).toEqual({
        id, success: true, command, root: "/test/project",
      });
    }
  } finally {
    await client.close();
  }
});

test("reports a timeout if the process never replies to the request", async () => {
  const client = new NdjsonClient(`${import.meta.dir}/fake-aft`, import.meta.dir);
  try {
    await expect(client.send("no_reply", {}, 500)).rejects.toThrow("AFT request timed out: no_reply");
  } finally {
    await client.close();
  }
});
