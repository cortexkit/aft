`plans/broca-worker*` comes from prefrontal commit `519c93ee4a5e`,
`test-vectors/fetch-plan-v1/plans/`. Their `remote_exec.commands` lists date
from the command-prefix matcher AFT no longer has; AFT accepts and ignores
them, since a call now runs remotely only when it sets `runon`. That commit's
policy vectors tested the matcher and were removed with it. These are the actual frozen core plans;
catalog tests use their AFT tool item's params verbatim and verify the JCS
bytes against the published SHA-256, not against an AFT-generated expectation.

`frames/accepted.{json,jcs,sha256}` was copied byte-for-byte from Prefrontal
commit `01c3683c45b129ec50a93cae6210a5b8ad3ab06f`,
`test-vectors/exec-remote-v1/frames/`, for caller types 0.2.1. This revision
belongs to the CortexKit/prefrontal repository, not the AFT repository.
The JCS digest is `7ee77dd3db1fb24f5c4bf7af02ba1c8af39c9d5ecfcbb55dcf68f62954705d4c`.
All three copied files were checked against their matching entries in that
commit's `test-vectors/exec-remote-v1/SHA256SUMS`; the JCS was also checked
against `accepted.sha256`. These are the only newly vendored protocol files.
Older protocol outcomes/replies remain embedded in
`tests/fixtures/exec-remote/published-v0.2.0.json`, so unit tests do not run Cargo
or depend on its registry cache. All 26 outcomes and 16 replies, including their
original digests, were checked byte-for-byte against the locked published 0.2.1
package and are unchanged. The core plans above retain their separate
519c93ee4a5e provenance; they are not the earlier motor-protocol corpus.

The matching upstream `SHA256SUMS` entries are:

| File | SHA-256 |
| --- | --- |
| `frames/accepted.json` | `8e8f473e8a9a1138f6a6a3490a6dbb0eb7e55110cf98561588582c4ba3f9df40` |
| `frames/accepted.jcs` | `7ee77dd3db1fb24f5c4bf7af02ba1c8af39c9d5ecfcbb55dcf68f62954705d4c` |
| `frames/accepted.sha256` | `26a2ee885f7b0a9e2ad59451bd41c3768b363af9ebe0e2e9853a96fc3b6f2d43` |

The `.worktreeinclude` caller uses `cortexkit-exec-remote-types` 0.2.24 (crate
archive SHA-256 `ec87edea5bdc865e66a6d39bbb90c1c09cd8bfdd01a63ee93af41629bd6897d7`,
Commons source revision `964cd087092114812301f8f2af8c63e0d0b988d9`). That archive
does not ship `frames/accepted.*`. The frozen Prefrontal vectors above keep
their original bytes and provenance: the tests pin all three published hashes,
check JCS equivalence, and decode them with the single locked 0.2.24 caller.

`reports/crate-local-server-reports-{all,unchanged,older-runner,detached-head,truncated-untracked}.{jcs,sha256}`
were copied byte-for-byte from the published `cortexkit-exec-remote-types` 0.2.2
crate, `test-vectors/exec-remote-v1/outcomes/`. They cover a runner that
reports changed Git state, untracked files and ignored writes; one that reports
them all unchanged; an older runner that does not report them; a detached HEAD;
and a capped untracked list. Tests check each `.jcs` against its `.sha256`
before decoding it with the locked crate.

`return-chunked/*.{jcs,sha256}` (21 cases, 42 files) were copied byte-for-byte
from the published `cortexkit-exec-remote-types` 0.2.10 crate,
`test-vectors/exec-remote-v1/return-chunked/` (crate archive SHA-256
`d6f124113e17808555d2d4473514ea278484cc35f17beba17c528aff041dfc50`, the
checksum locked in `Cargo.lock`). They cover chunked returned files: accepted
streams, per-path failures, retained and expired replays, and every stream
refusal `ReturnAssembler` raises. Tests check each `.jcs` against its
`.sha256` before decoding it with the locked crate, then feed it to the same
receiver the remote bash task uses to place returned files.

`motor/return-paths-unsupported.json` is the terminal record ck-motor sends
when a job with `return_paths` would go to a runner that does not copy files
back (any Windows runner, or an older Linux runner), written to ck-motor's
stated shape: refused before start with reason `request_rejected`,
`refusal_detail` exactly `return_paths_unsupported`, `ran: "none"`, and no
`retry_after_ms`. ck-motor decides this from the runner's Hello before sending
the run, and the refusal is final. It is not a published crate vector; it pins
the record AFT maps to its "return_paths is not supported on the runner"
refusal.

`return-chunked/{read-error-after-chunks-counted,refuse-chunk-count-mismatch,replay-expired-counted,replay-retained-counted}.{jcs,sha256}`
were copied byte-for-byte from the published `cortexkit-exec-remote-types`
0.2.12 crate (archive SHA-256
`0cbd9ea6e68e61a5b4dfa8b8a08e27ac548f5b1e3699d643b2e638d532312d0a`, the
checksum locked in `Cargo.lock`). They add per-entry `chunks` counts. The 21
earlier vectors are unchanged in 0.2.12 and were checked byte for byte
against it.

`progress/{queue-wait,queue-wait-unknown-reason}.{jcs,sha256}` were copied
byte-for-byte from `cortexkit-exec-remote-types` 0.2.22,
`test-vectors/exec-remote-v1/progress/`. The crate archive SHA-256 is
`b092e07997eb492305acb0f3a069391591e4dff0f8dda929bbbdcd859b5b8ca9`,
as locked in `Cargo.lock`. The bash status tests verify the published digests
and send these bytes unchanged through the daemon's stream and AFT's decoder.

`return-chunked/two-files-executable-and-non-executable.{jcs,sha256}` were
copied byte-for-byte from `cortexkit-exec-remote-types` 0.2.23,
`test-vectors/exec-remote-v1/return-chunked/` (crate archive SHA-256
`5440c96eacd9800616f64c767487fcea31e9d8d055b9c7a489fc85bb997c2fed`). The
manifest marks a chunked file executable and an empty file non-executable.

`windows-caller/` was copied byte-for-byte from ck-motor's own recordings of a
caller on Windows (its README names the test that makes them). They cover a run
that returns a file and the refusal of a folder on a network share. Tests check
each `.jcs` against its `.sha256`, compare it with the readable `.json`, and
send the records through the whole remote task.
