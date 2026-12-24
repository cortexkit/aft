# Bot requests on workflow runs: samples v1

`samples.json` holds `bot_request` calls for `gh run cancel`, `gh run rerun` and
`gh workflow run`, recorded through the facade and its REST transport against a fake
GitHub. The owner of the `gh` shim builds against them. All names are synthetic.

Each entry has `name`, `request` (the tool's `request` member), `github` (every call
GitHub got, with its answer; a null `response` is an empty body) and `reply`.

- `run-*` and `workflow-run*`: accepted requests, except for the ones named below and the
  malformed ones. Before a repeat (`run-rerun*`), `github` shows the read of the run, and
  for one job the read of the job before it. The other requests read nothing.
- `workflow-run-outcome-unknown`: GitHub answers the write with 500, and the same nonce
  never sends again.
- `run-rerun-from-fork`, `run-rerun-failed-from-fork`, `run-rerun-job-from-fork` and
  `run-rerun-fork-deleted` (GitHub sends `head_repository: null`): the run's code comes
  from a fork, so the repeat is refused with `run_from_a_fork` and never sent. The same
  nonce gives the same refusal; `detail.message` says what a person can do.
- `run-rerun-read-failed`: GitHub answers the read of the run with 500. Nothing was
  written, and the same nonce may try again. A read that gets 404 or 403 is retryable in
  the same way, with `vendor_rejected{status: 404}` or `vendor_rejected{status: 403}`.
- `github-*`: GitHub's refusals. `reason` is from a closed list; a wording that isn't on
  it, such as the missing permission, gives the status alone.
- `not-supported-yet`: what a bot gets until Service Connections carries a vault
  vocabulary with these requests.
- The others (their `reply` names the field) are malformed requests, refused before anything is sent. One more isn't
  here because of its size: inputs of more than 65,535 bytes, names and values together,
  give `request_field_forbidden{field: inputs}`.

Regenerate `samples.json` and `SHA256SUMS`, then review the diff:

```sh
PLEXUS_REGENERATE_BOT_RUN_SAMPLES=1 \
  cargo test --locked -p plexus-core --test it the_samples_for_the_gh_shim
```
