/// <reference path="../bun-test.d.ts" />

import { expect, test } from "bun:test";

import { classifyBinaryFailure } from "../lib/binary-install.js";

test("a proxy that refuses the download counts as a network failure", () => {
  const line =
    "Failed to download AFT binary: The proxy http://proxy.test:8080 from the environment variables refused the connection to this server (403).";
  const { cause, message } = classifyBinaryFailure("v1.2.3", [line]);
  expect(cause).toBe("network");
  expect(message).toContain(line);
});
