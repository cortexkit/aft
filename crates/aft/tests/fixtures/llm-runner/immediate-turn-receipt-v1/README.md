# Immediate-start turn receipt samples

For Agent Coordination, Chat Views, AFT, and Magic Context. These are exact terminal response bodies from broca's serve connection, using a real session actor and a scripted model. They contain the `result` envelope and no transport headers. Run IDs identify fixtures only.

Each filename starts with the send form: `plain` omits `delivery`, `interrupt` sends the string `"interrupt"` to an idle session, and `idle-start` sends the list `["steer", "idle_start"]` to an idle session. Each uses a keyed send so it can be retried and queried with `session.send_status`.

| Stage | What the samples show |
| --- | --- |
| `initial` | The original `session.send` already names its run in both `run_id` and `delivered.ref`. |
| `active` | While the scripted model is held, `session.send_status` and an identical retry answer the same bytes. |
| `finished` | The settled run state changes, but both methods still carry the original turn receipt. |
| `restarted` | The status lookup, before any actor is opened, and the retry reproduce the finished bytes. |

The samples were captured by the three `immediate_*_has_a_durable_turn_receipt` tests in `provisional_run_status.rs` with `BROCA_IMMEDIATE_TURN_SAMPLE_DIR` set. `SHA256SUMS` covers the raw JSON bodies; verify it with `shasum -a 256 -c SHA256SUMS` from this directory.
