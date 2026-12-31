# `program-input/v1` reader recordings

All paths, IDs and values are synthetic. JSON objects under `reply`, `pending`,
`without_reader`, `use_after_cancel` and `release` in [`use.json`](use.json) are
result bodies, without the enclosing response frame. It records both permissions
modes: fleet names the filed request and forwarded mode also carries the
base64url statement. Both modes show cancellation with a card open and with a
yes unused, a repeat cancellation, and a use of the cancelled start. `release`
is from a different, freshly approved start.

[`places.json`](places.json) records the successful check, add, confirm and
remove replies. The remove repeat and unchanged add and confirm do not ask
again. The changed confirm has the same place ID and new file facts.

[`refusals.json`](refusals.json) separates transport Error bodies from the objects
inside `result`. `file_refusals` applies to place operations and program use.
`place_result` covers the place-specific result refusals; place operations can
also return the file and applicable platform, home, setup, switch, value and
store refusals above. CLI exits and existing carrier refusals are described in
the [wire contract](../../../../../docs/wire-contract-v1.md#program-input).

[`unfiled.json`](unfiled.json) has the two answers for a start that filed no question. The
one with `reason` comes from Credential Vault 0.12.0 on: Approvals answered, and no app that
it knows can show the question. Older vaults send the one without `reason` in both cases.

- [List with every state and a program-only key](../../../../credentials-core/tests/fixtures/program-place-list-v1.json)
- [Add and confirm questions](../program-place-questions.json) and
  [phone confirm and remove questions](phone-questions.json)
- [Statements and cards](../../../../credentials-core/tests/fixtures/cingulate/secret-program-input-v1/statements.json),
  and [the app routes and answers](../../../../credentials-core/tests/fixtures/cingulate/secret-program-input-v1/routes.json)
- [Admin puts and an older vault's refusal](../../../../credentials-core/tests/fixtures/program_secret_put/README.md)
- [Phone deposit associated-data bytes and list](../program-secret-deposit-v1/README.md)

Regenerate `use.json` on Linux with the vault's test dispatcher. It normalizes
the generated request ID, key incarnation, temporary paths and file hash; the
test never launches the program.

```sh
CK_EMIT_SECRET_VECTORS=1 cargo test --locked -p claustrum-daemon --features credentials-core/test-support --lib program_input_reader_samples_cover_approval_release_and_cancel
```
