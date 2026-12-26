# Late answers to cards about a saved secret (0.78.0)

Recorded from the real consent handler. The vault files a card for a saved secret and
later stops holding the agent's call. `consent.detach` tells Cingulate so, and an
answer that comes afterwards is told to the chat that asked. The rules are in the
[contract](../../docs/contracts/consent-requester-v2.md#cards-about-a-saved-secret-0780).

`cases.json` has these cases. Every exchange has `method`, `params` and `reply`, and
`notice` is the body of the `session.notice` that Cingulate sends, or `null`:

- `answered_after`: detach, then the person allows it until revoked. The notice names
  the chat from the statement's `scope` and the words of the choice.
- `answered_before`: the answer comes first. Detach then returns the answered card
  without `detached`, and nobody is told a second time.
- `expired_after`: detach, then nobody answers in time. The notice has no choice.
- `worker`: a `secret_use` card that a worker's call led to. The worker is told.
- `filed_by_a_module` (0.84.0): a module that needs the secret files the `secret_use`
  card itself, on the route of the chat that asked, and detaches when the agent's
  command has given up. That chat is told.
- `without_a_chat`: a permission for a bot. Detach is refused, and the card stays open.

All names, ids, keys and secrets are invented. To regenerate the files and
`SHA256SUMS`, run:

```sh
cargo run -p cingulate-vectors --example generate_vault_late_answers_vectors --locked
```

Append `-- --check` to compare without writing.
