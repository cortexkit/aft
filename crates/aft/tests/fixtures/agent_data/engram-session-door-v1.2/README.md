These `session.read` refusals are copied from `contract-samples/engram-session-door-v1/`
in Engram at tag `engram-session-door-v1.2` (commit `b4ceeeef`). The upstream
`SHA256SUMS` manifest has SHA-256
`a497aa62e96fe3d052c5b5893d2abd13c59f650afbfecc8a22d40bf051245ed7`.

The unknown cut is retryable. The released cut, receiver-aborted cut and
source-aborted cut all refuse with `cut_takeover_closed` and must not be retried.
