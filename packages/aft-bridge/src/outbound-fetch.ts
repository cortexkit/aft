/**
 * `fetch` for AFT's own connections, through the proxy that the computer's
 * network needs.
 *
 * The built-in `fetch` differs between the programs that load the plugins: Bun
 * reads the proxy variables, but sends connections to this computer through the
 * proxy too, and Node ignores the variables. Neither knows the settings of
 * macOS or Windows. So the choice is made here, and a connection through a proxy
 * is opened here.
 *
 * If the proxy fails, the request fails. Never add a direct attempt after it:
 * that would send traffic past what the network's owner has set.
 */

import * as http from "node:http";
import * as https from "node:https";
import { connect as connectTcp, isIP, type Socket } from "node:net";
import { type Duplex, pipeline, Readable } from "node:stream";
import { connect as connectTls } from "node:tls";
import { createBrotliDecompress, createGunzip, createInflate } from "node:zlib";

import {
  bracketed,
  type OutboundProxy,
  type ProxySources,
  proxyFor,
  proxyLabel,
} from "./outbound-proxy.js";

const MAX_REDIRECTS = 20;

export interface OutboundRequest {
  method?: string;
  headers?: Record<string, string>;
  body?: string;
  signal?: AbortSignal;
}

/** Like `fetch`, which follows redirects. Every redirect makes its own choice of a proxy. */
export async function outboundFetch(
  address: string,
  request: OutboundRequest = {},
  sources?: ProxySources,
): Promise<Response> {
  let url = new URL(address);
  let headers = request.headers;
  for (let redirects = 0; ; redirects++) {
    const proxy = await proxyFor(url, sources);
    request.signal?.throwIfAborted();
    const init = { ...request, headers, redirect: "manual" } as const;
    const response = proxy
      ? await throughProxy(url, init, proxy)
      : // Without this, Bun would take the proxy from the environment here, where
        // the choice was a direct connection. Node ignores it.
        await fetch(url.href, { ...init, proxy: false } as RequestInit);
    const location = response.headers.get("location");
    if (![301, 302, 303, 307, 308].includes(response.status) || !location) return response;
    if (request.body !== undefined || redirects === MAX_REDIRECTS) {
      await response.body?.cancel();
      throw new TypeError("unexpected redirect");
    }
    await response.body?.cancel();
    const next = new URL(location, url);
    if (next.protocol !== "https:" && next.protocol !== "http:") {
      throw new TypeError("unexpected redirect");
    }
    if (next.origin !== url.origin) headers = withoutSignIn(headers);
    url = next;
  }
}

function withoutSignIn(headers: Record<string, string> = {}): Record<string, string> {
  const isSignIn = (name: string) => /^(authorization|cookie|proxy-authorization)$/i.test(name);
  return Object.fromEntries(Object.entries(headers).filter(([name]) => !isSignIn(name)));
}

async function throughProxy(
  url: URL,
  { method = "GET", headers, body, signal }: OutboundRequest,
  proxy: OutboundProxy,
): Promise<Response> {
  const all = {
    accept: "*/*",
    "accept-encoding": "identity",
    // GitHub's API refuses requests without one.
    "user-agent": "node",
    ...Object.fromEntries(Object.entries(headers ?? {}).map(([k, v]) => [k.toLowerCase(), v])),
    host: url.host,
  };
  const options: https.RequestOptions = { method, headers: all, signal };
  let request: http.ClientRequest;
  if (url.protocol === "http:" && (proxy.kind === "http" || proxy.kind === "https")) {
    // A request to an http:// address goes to such a proxy without a tunnel.
    request = clientOf(proxy).request({
      ...options,
      agent: false,
      host: proxy.host,
      port: proxy.port,
      path: `${url.origin}${url.pathname}${url.search}`,
      headers: { ...all, ...signInHeader(proxy) },
    });
  } else {
    const host = url.hostname.replace(/^\[|\]$/g, "");
    const port = Number(url.port) || (url.protocol === "http:" ? 80 : 443);
    const tunnel = await openTunnel(proxy, host, port, signal);
    const isEncrypted = url.protocol === "https:";
    const socket = isEncrypted
      ? // A numeric address can't be a server name. Without `host` the certificate would
        // be compared with the name of the socket below, which is the proxy's.
        connectTls({ socket: tunnel, host, servername: isIP(host) ? undefined : host })
      : tunnel;
    request = (isEncrypted ? https : http).request({
      ...options,
      host,
      port,
      path: `${url.pathname}${url.search}`,
      createConnection: () => socket,
    });
  }
  return new Promise((resolve, reject) => {
    request.on("error", (cause) => {
      if (signal?.aborted) return reject(signal.reason);
      const isProxys = url.protocol === "http:" && proxy.kind !== "socks5";
      reject(isProxys ? proxyError(proxy, NO_ANSWER, cause) : cause);
    });
    request.on("response", (answer) => {
      // Nobody could catch an error in here, and it would end the whole program.
      try {
        resolve(readResponse(answer, method));
      } catch (error) {
        answer.destroy();
        reject(error);
      }
    });
    request.end(body);
  });
}

