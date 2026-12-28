/**
 * What a proxy may do to the plugins' downloads. One case per process:
 * `<program> cases.mjs <case> <folder with certificates>`.
 *
 * Prints `kept` if the request ended as it should, otherwise what happened.
 */

import { createHash } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import * as http from "node:http";
import * as https from "node:https";
import { type AddressInfo, connect, type Server, type Socket } from "node:net";
import { join } from "node:path";
import { brotliCompressSync, gzipSync } from "node:zlib";

import { downloadBinary } from "../../downloader.js";
import { outboundFetch } from "../../outbound-fetch.js";
import { PLATFORM_ASSET_MAP } from "../../platform.js";

const [name, folder] = process.argv.slice(2);
const started = performance.now();

function finish(result: string): never {
  console.log(`${name}: ${result} (${Math.round(performance.now() - started)} ms)`);
  process.exit(0);
}
process.on("uncaughtException", (error) => finish(`UNCAUGHT ${error}`));
process.on("unhandledRejection", (error) => finish(`UNHANDLED ${error}`));

async function listen(server: Server): Promise<number> {
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  return (server.address() as AddressInfo).port;
}

/** An HTTPS server with the certificate `<file>.pem`. It records what it can read. */
const read: string[] = [];
let answer = (_: http.IncomingMessage, response: http.ServerResponse): void => {
  response.end("from the server");
};
async function serverWith(file: string): Promise<number> {
  const server = https.createServer(
    {
      cert: readFileSync(join(folder, `${file}.pem`)),
      key: readFileSync(join(folder, `${file}.key`)),
    },
    (request, response) => {
      read.push(request.url ?? "");
      answer(request, response);
    },
  );
  server.on("tlsClientError", () => {});
  return listen(server);
}

type OnConnect = (client: Socket) => void;
async function proxyWith(onConnect: OnConnect, host = "127.0.0.1"): Promise<void> {
  const proxy = http.createServer((_, response) => {
    // Only for http:// addresses.
    response.socket?.end("HTTP/1.1 999 Odd\r\nContent-Length: 0\r\n\r\n");
  });
  proxy.on("connect", (_request: http.IncomingMessage, client: Socket) => {
    client.on("error", () => {});
    onConnect(client);
  });
  process.env.ALL_PROXY = `http://${host}:${await listen(proxy)}`;
}
const OK = "HTTP/1.1 200 Connection established\r\n\r\n";
const leadTo =
  (port: number): OnConnect =>
  (client) => {
    const server = connect(port, "127.0.0.1", () => {
      client.write(OK);
      client.pipe(server).pipe(client);
    });
    server.on("error", () => client.destroy());
  };

const LIMIT = 1500;
async function outcome(url: string): Promise<string> {
  try {
    const response = await outboundFetch(url, { signal: AbortSignal.timeout(LIMIT) });
    return `ANSWERED ${response.status} ${await response.text()}`;
  } catch (error) {
    return `error: ${(error as Error).message}`;
  }
}
/** The request has to fail before the server gets anything of it. */
async function refused(url: string): Promise<never> {
  const got = await outcome(url);
  // Bytes that were already on their way still have to arrive.
  await new Promise((resolve) => setTimeout(resolve, 300));
  finish(got.startsWith("error") && read.length === 0 ? `kept, ${got}` : `${got}, read ${read}`);
}
async function inTime(url: string): Promise<never> {
  const got = await outcome(url);
  const late = performance.now() - started > LIMIT + 1000;
  finish(got.startsWith("error") && !late ? `kept, ${got}` : got);
}

