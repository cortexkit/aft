# A request that closes because the person stopped the Fonso

These are requests and replies from the real Approvals handler, filed in a scratch
store with a fixed clock. Names, paths and device identities are invented.

A person presses Stop while a request is open. The module that filed it calls
`consent.withdraw` with `reason: "person_stopped"`. `cases.json` has one entry for each
kind of request, and each entry has the filing, the withdrawal, what the requester and
every app read afterwards, and a yes that comes too late.

- `ordinary_card`: a card of kind `consent`.
- `ordinary_card_after_detach`: the same card after `consent.detach`. Its
  `consent_answered_notices` is empty: that notice wakes the Fonso, and the person has
  just stopped it.
- `file_question`: a question about a file, whose id starts with `acc_`.
- `command_outside_the_sandbox`: a card of kind `sandbox_escape`.

Apps read `withdrawnReason: "person_stopped"` and can say "You stopped this." An app that
doesn't know the word shows its ordinary text for a withdrawn request.

Regenerate or check from the workspace root:

```sh
cargo run -p cingulate-vectors --example generate_person_stopped_vectors --locked
cargo run -p cingulate-vectors --example generate_person_stopped_vectors --locked -- --check
```
