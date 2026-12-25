/**
 * Requests through a company proxy, with servers of its own. The test runs it as
 * a program in Bun and in Node, because their HTTP clients differ.
 *
 * Its first two arguments are the files of a certificate for `server.test` and of
 * its key. The certificate has to be trusted through `NODE_EXTRA_CA_CERTS`.
 */

import { deepEqual, equal, match, ok, rejects } from "node:assert/strict";
import { readFileSync } from "node:fs";
import * as http from "node:http";
import * as https from "node:https";
import { type AddressInfo, connect, createServer, type Server, type Socket } from "node:net";

import { outboundFetch } from "../../outbound-fetch.js";

const [certificate, key] = process.argv.slice(2);
const DOCUMENT = "x".repeat(300_000);

async function listen(server: Server): Promise<number> {
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  return (server.address() as AddressInfo).port;
}

let direct = 0;
const seenByServer: string[] = [];
function answer(request: http.IncomingMessage, response: http.ServerResponse): void {
  const path = (request.url ?? "").replace(/^http:\/\/[^/]*/, "");
  seenByServer.push(`${request.headers.host}${path} ${request.headers.authorization ?? "-"}`);
  const location = /^\/to\/(.*)$/.exec(path)?.[1];
  if (location) response.writeHead(302, { location }).end();
  else response.writeHead(200, { "x-method": request.method }).end(DOCUMENT);
}
const plain = http.createServer(answer);
const encrypted = https.createServer(
  { cert: readFileSync(certificate), key: readFileSync(key) },
  answer,
);
plain.on("connection", () => direct++);
const plainPort = await listen(plain);
const encryptedPort = await listen(encrypted);

/** The status that the proxy gives, or 0 for silence. */
let status = 200;
const asked: string[] = [];
const bytes: Buffer[] = [];
const proxy = http.createServer((request, response) => {
  asked.push(`${request.method} ${request.url} ${request.headers["proxy-authorization"] ?? "-"}`);
  answer(request, response);
});
proxy.on("connect", (request: http.IncomingMessage, client: Socket) => {
  asked.push(`CONNECT ${request.url} ${request.headers["proxy-authorization"] ?? "-"}`);
  client.on("error", () => {});
  if (status === 0) return;
  if (status !== 200) {
    client.end(`HTTP/1.1 ${status} No\r\nContent-Length: 0\r\n\r\n`);
    return;
  }
  const server = connect(encryptedPort, "127.0.0.1", () => {
    client.write("HTTP/1.1 200 Connection established\r\n\r\n");
    client.on("data", (chunk: Buffer) => bytes.push(chunk));
    client.pipe(server).pipe(client);
  });
  server.on("error", () => client.destroy());
});
const proxyPort = await listen(proxy);

/** SOCKS5 with a sign-in, for one byte sequence each way. */
const socks = createServer((client) => {
  client.on("error", () => {});
  let step = 0;
  const onData = (data: Buffer): void => {
    step++;
    if (step === 1) client.write(Buffer.from([5, 2]));
    else if (step === 2) {
      asked.push(`socks ${data.subarray(2, 2 + data[1])}`);
      client.write(Buffer.from([1, 0]));
    } else {
      asked.push(`socks ${data.subarray(5, 5 + data[4])}:${data.readUInt16BE(5 + data[4])}`);
      client.off("data", onData);
      const server = connect(encryptedPort, "127.0.0.1", () => {
        client.write(Buffer.from([5, 0, 0, 1, 0, 0, 0, 0, 0, 0]));
        client.pipe(server).pipe(client);
      });
      server.on("error", () => client.destroy());
    }
  };
  client.on("data", onData);
});
const socksPort = await listen(socks);

for (const name of ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"]) {
  delete process.env[name];
  delete process.env[name.toLowerCase()];
}
const text = async (url: string, headers?: Record<string, string>) =>
  (await outboundFetch(url, { headers, signal: AbortSignal.timeout(10_000) })).text();
const last = () => asked.splice(0);

// Through a tunnel. The proxy sees nothing but the server's name.
process.env.HTTPS_PROXY = `http://na%40me:secret@127.0.0.1:${proxyPort}`;
const signIn = `Basic ${Buffer.from("na@me:secret").toString("base64")}`;
equal(await text("https://server.test/visible-path"), DOCUMENT);
deepEqual(last(), [`CONNECT server.test:443 ${signIn}`]);
ok(!Buffer.concat(bytes).includes("visible-path"));

// Without a tunnel, and this computer without the proxy.
process.env.HTTP_PROXY = process.env.HTTPS_PROXY;
direct = 0;
equal(await text("http://server.test/a?b=1"), DOCUMENT);
deepEqual(last(), [`GET http://server.test/a?b=1 ${signIn}`]);
equal(direct, 0);
equal(await text(`http://127.0.0.1:${plainPort}/`), DOCUMENT);
deepEqual(last(), []);
equal(direct, 1);

// A redirect makes its own choice, and another server gets no authorization.
seenByServer.length = 0;
const home = `http://127.0.0.1:${plainPort}/home`;
equal(await text(`https://server.test/to/${home}`, { Authorization: "token" }), DOCUMENT);
deepEqual(last(), [`CONNECT server.test:443 ${signIn}`]);
deepEqual(seenByServer, [`server.test/to/${home} token`, `127.0.0.1:${plainPort}/home -`]);

process.env.NO_PROXY = "server.test";
await rejects(text("https://server.test/"));
deepEqual(last(), []);
delete process.env.NO_PROXY;

// A proxy that fails is never passed by, and no error has the password.
direct = 0;
const failure = async (url: string, signal = AbortSignal.timeout(10_000)) => {
  const error = await outboundFetch(url, { signal }).then(
    () => new Error("it worked"),
    (error: Error) => error,
  );
  ok(!`${error.message} ${error.stack} ${error.cause}`.includes("secret"), error.stack);
  return error.message;
};
const label = `The proxy http://127.0.0.1:${proxyPort} from the environment variables`;
status = 407;
equal(await failure("https://server.test/"), `${label} didn't accept the name and password.`);
status = 403;
equal(
  await failure("https://server.test/"),
  `${label} refused the connection to this server (403).`,
);
status = 0;
const started = performance.now();
match(await failure("https://server.test/", AbortSignal.timeout(500)), /time/i);
ok(performance.now() - started < 5_000);
process.env.ALL_PROXY = "http://name:secret@127.0.0.1:1";
delete process.env.HTTP_PROXY;
delete process.env.HTTPS_PROXY;
for (const scheme of ["http", "https"]) {
  equal(
    await failure(`${scheme}://server.test/`),
    "The proxy http://127.0.0.1:1 from the environment variables didn't answer.",
  );
}
process.env.ALL_PROXY = "socks4://127.0.0.1:1";
equal(
  await failure("https://server.test/"),
  "The proxy 127.0.0.1:1 (of an unsupported kind) from the environment variables can't be used: only HTTP and SOCKS5 proxies are supported.",
);
equal(direct, 0);

last();
process.env.ALL_PROXY = `socks5://me:secret@127.0.0.1:${socksPort}`;
equal(await text("https://server.test/"), DOCUMENT);
deepEqual(last(), ["socks me", "socks server.test:443"]);
process.env.ALL_PROXY = `socks5://me:secret@127.0.0.1:1`;
equal(
  await failure("https://server.test/"),
  "The proxy socks5://127.0.0.1:1 from the environment variables didn't answer.",
);

console.log("scenario passed");
process.exit(0);