/** Throws for a status that a `Response` can't have, such as 999. */
function readResponse(answer: http.IncomingMessage, method: string): Response {
  const status = answer.statusCode ?? 0;
  const headers = new Headers();
  for (let i = 0; i < answer.rawHeaders.length; i += 2) {
    headers.append(answer.rawHeaders[i], answer.rawHeaders[i + 1]);
  }
  const isEmpty = method === "HEAD" || [204, 205, 304].includes(status);
  const content = isEmpty ? null : decoded(answer, headers);
  const stream = content
    ? (Readable.toWeb(content, {
        strategy: {
          highWaterMark: content.readableHighWaterMark,
          size: (chunk: Uint8Array) => chunk.byteLength,
        },
      }) as ReadableStream<Uint8Array>)
    : null;
  const response = new Response(stream, { status, statusText: answer.statusMessage, headers });
  if (isEmpty) answer.resume();
  return response;
}

/** The readable content. Some servers compress it although the request asks them not to. */
function decoded(answer: http.IncomingMessage, headers: Headers): Readable {
  const decoders: Record<string, () => Duplex> = {
    gzip: createGunzip,
    "x-gzip": createGunzip,
    deflate: createInflate,
    br: createBrotliDecompress,
  };
  const encodings = (headers.get("content-encoding") ?? "").toLowerCase().split(",");
  let content: Readable = answer;
  // The last one in the list was applied last.
  for (const encoding of encodings.reverse()) {
    const decoder = decoders[encoding.trim()]?.();
    // An error reaches whoever reads the content, so nothing is left to do with it here.
    if (decoder) content = pipeline(content, decoder, () => {});
  }
  return content;
}

function clientOf(proxy: OutboundProxy): typeof http | typeof https {
  return proxy.kind === "https" ? https : http;
}

function signInHeader({ signIn }: OutboundProxy): Record<string, string> {
  if (!signIn) return {};
  const pair = Buffer.from(`${signIn.name}:${signIn.password}`).toString("base64");
  return { "proxy-authorization": `Basic ${pair}` };
}

const NO_ANSWER = "didn't answer.";

/** The same sentences as in the crate `cortexkit-tls`. Never with name or password. */
function proxyError(proxy: OutboundProxy, what: string, cause?: unknown): Error {
  const place =
    proxy.source === "variables" ? "the environment variables" : "the computer's network settings";
  const message = `The proxy ${proxyLabel(proxy)} from ${place} ${what}`;
  return cause === undefined ? new Error(message) : new Error(message, { cause });
}

function signInError(proxy: OutboundProxy): Error {
  return proxyError(
    proxy,
    proxy.signIn ? "didn't accept the name and password." : "wants a name and password.",
  );
}

/**
 * Asks the proxy for a connection to the server. The proxy resolves the name.
 * Only the server's name and port are sent to it.
 */
