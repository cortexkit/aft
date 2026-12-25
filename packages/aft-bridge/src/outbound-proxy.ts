/**
 * Which proxy a connection to the internet takes.
 *
 * The same rule as in AFT's Rust side (the crate `cortexkit-tls`, module
 * `proxy`): the environment first, then the network settings of macOS or
 * Windows. `NO_PROXY` always counts. This computer, private addresses written
 * as numbers and `.local` names always go direct, and names are never resolved
 * to find out where they lead.
 *
 * The plugins need it in TypeScript too, because they download AFT's binary.
 */

import { isIP } from "node:net";
import { join } from "node:path";

import { execFile } from "./child-process.js";

export interface OutboundProxy {
  /** `unsupported`: a proxy is set that can't be used. Connections have to fail then. */
  kind: "http" | "https" | "socks5" | "unsupported";
  host: string;
  port: number;
  /** Name and password, decoded. Never log them. */
  signIn?: { name: string; password: string };
  source: "variables" | "system";
}

type Scheme = "http" | "https";
type Exception = { fits: (target: Target) => boolean; scheme?: Scheme; port?: number };
type Target = { scheme: Scheme; host: string; port: number; family: number };

export interface SystemProxySettings {
  proxies: Partial<Record<Scheme, OutboundProxy>>;
  exceptions: Exception[];
}

/** Everything outside of this module that the choice depends on. Tests replace it. */
export interface ProxySources {
  env: NodeJS.ProcessEnv;
  /** `null` where the computer has no such settings or they can't be read. */
  system: () => Promise<SystemProxySettings | null>;
}

const DEFAULT_PORT = { http: 80, https: 443, socks5: 1080, unsupported: 0 } as const;

const PRIVATE_ADDRESSES = [
  "0.0.0.0/32",
  "10.0.0.0/8",
  "127.0.0.0/8",
  "169.254.0.0/16",
  "172.16.0.0/12",
  "192.168.0.0/16",
  "::/128",
  "::1/128",
  "fe80::/10",
  "fc00::/7",
].map((text) => readNetwork(text) as Network);

/** The proxy for `url`, or `null` for a direct connection. */
export async function proxyFor(
  url: URL,
  sources: ProxySources = processSources,
): Promise<OutboundProxy | null> {
  const scheme: Scheme = url.protocol === "http:" ? "http" : "https";
  const host = url.hostname
    .replace(/^\[|\]$/g, "")
    .replace(/\.$/, "")
    .toLowerCase();
  const port = Number(url.port) || DEFAULT_PORT[scheme];
  const target: Target = { scheme, host, port, family: isIP(host) };
  if (isAlwaysDirect(target)) return null;

  const first = (...names: string[]) =>
    names.map((name) => sources.env[name]).find((v) => v?.trim());
  if (isExcepted(readExceptions(first("NO_PROXY", "no_proxy") ?? "", "variable"), target)) {
    return null;
  }
  const variable =
    scheme === "http"
      ? first("HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy")
      : first("HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy");
  if (variable) return parseProxy(variable, "http", "variables");

  const system = await sources.system();
  if (!system || isExcepted(system.exceptions, target)) return null;
  return system.proxies[scheme] ?? null;
}

/** Kind, host and port, without name and password: for logs and errors. */
export function proxyLabel(proxy: OutboundProxy): string {
  if (!proxy.host) return "(an address that can't be understood)";
  const place = `${bracketed(proxy.host)}${proxy.port ? `:${proxy.port}` : ""}`;
  if (proxy.kind === "unsupported") return `${place} (of an unsupported kind)`;
  return `${proxy.kind}://${place}`;
}

/** An IPv6 address needs brackets before a port. */
export function bracketed(host: string): string {
  return host.includes(":") ? `[${host}]` : host;
}

function isAlwaysDirect({ host, family }: Target): boolean {
  if (family) return PRIVATE_ADDRESSES.some((network) => isInNetwork(host, network));
  return host === "localhost" || host.endsWith(".localhost") || host.endsWith(".local");
}

