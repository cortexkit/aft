# Sandbox-escape approval vectors, v1

All agents, devices and paths are invented. Each case records the management
method, params and the reply served by Cingulate. The identities come from
route stamps, not request parameters. See the
[requester contract](../../docs/contracts/consent-requester-v2.md#sandbox-escape-requester-0280)
and the [rendering rules](../../docs/contracts/consent-phone-v2.md#sandbox-escape-approvals-0280).

| File and case | What it shows |
| --- | --- |
| `cases.json`: `file-worker`, `phone-get` | A worker asks the person directly; the card names its lead agent and preserves a multiline command verbatim. |
| `desktop-get`, `desktop-answer-refused`, `head-answer-refused`, `unsupported-get` | A surface that declares the renderer feature but is not an approving device can read, but cannot answer. The head agent cannot answer. Readers without the feature do not see the card. |
| `unverified-run-once-refused`, `run-once` | A phone route without `peer_build` cannot grant a run. The card stays open, and the same answer on a route stamped `peer_build: "production"` grants one run. |
| `replay`, `report-execution` | Filing again with the same call key, the filer's identifier for one request, returns the same card after approval. The filer records what happened. |
| `decline`, `withdraw`, `answer-at-expiry`, `requester-expired` | A phone can decline without build verification. No run on decline, withdrawal or expiry. |
| `unknown-key`, `long-command`, `control-character`, `text-direction`, `relative-cwd`, `long-expiry`, `wrong-filer`, `missing-agent-stamp` | Refusals for malformed or unauthorized filings. |
| `development.json`: `desktop-get`, `desktop-run-once` | Development builds allow the local operator to answer. |
| `always.json`: `file-with-worktrees`, `file-without-worktrees`, `get-with-feature`, `get-without-feature` | The optional program set and the feature that exposes it to the operator. |
| `always.json`: `always-with-checkbox`, `always-without-checkbox`, `requester-get`, `requester-answers` | Approval with or without the checkbox, and the answer returned to the sandbox guard. The other cases show malformed project/program/worktree fields, invalid choices or checkbox fields, and refusals for device authority or expiry. |
| `partly-read.json`: `file`, `phone-get`, `desktop-get`, `requester-get` | The filer couldn't read every part of the command. The apps get the text `commandNote` to show under it. |
| `partly-read.json`: `with-always-programs-refused` | Such a card can't offer to allow programs for good. |

See the [local Desktop corpus](../sandbox-escape-desktop-v1/README.md) for
approvals with and without the computer's check, and for refusals when a
required check does not confirm.

Regenerate the served cases and `SHA256SUMS` from the repository root:

```sh
cargo run -q -p cingulate-vectors --example generate_sandbox_escape_vectors --locked
```

Append `-- --check` to compare without writing. `development.json` is a
historical sample and its bytes are included in the checksums unchanged.