async function openTunnel(
  proxy: OutboundProxy,
  host: string,
  port: number,
  signal?: AbortSignal,
): Promise<Socket> {
  if (proxy.kind === "unsupported") {
    throw proxyError(proxy, "can't be used: only HTTP and SOCKS5 proxies are supported.");
  }
  if (proxy.kind === "socks5") return openSocksTunnel(proxy, host, port, signal);
  const target = `${bracketed(host)}:${port}`;
  return new Promise((resolve, reject) => {
    const request = clientOf(proxy).request({
      method: "CONNECT",
      host: proxy.host,
      port: proxy.port,
      path: target,
      headers: { host: target, ...signInHeader(proxy) },
      signal,
      agent: false,
    });
    request.on("error", (cause) => {
      reject(signal?.aborted ? signal.reason : proxyError(proxy, NO_ANSWER, cause));
    });
    request.on("connect", (answer, socket: Socket, first: Buffer) => {
      const status = answer.statusCode ?? 0;
      if (status < 200 || status > 299) {
        socket.destroy();
        const refused = `refused the connection to this server (${status}).`;
        return reject(status === 407 ? signInError(proxy) : proxyError(proxy, refused));
      }
      try {
        if (first.length) socket.unshift(first);
        resolve(socket);
      } catch (error) {
        socket.destroy();
        reject(error);
      }
    });
    request.end();
  });
}

/** SOCKS5 (RFC 1928) with name and password (RFC 1929). */
async function openSocksTunnel(
  proxy: OutboundProxy,
  host: string,
  port: number,
  signal?: AbortSignal,
): Promise<Socket> {
  const socket = connectTcp({ host: proxy.host, port: proxy.port, signal });
  // Later errors belong to whoever uses the tunnel.
  socket.on("error", () => {});
  const read = (length: number) => readExactly(socket, length);
  try {
    const { signIn } = proxy;
    socket.write(Buffer.from(signIn ? [5, 2, 0, 2] : [5, 1, 0]));
    const [version, method] = await read(2);
    if (version === 5 && method === 2 && signIn) {
      const [name, password] = [Buffer.from(signIn.name), Buffer.from(signIn.password)];
      if (name.length > 255 || password.length > 255) throw signInError(proxy);
      socket.write(
        Buffer.concat([
          Buffer.from([1, name.length]),
          name,
          Buffer.from([password.length]),
          password,
        ]),
      );
      if ((await read(2))[1] !== 0) throw signInError(proxy);
    } else if (version === 5 && method === 0xff) {
      throw signInError(proxy);
    } else if (version !== 5 || method !== 0) {
      throw proxyError(proxy, "gave an answer that can't be understood.");
    }
    const name = Buffer.from(host);
    // The proxy also takes an address in the form of a name.
    const request = [
      Buffer.from([5, 1, 0, 3, name.length]),
      name,
      Buffer.from([port >> 8, port & 255]),
    ];
    socket.write(Buffer.concat(request));
    const [, reply, , kind] = await read(4);
    if (reply !== 0) throw proxyError(proxy, `refused the connection to this server (${reply}).`);
    // The address from which the proxy connects follows, and two bytes of a port.
    const length = kind === 1 ? 4 : kind === 4 ? 16 : (await read(1))[0];
    await read(length + 2);
    return socket;
  } catch (error) {
    socket.destroy();
    if (signal?.aborted) throw signal.reason;
    throw error;
  }

  function readExactly(from: Socket, length: number): Promise<Buffer> {
    return new Promise((resolve, reject) => {
      const done = (work: () => void) => {
        from.off("readable", look);
        from.off("error", fail);
        from.off("close", fail);
        work();
      };
      const fail = (cause?: unknown) =>
        done(() =>
          reject(proxyError(proxy, NO_ANSWER, cause instanceof Error ? cause : undefined)),
        );
      const look = () => {
        const bytes = from.read(length) as Buffer | null;
        if (bytes?.length === length) done(() => resolve(bytes));
      };
      from.on("readable", look);
      from.on("error", fail);
      from.on("close", fail);
      look();
    });
  }
}