/** Reads `[scheme://][name[:password]@]host[:port]`. */
export function parseProxy(
  value: string,
  defaultKind: "http" | "socks5",
  source: OutboundProxy["source"],
): OutboundProxy {
  const [, scheme, afterScheme] = /^(?:([^/:]*):\/\/)?(.*)$/s.exec(value.trim()) ?? [];
  const kinds: Record<string, OutboundProxy["kind"]> = {
    http: "http",
    https: "https",
    socks: "socks5",
    socks5: "socks5",
    socks5h: "socks5",
  };
  const kind = scheme === undefined ? defaultKind : (kinds[scheme.toLowerCase()] ?? "unsupported");
  // The last sign, because people forget to encode one in a password.
  const at = afterScheme.lastIndexOf("@");
  const place = splitPort(afterScheme.slice(at + 1).split(/[/?#]/)[0]);
  if (!place || !isHost(place.host)) return { kind: "unsupported", host: "", port: 0, source };
  const proxy: OutboundProxy = {
    kind,
    host: place.host,
    port: place.port ?? DEFAULT_PORT[kind],
    source,
  };
  if (at > 0 && source === "variables") {
    const [name, ...password] = afterScheme.slice(0, at).split(":");
    proxy.signIn = { name: decode(name), password: decode(password.join(":")) };
  }
  return proxy;
}

function decode(text: string): string {
  try {
    return decodeURIComponent(text);
  } catch {
    // A percent sign that nobody encoded.
    return text;
  }
}

function isHost(host: string): boolean {
  return /^[a-z0-9._-]{1,255}$/i.test(host) || isIP(host) === 6;
}

/** Splits `host[:port]`, where an IPv6 host has brackets if a port follows it. */
function splitPort(place: string): { host: string; port?: number } | null {
  const [, inBrackets, plain, digits] = /^(?:\[(.*)\]|([^:]*))(?::(.*))?$/.exec(place) ?? [];
  const host = inBrackets ?? plain;
  // More than one colon and no brackets: an IPv6 address without a port.
  if (host === undefined || (inBrackets === undefined && digits?.includes(":"))) {
    return { host: place };
  }
  if (!digits) return { host };
  const port = /^\d+$/.test(digits) ? Number(digits) : 0;
  return port > 0 && port < 65536 ? { host, port } : null;
}

/**
 * Reads a list of servers that don't take the proxy. In `NO_PROXY` a name
 * includes the names below it, as in curl. In the computer's settings it means
 * this name only, and one that starts with a dot the names below it.
 */
export function readExceptions(list: string, from: "variable" | "system"): Exception[] {
  return list
    .toLowerCase()
    .split(/[,;\s]+/)
    .filter(Boolean)
    .flatMap((part): Exception[] => {
      const [, scheme, rest] = /^(?:([^/:]*):\/\/)?(.*)$/.exec(part) ?? [];
      if (scheme !== undefined && scheme !== "http" && scheme !== "https") return [];
      const text = rest.replace(/\/$/, "");
      const network = readNetwork(text);
      if (network) return [{ fits: (t) => t.family > 0 && isInNetwork(t.host, network), scheme }];
      const place = splitPort(text);
      const host = place?.host.replace(/\.$/, "");
      if (!place || !host) return [];
      return [{ fits: fitsHost(host, from), scheme, port: place.port }];
    });
}

function fitsHost(host: string, from: "variable" | "system"): Exception["fits"] {
  const family = isIP(host);
  if (family) {
    const network = readNetwork(`${host}/${family === 4 ? 32 : 128}`) as Network;
    return (target) => target.family > 0 && isInNetwork(target.host, network);
  }
  if (host === "<local>") return isSimpleName;
  if (host.includes("*") || (from === "system" && host.startsWith("."))) {
    const pattern = host.startsWith(".") ? `*${host}` : host;
    const parts = pattern.split("*").map((part) => part.replace(/[.+?^${}()|[\]\\]/g, "\\$&"));
    const regex = new RegExp(`^${parts.join(".*")}$`, "s");
    return (target) => regex.test(target.host);
  }
  if (from === "system") return (target) => target.host === host;
  const domain = host.replace(/^\./, "");
  return ({ family, host }) => !family && (host === domain || host.endsWith(`.${domain}`));
}

function isSimpleName(target: Target): boolean {
  return !target.family && !target.host.includes(".");
}

function isExcepted(exceptions: Exception[], target: Target): boolean {
  return exceptions.some(
    ({ fits, scheme, port }) =>
      (scheme === undefined || scheme === target.scheme) &&
      (port === undefined || port === target.port) &&
      fits(target),
  );
}

/** The first `bits` of an address, which is kept as a number of 32 or 128 bits. */
type Network = { address: bigint; size: number; bits: number };

/** Reads `address/bits`. macOS shortens IPv4 addresses here: `169.254/16`. */
function readNetwork(text: string): Network | null {
  const [, address, digits] = /^\[?([0-9a-f.:]+)\]?\/(\d{1,3})$/i.exec(text) ?? [];
  if (address === undefined) return null;
  const parts = address.split(".").length;
  const full = address.includes(":") ? address : address + ".0".repeat(Math.max(0, 4 - parts));
  const number = addressNumber(full);
  const bits = Number(digits);
  return number && bits <= number.size ? { ...number, bits } : null;
}

function isInNetwork(host: string, { address, size, bits }: Network): boolean {
  const number = addressNumber(host);
  if (number?.size !== size) return false;
  const rest = BigInt(size - bits);
  return number.address >> rest === address >> rest;
}

function addressNumber(host: string): { address: bigint; size: number } | null {
  const text = host.split("%")[0];
  const family = isIP(text);
  if (!family) return null;
  const ofV4 = (v4: string) => v4.split(".").reduce((n, part) => n * 256n + BigInt(part), 0n);
  if (family === 4) return { address: ofV4(text), size: 32 };
  // The URL parser writes every IPv6 address in one form, without an IPv4 part.
  const hex = new URL(`http://[${text}]/`).hostname.slice(1, -1);
  const [front, back] = hex.split("::").map((side) => (side ? side.split(":") : []));
  const zeros = back ? Array<string>(8 - front.length - back.length).fill("0") : [];
  const groups = [...front, ...zeros, ...(back ?? [])];
  const address = groups.reduce((n, group) => n * 65536n + BigInt(`0x${group}`), 0n);
  // An IPv4 address inside of an IPv6 one, `::ffff:10.0.0.1`.
  if (address >> 32n === 0xffffn) return { address: address & 0xffffffffn, size: 32 };
  return { address, size: 128 };
}

/** The settings that `scutil --proxy` prints on macOS. */
export function parseMacSettings(text: string): SystemProxySettings {
  const value = (key: string) => new RegExp(`^\\s*${key} : (.*)$`, "m").exec(text)?.[1].trim();
  const proxy = (key: string, kind: "http" | "socks5") => {
    const host = value(`${key}Enable`) === "1" && value(`${key}Proxy`);
    if (!host) return undefined;
    const port = value(`${key}Port`);
    return parseProxy(bracketed(host) + (port ? `:${port}` : ""), kind, "system");
  };
  const list = /ExceptionsList : <array> \{([^}]*)\}/.exec(text)?.[1] ?? "";
  const names = [...list.matchAll(/^\s*\d+ : (.*)$/gm)].map((match) => match[1]);
  if (value("ExcludeSimpleHostnames") === "1") names.push("<local>");
  // As on macOS itself, the SOCKS proxy is only for connections without one of their own.
  const socks = proxy("SOCKS", "socks5");
  return {
    proxies: { http: proxy("HTTP", "http") ?? socks, https: proxy("HTTPS", "http") ?? socks },
    exceptions: readExceptions(names.join(","), "system"),
  };
}

const WINDOWS_SETTINGS = "Microsoft\\Windows\\CurrentVersion\\Internet Settings";

/**
 * The proxy settings of Windows. Each account has its own, unless a policy says that
 * all accounts share those of the computer. `query` gives what `reg query` prints for
 * a key, and rejects if there is no such key.
 */
export async function readWindowsSettings(
  query: (key: string) => Promise<string>,
): Promise<SystemProxySettings> {
  const policy = await query(`HKLM\\Software\\Policies\\${WINDOWS_SETTINGS}`).catch(() => "");
  const perAccount = registryValue(policy, "ProxySettingsPerUser");
  const isShared = perAccount !== "" && Number(perAccount) === 0;
  const root = isShared ? "HKLM" : "HKCU";
  return parseWindowsSettings(await query(`${root}\\Software\\${WINDOWS_SETTINGS}`));
}

function registryValue(text: string, name: string): string {
  return new RegExp(`^\\s*${name}\\s+REG_\\w+\\s+(.*)$`, "im").exec(text)?.[1].trim() ?? "";
}

/** The settings that `reg query` prints for the key that holds them. */
export function parseWindowsSettings(text: string): SystemProxySettings {
  const value = (name: string) => registryValue(text, name);
  if (Number(value("ProxyEnable")) !== 1) return { proxies: {}, exceptions: [] };
  // One proxy for everything, or one for each kind: `http=a:80;https=b:80;socks=c:1080`.
  const found: Record<string, OutboundProxy> = {};
  for (const entry of value("ProxyServer")
    .split(/[;\s]+/)
    .filter(Boolean)) {
    const [, kind, address] = /^(?:(\w+)=)?(.*)$/.exec(entry) ?? [];
    if (!address) continue;
    const name = kind?.toLowerCase() ?? "all";
    found[name] ??= parseProxy(address, name === "socks" ? "socks5" : "http", "system");
  }
  const other = found.all ?? found.socks;
  return {
    proxies: { http: found.http ?? other, https: found.https ?? other },
    exceptions: readExceptions(value("ProxyOverride"), "system"),
  };
}

const READ_LIMIT_MS = 3_000;
const FRESH_MS = 30_000;

/** Prints the settings, or rejects. */
function readSystemText(file: string, args: string[], signal: AbortSignal): Promise<string> {
  return new Promise((resolve, reject) => {
    execFile(file, args, { signal, encoding: "utf8" }, (error, stdout) => {
      if (error) reject(error);
      else resolve(String(stdout));
    });
  });
}

async function readSystemSettings(): Promise<SystemProxySettings | null> {
  const signal = AbortSignal.timeout(READ_LIMIT_MS);
  if (process.platform === "darwin") {
    return parseMacSettings(await readSystemText("/usr/sbin/scutil", ["--proxy"], signal));
  }
  if (process.platform === "win32") {
    const reg = join(process.env.SystemRoot ?? "C:\\Windows", "System32", "reg.exe");
    // The 64-bit view, because Windows shows a 32-bit program other keys below HKLM.
    return readWindowsSettings((key) => readSystemText(reg, ["query", key, "/reg:64"], signal));
  }
  return null;
}

/** The last settings that could be read. After a failed reading they stay. */
let known: SystemProxySettings | null = null;
let readAt = Number.NEGATIVE_INFINITY;
let reading: Promise<void> | null = null;

const processSources: ProxySources = {
  env: process.env,
  system: async () => {
    if (performance.now() - readAt > FRESH_MS) {
      // Connections that need it at the same time share one reading.
      reading ??= readSystemSettings()
        .then(
          (settings) => {
            known = settings;
          },
          () => {},
        )
        .finally(() => {
          readAt = performance.now();
          reading = null;
        });
      await reading;
    }
    return known;
  },
};
