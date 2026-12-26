# A waiting message whose account is refused

Each pair is the caller's `session.send_status` and `run.status`. An isolated test submitted
a message with `idle_start`, received `pending` and let the actor handle a synthetic, transient
account refusal. The reader returned the result values from the actual store. The recorder
wrapped each in `result`. These are not transport captures. No run started and no message was
delivered in any of the four cases. Times and names are synthetic; each pair is a separate chat.

- `old`: 0.4.288 (`4182154ab`), `finished` with `reason: error` and no `delivered`.
- `new`: private writer only, based on the 0.4.292 working tree. `not_delivered` with
  `reason: routing_refused`. This is a refusal, not an account wait. A message still waiting
  for an account remains pending. No shipping version is implied.

`empty` is an exhausted pool, `held` an account on hold, `busy` a concurrency limit and
`cooldown` a route blocked by quota or cooldown. Read the structured errors, not the text.
Only `busy` has `error.resets_at_ms`. Values inside `routing_detail` are not necessarily
provider reset times.
