# Bot requests on workflow runs: samples v1

`samples.json` holds `bot_request` calls for `gh run cancel`, `gh run rerun` and
`gh workflow run`, recorded through the facade and its REST transport against a fake
GitHub. The owner of the `gh` shim builds against them. All names are synthetic.

Each entry has `name`, `request` (the tool's `request` member), `github` (every call
GitHub got, with its answer; a null `response` is an empty body) and `reply`.

- `run-*` and `workflow-run*`: accepted requests. `workflow-run-outcome-unknown` is the
  exception: GitHub answers 500, and the same nonce never sends again.
- `github-*`: GitHub's refusals. `reason` is from a closed list; a wording that isn't on
  it, such as the missing permission, gives the status alone.
- `not-supported-yet`: what a bot gets until Service Connections carries a vault
  vocabulary with these requests.
- The others are malformed requests, refused before anything is sent. One more isn't
  here because of its size: inputs of more than 65,535 bytes, names and values together,
  give `request_field_forbidden{field: inputs}`.

Regenerate `samples.json` and `SHA256SUMS`, then review the diff:

```sh
PLEXUS_REGENERATE_BOT_RUN_SAMPLES=1 \
  cargo test --locked -p plexus-core --test it the_samples_for_the_gh_shim
```
