# A card for a saved key that waits for a day, v1

For the apps that show and answer approval cards: Alfonso Desktop, iPhone and Android. The
vault asks for an API key or a website login of a worker with a `secret_use` card, and that
card waits for its answer for 24 hours. These are the card as the vault files it, an answer
that comes hours later, and what the vault makes of it, all from the vault's real handlers.

Nothing in the card's form is new. Three things follow from the longer wait:

- The end is `request_expires_at_ms` in the statement. Take it from there and never add ten
  minutes to the time of the card. Cards for SSH, `sudo` and a deletion, and cards that offer
  a permission from a signed record (`kind: "grant"`), still end after ten minutes.
- `issued_at_ms` in the envelope is the time of the yes, not of the card. A permission for
  "once" ends 10 minutes after the yes and one "for a day" 24 hours after it.
- A yes counts until just before the end. The vault refuses one at or after it.

Each case in `cases.json`:

| Member | Meaning |
|---|---|
| `first_use` | The call that needs the secret, and the vault's reply. |
| `filing` | The vault's `consent.request` to Approvals. |
| `statement` | The statement of the card, decoded from `statement_b64url` in `filing`. |
| `repeat` | The same call one millisecond before the yes: still the same request and end. |
| `answer` | The yes: the envelope, its exact bytes, and the phone's signature over them. |
| `permission_expires_at_ms` | When the permission from this yes ends. |
| `last_use` | A use in the last millisecond of the permission. |

| Case | The yes |
|---|---|
| `once_after_five_hours` | "Once", 5 hours after the card |
| `for_a_day_after_five_hours` | "For a day", 5 hours after the card |
| `once_in_the_last_millisecond` | "Once", just before the card ends |

Every time is given and starts at 1,766,000,000,000. Names, ids and keys are invented, and the
released key is left out. A replay has to use the times of the file, not the clock of the
machine.

Record `cases.json` and `SHA256SUMS` again on the build server:

```sh
CK_EMIT_SECRET_VECTORS=1 cargo test --locked -p claustrum-daemon --features credentials-core/test-support --lib secret_card_day_samples_are_pinned
```