const cases: Record<string, () => Promise<unknown>> = {
  "wrong-name": async () => {
    await proxyWith(leadTo(await serverWith("other.test")));
    await refused("https://server.test/visible");
  },
  untrusted: async () => {
    await proxyWith(leadTo(await serverWith("untrusted")));
    await refused("https://server.test/visible");
  },
  "address-with-the-proxys-certificate": async () => {
    await proxyWith(leadTo(await serverWith("localhost")), "localhost");
    await refused("https://203.0.113.5/visible");
  },
  "address-with-its-own-certificate": async () => {
    await proxyWith(leadTo(await serverWith("203.0.113.5")), "localhost");
    const got = await outcome("https://203.0.113.5/visible");
    finish(got === "ANSWERED 200 from the server" ? "kept" : got);
  },
  "compressed-answer": async () => {
    answer = (request, response) => {
      const text = "from the server";
      if (request.url === "/broken") {
        response.writeHead(200, { "content-encoding": "gzip" }).end(text);
      } else if (request.url === "/gzip") {
        response.writeHead(200, { "content-encoding": "gzip" }).end(gzipSync(text));
      } else {
        response.writeHead(200, { "content-encoding": "br" }).end(brotliCompressSync(text));
      }
    };
    await proxyWith(leadTo(await serverWith("server.test")));
    const got = [];
    for (const path of ["gzip", "br", "broken"])
      got.push(await outcome(`https://server.test/${path}`));
    const isRead = got.slice(0, 2).every((one) => one === "ANSWERED 200 from the server");
    finish(isRead && got[2].startsWith("error") ? "kept" : got.join("; "));
  },
  "backpressure-with-delayed-consumer": async () => {
    // Reuse one chunk. The full body is larger than the proxy and loopback
    // socket buffers, but fits in a queue that counts chunks instead of bytes.
    const chunk = Buffer.alloc(64 * 1024, 97);
    const total = 256 * chunk.length;
    let sent = 0;
    answer = (_, response) => {
      response.writeHead(200, { "content-length": total }).flushHeaders();
      const send = () => {
        while (sent < total) {
          sent += chunk.length;
          if (!response.write(chunk)) {
            response.once("drain", send);
            return;
          }
        }
        response.end();
      };
      send();
    };
    await proxyWith(leadTo(await serverWith("server.test")));
    const response = await outboundFetch("https://server.test/", {
      signal: AbortSignal.timeout(10_000),
    });
    await new Promise((resolve) => setTimeout(resolve, 350));
    const sentWhileIdle = sent;
    const reader = response.body!.getReader();
    let received = 0;
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      received += value.byteLength;
    }
    finish(
      sentWhileIdle > 0 && sentWhileIdle < total && received === total
        ? "kept"
        : `sent ${sentWhileIdle} of ${total} bytes before reading, received ${received}`,
    );
  },
  "odd-status": async () => {
    await proxyWith(() => {});
    const got = await outcome("http://server.test/");
    finish(got.startsWith("error") ? `kept, ${got}` : got);
  },
  "endless-head": async () => {
    await proxyWith((client) => {
      client.write("HTTP/1.1 200 OK\r\n");
      const more = () => {
        while (client.writable && client.write(`X: ${"x".repeat(1000)}\r\n`));
        client.once("drain", more);
      };
      more();
    });
    await inTime("https://server.test/");
  },
  "silent-after-connect": async () => {
    await proxyWith((client) => client.write(OK));
    await inTime("https://server.test/");
  },
  "silent-body": async () => {
    answer = (_, response) => {
      response.writeHead(200, { "content-length": "100" }).write("start");
    };
    await proxyWith(leadTo(await serverWith("server.test")));
    await inTime("https://server.test/");
  },
  "reset-after-connect": async () => {
    await proxyWith((client) => {
      client.write(OK);
      client.resetAndDestroy();
    });
    await inTime("https://server.test/");
  },
  "changed-binary": async () => {
    const good = "#!/bin/sh\necho aft 9.9.9\n";
    const gzip = gzipSync(good);
    let served = gzipSync("#!/bin/sh\necho changed on the way\n");
    const hash = createHash("sha256").update(good).digest("hex");
    const gzipHash = createHash("sha256").update(gzip).digest("hex");
    const assets = [
      ...Object.values(PLATFORM_ASSET_MAP),
      "aft-mxc-launch-win32-x64.exe",
      "aft-mxc-launch-win32-arm64.exe",
    ];
    answer = (request, response) => {
      const asset = request.url?.split("/").pop();
      if (asset === "checksums.sha256") {
        response.end(assets.map((name) => `${hash}  ${name}\n${gzipHash}  ${name}.gz\n`).join(""));
      } else if (
        assets.some((name) => asset === `${name}.gz`) &&
        request.headers["accept-encoding"] === "identity"
      ) {
        response.end(served);
      } else {
        response.writeHead(404).end();
      }
    };
    await proxyWith(leadTo(await serverWith("github.com")));
    const changed = await downloadBinary("v9.9.9");
    served = gzip;
    const right = await downloadBinary("v9.9.9");
    const isKept = changed === null && right !== null && existsSync(right);
    finish(isKept ? `kept, server got ${read}` : `changed: ${changed}, right: ${right}`);
  },
};
await cases[name]();
