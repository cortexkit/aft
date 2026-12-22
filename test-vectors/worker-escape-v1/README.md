# Worker escape v1

Replies from Prefrontal's real management route for the three operations the
shell provider calls when a worker asks to run a command outside its sandbox:
`worker.escape_request`, `worker.escape_wait` and `worker.escape_cancel`. Core
declares `worker-escape/v1` in its manifest `capabilities.provides` when it
serves them.

Each sample records the request body, the route it was bound on
(`reserved:aft` carrying the worker's own core-issued scope, management
surface), the reply frame (`response` or `error`) and the reply body. Replies
are plain JSON objects; refusals are module errors with `code` and `message`.
An `invalid_params` refusal may include `detail.field` naming the parameter.

| Sample | Shape |
| --- | --- |
| `request-pending.json` | the head can be reached: `{request_id, state: "pending"}` |
| `request-forward.json` | no head can be reached: `{decision: "forward"}` |
| `wait-pending.json` | no answer within `budget_ms`: `{state: "pending"}` |
| `wait-ran.json` | the head ran the command: `{decision: "ran", output}` |
| `wait-declined.json` | the head declined: `{decision: "declined", note?}` |
| `wait-forward.json` | the head passed it to the person: `{decision: "forward"}` |
| `wait-head-gone.json` | the head's chat ended while pending: `{decision: "forward"}` |
| `cancel-pending.json` | cancelled before an answer; the head's question is withdrawn: `{cancelled: true}` |
| `cancel-again.json` | the same cancel repeated: `{cancelled: true}` |
| `cancel-unknown.json` | an unknown id (or another worker's request): `{cancelled: true}`, nothing changes |
| `cancel-after-ran.json` | cancelled after the head ran it: `{cancelled: false, decision: "ran", output}` |
| `cancel-after-declined.json` | cancelled after a decline: `{cancelled: false, decision: "declined", note?}` |
| `cancel-after-forward.json` | cancelled after a forward: `{cancelled: false, decision: "forward"}` |
| `cancel-key-pending.json` | cancelled a pending request by key: `{cancelled: true}` |
| `cancel-key-unseen.json` | cancelled an unseen key: `{cancelled: true}`; the key cannot be reused in this worker scope |
| `cancel-key-after-declined.json` | cancelled by key after a decline: `{cancelled: false, decision: "declined", note?}` |
| `cancel-key-both-fields.json` | providing both `request_id` and `request_key` is refused: `invalid_params` |
| `request-withdrawn.json` | a request with a previously cancelled key is refused: `request_withdrawn` |
| `invalid-shell.json` | `shell` other than `bash` or `powershell`: `invalid_params` |

The four `cancel-key-*.json` samples and `request-withdrawn.json` were captured
from the real handler at Prefrontal commit `97e36ff7fd` (capture source
`land-1217a`). The SHA-256
of the five captures' original `SHA256SUMS` is
`351de7a60a63294bb0fa19a5c8b518b996d85f494db091a645074326d28f7b9f`.

Request ids are random; the generator numbers them in order of first
appearance (`esc_0000000000000001`, ...). Nothing else is normalized. The head's
answers in these samples are given through the same store call its
`work(action="prompt", id="esc_…")` uses.

Regenerate from `crates/prefrontal-core-module/src/worker_escape_route_tests.rs`:

```sh
UPDATE_WORKER_ESCAPE_VECTORS=1 cargo nextest run --locked -p prefrontal-core-module --bins -E 'test(=worker_escape_route_tests::worker_escape_ops_serve_the_worker_scope_and_match_the_samples)'
```

Any value other than `1` is taken as an output directory. Without the variable
the test rebuilds every reply through the real route, compares the bytes with
these files, and recomputes `SHA256SUMS` from the fresh replies:

```sh
cd test-vectors/worker-escape-v1 && shasum -a 256 -c SHA256SUMS
```
