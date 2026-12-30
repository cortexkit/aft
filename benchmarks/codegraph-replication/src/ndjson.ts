import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { createInterface } from "node:readline";

type Reply = Record<string, unknown>;

export class NdjsonClient {
  private readonly child: ChildProcessWithoutNullStreams;
  private readonly closed: Promise<void>;
  private nextId = 0;
  private failure?: Error;
  private pending?: { id: string; resolve: (reply: Reply) => void; reject: (error: Error) => void };

  constructor(binary: string, cwd: string) {
    this.child = spawn(binary, [], { cwd });
    this.child.stderr.on("data", (chunk) => process.stderr.write(chunk));
    this.child.on("error", (error) => this.fail(error));
    this.child.stdin.on("error", (error) => this.fail(error));
    this.closed = new Promise((resolve) => {
      this.child.once("close", (code, signal) => {
        this.fail(new Error(`${binary} exited (${code ?? signal})`));
        resolve();
      });
    });
    createInterface({ input: this.child.stdout }).on("line", (line) => {
      try {
        const reply: Reply = JSON.parse(line);
        if (this.pending && reply.id === this.pending.id) this.pending.resolve(reply);
      } catch (error) {
        this.fail(new Error(`Invalid AFT NDJSON: ${error}`));
      }
    });
  }

  async send(command: string, params: Reply, timeoutMs: number): Promise<Reply> {
    if (this.failure) throw this.failure;
    if (this.pending) throw new Error("An AFT request is already in flight");
    const id = String(++this.nextId);
    const request = JSON.stringify({ ...params, id, command });
    const timer = setTimeout(() => this.fail(new Error(`AFT request timed out: ${command}`)), timeoutMs);
    try {
      return await new Promise<Reply>((resolve, reject) => {
        this.pending = { id, resolve, reject };
        this.child.stdin.write(`${request}\n`);
      });
    } finally {
      clearTimeout(timer);
      this.pending = undefined;
    }
  }

  async close(): Promise<void> {
    const timer = setTimeout(() => this.child.kill("SIGKILL"), 5000);
    this.child.stdin.end();
    try {
      await this.closed;
    } finally {
      clearTimeout(timer);
    }
  }

  private fail(error: Error): void {
    this.failure ??= error;
    this.pending?.reject(this.failure);
  }
}
