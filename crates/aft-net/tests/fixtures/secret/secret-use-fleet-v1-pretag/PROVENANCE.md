# Provenance

From the vault's repository (claustrum), handed over on 2026-12-24 before the tag
`secret-use-fleet-v1` was set. All files except this one are copied byte for byte, and
`SHA256SUMS` is the one that came with them.

`README.md` describes how the vault's real request handlers recorded the replies. AFT
replays the eight cases of `reserved:aft`; the other two belong to another module.

AFT departs from `README.md` in one point: when another `request_id` arrives before the
earlier card's `expires_at_ms`, AFT goes on waiting for the new card. A second command of
the same chat can have used up a one-time yes, and then nobody has answered this request.
