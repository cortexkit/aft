/// <reference path="../bun-test.d.ts" />

import { describe, expect, test } from "bun:test";

import {
  type OutboundProxy,
  type ProxySources,
  parseMacSettings,
  parseWindowsSettings,
  proxyFor,
  proxyLabel,
  readWindowsSettings,
  type SystemProxySettings,
} from "../outbound-proxy.js";

async function choice(
  url: string,
  env: Record<string, string>,
  system: SystemProxySettings | null = null,
): Promise<string | null> {
  const sources: ProxySources = { env, system: async () => system };
  const proxy = await proxyFor(new URL(url), sources);
  return proxy && proxyLabel(proxy);
}

const SYSTEM = parseMacSettings(`<dictionary> {
  ExceptionsList : <array> {
    0 : *.corp.test
    1 : 203.0/16
    2 : only-this.test
  }
  ExcludeSimpleHostnames : 1
  HTTPEnable : 1
  HTTPPort : 3128
  HTTPProxy : web.test
  HTTPSEnable : 0
  HTTPSProxy : off.test
  SOCKSEnable : 1
  SOCKSPort : 1081
  SOCKSProxy : socks.test
}
`);

describe("proxyFor", () => {
  test("each kind of connection takes its own variable first", async () => {
    const env = { HTTP_PROXY: "a.test:1", https_proxy: "http://b.test:2", ALL_PROXY: "c.test:3" };
    expect(await choice("http://x.test/", env)).toBe("http://a.test:1");
    expect(await choice("https://x.test/", env)).toBe("http://b.test:2");
    expect(await choice("https://x.test/", { ALL_PROXY: "socks5h://c.test" })).toBe(
      "socks5://c.test:1080",
    );
    expect(await choice("https://x.test/", { HTTPS_PROXY: " ", https_proxy: "d.test" })).toBe(
      "http://d.test:80",
    );
    expect(await choice("https://x.test/", { HTTP_PROXY: "a.test:1" })).toBeNull();
    // HTTPS still takes the computer's proxy when only the other variable is set.
    expect(await choice("https://x.test/", { HTTP_PROXY: "a.test:1" }, SYSTEM)).toBe(
      "socks5://socks.test:1081",
    );
  });

  test("this computer and private addresses go direct", async () => {
    const env = { ALL_PROXY: "p.test:1" };
    const direct = [
      "localhost",
      "a.localhost",
      "127.0.0.1",
      "10.1.2.3",
      "172.31.0.1",
      "192.168.1.1",
      "169.254.1.1",
      "[::1]",
      "[fe80::1]",
      "[fd00::1]",
      "[::ffff:10.0.0.1]",
      "printer.local",
      "printer.local.",
    ];
    for (const host of direct)
      expect([host, await choice(`http://${host}/`, env)]).toEqual([host, null]);
    for (const host of ["172.32.0.1", "11.0.0.1", "[2001:db8::1]", "local.test", "intranet"]) {
      expect([host, await choice(`http://${host}/`, env)]).toEqual([host, "http://p.test:1"]);
    }
  });

  test("NO_PROXY leaves servers out", async () => {
    const env = {
      ALL_PROXY: "p.test:1",
      NO_PROXY: "corp.test, .dot.test *.below.test 203.0.113.0/24;port.test:8443,2001:db8::/32",
    };
    const direct = [
      "https://corp.test/",
      "https://a.corp.test/",
      "https://dot.test/",
      "https://a.below.test/",
      "https://203.0.113.7/",
      "https://port.test:8443/",
      "https://[2001:db8::7]/",
    ];
    for (const url of direct) expect([url, await choice(url, env)]).toEqual([url, null]);
    const proxied = [
      "https://notcorp.test/",
      "https://below.test/",
      "https://203.0.114.7/",
      "https://port.test/",
    ];
    for (const url of proxied)
      expect([url, await choice(url, env)]).toEqual([url, "http://p.test:1"]);
    expect(await choice("https://x.test/", { NO_PROXY: "*" }, SYSTEM)).toBeNull();
  });

  test("the settings of macOS", async () => {
    expect(await choice("http://x.test/", {}, SYSTEM)).toBe("http://web.test:3128");
    expect(await choice("https://x.test/", {}, SYSTEM)).toBe("socks5://socks.test:1081");
    for (const host of ["a.corp.test", "203.0.9.9", "only-this.test", "intranet"]) {
      expect([host, await choice(`http://${host}/`, {}, SYSTEM)]).toEqual([host, null]);
    }
    expect(await choice("http://a.only-this.test/", {}, SYSTEM)).toBe("http://web.test:3128");
  });

  test("the settings of Windows", async () => {
    const registry = (server: string, enabled = "0x1") =>
      parseWindowsSettings(
        [
          "",
          "HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings",
          `    ProxyEnable    REG_DWORD    ${enabled}`,
          `    ProxyServer    REG_SZ    ${server}`,
          "    ProxyOverride    REG_SZ    *.corp.test;<local>",
          "",
        ].join("\r\n"),
      );
    const all = registry("web.test:8080");
    expect(await choice("https://x.test/", {}, all)).toBe("http://web.test:8080");
    expect(await choice("https://a.corp.test/", {}, all)).toBeNull();
    expect(await choice("https://intranet/", {}, all)).toBeNull();
    const each = registry("http=a.test:1;https=b.test:2;socks=c.test:3");
    expect(await choice("http://x.test/", {}, each)).toBe("http://a.test:1");
    expect(await choice("https://x.test/", {}, each)).toBe("http://b.test:2");
    expect(await choice("https://x.test/", {}, registry("web.test:8080", "0x0"))).toBeNull();
    expect(await choice("https://x.test/", {}, parseWindowsSettings(""))).toBeNull();
  });

  test("a policy of Windows can set one proxy for all accounts", async () => {
    const settings = (server: string) =>
      `\r\n    ProxyEnable    REG_DWORD    0x1\r\n    ProxyServer    REG_SZ    ${server}\r\n`;
    const chosen = async (policy: string | null) => {
      const system = await readWindowsSettings(async (key) => {
        if (key.startsWith("HKLM\\Software\\Policies\\")) {
          if (policy === null) throw new Error("no such key");
          return `\r\n    ProxySettingsPerUser    REG_DWORD    ${policy}\r\n`;
        }
        return settings(key.startsWith("HKLM\\") ? "computer.test:1" : "account.test:2");
      });
      return choice("https://x.test/", {}, system);
    };
    expect(await chosen("0x0")).toBe("http://computer.test:1");
    expect(await chosen("0x1")).toBe("http://account.test:2");
    expect(await chosen(null)).toBe("http://account.test:2");
  });

  test("a setting that can't be used isn't left out, and a password isn't shown", async () => {
    const get = (value: string) =>
      proxyFor(new URL("https://x.test/"), {
        env: { HTTPS_PROXY: value },
        system: async () => null,
      }) as Promise<OutboundProxy>;
    for (const value of ["socks4://p.test:1", "http://p.test:port", "http://", "http://a b/"]) {
      expect([value, (await get(value)).kind]).toEqual([value, "unsupported"]);
    }
    const proxy = await get("http://na%40me:pass@wo%3Ard@p.test:8080/");
    expect(proxy.signIn).toEqual({ name: "na@me", password: "pass@wo:rd" });
    expect(proxyLabel(proxy)).toBe("http://p.test:8080");
  });
});
