# secret-rules

The single definition of the `{{ck-secret:<label>}}` placeholder, its key
location rules, host/port/path matching, response scrubbing, the audit record,
and the program eligibility rule for passwords on stdin, shared by AFT and
basal. The crate has no AFT dependency and performs no I/O.

Every rule below is exercised by committed JSON vectors under `vectors/`; the
vectors are the acceptance artifact, the Rust tests only drive them.

| Module | Spec item | What it owns |
| --- | --- | --- |
| `placeholder` | P1 | parsing, scanning, prefix detection, the single definition every other module uses |
| `location` | P2, P4 | `bearer` / `header` / `query` / `json` locations, refusals, request evaluation |
| `material` | P3 | key admissibility and per-location encoding |
| `target` | M1, M2, M4 | host/scheme/port matching, path normalization, origin/absolute form, CONNECT authority |
| `redirect` | M3 | re-evaluation of every hop |
| `scrub` | S1, S2 | encodings of a key and a streaming scrubber with an overlap window |
| `audit` | A1 | audit record v1 |
| `scope` | vault multi-host scopes | strict input parse, stored decode, literal target matching and pinned PSL identity |
| `program_place` | saved password on stdin | eligibility of the chosen and resolved program at selection and at each use |

`vectors/secret_rules_scope.json` holds the vault scope cases and
`vectors/secret_rules_address.json` the proxy-side cases for IP addresses.
`vectors/program_place.json` holds the program eligibility cases, including
native clients and script wrappers with the same name.

Vector file names are the contract: each group has committed inputs and
expected outputs, so a behavior change shows up as a vector diff rather than
as a silently rewritten test.

`audit::AuditRecordV1` deliberately keeps `origin` as an opaque string the
caller renders (a task id or `<fetch call id>#<hop>`); the crate never sees a
URL, a query string or a body. Its text fields are still caller-supplied, so
the record has no `Serialize` impl and is written only through
`to_json_line_with_keys` (or the one-key `to_json_line_with_key`), which
refuses a record whose text fields hold any of the keys passed to it, raw or
in any spelling the scrubber decodes. The guarantee covers the keys the caller
passes, so a caller passes every key it holds. `Debug` on the record prints
field lengths, not field text.

## Where a key may go

`authorization_bearer` fills an `Authorization` value that is exactly
`Bearer <placeholder>` or `token <placeholder>`: the word in any case, one
space, and nothing else. GitHub's `gh` writes `token`. Every other word, and
`Token token="..."`, is left alone. Audit records call both words `bearer`.

The word goes out as the program wrote it, so a caller must not write its own:

- `HeaderEdit::replacement` for a whole value already starts with that word.
- `encode_for_location` takes the word as its last argument. Get it with
  `bearer_scheme(value)` from the `Authorization` value of the request. At other
  locations the argument is ignored; pass `b""`.
- A caller that splits the value itself and passes only the credential
  (`HeaderField::bearer_credential`) keeps the word it found.

`can_be_filled(request, label)` says whether any location at all could take the
key. Ask it before the vault, so that no person gets a card for a request that
can't work. The key's real location comes with the release: if
`RequestOutcome::substituted()` is false then, don't send the request.

### Changes for callers

- 0.75.0: `encode_for_location` needs a fourth argument, the word before the key
  from `bearer_scheme`; code written for an older version doesn't compile until
  it passes it.
- 0.75.0: `RequestRefusal` has the new value `LoneSurrogate`. The JSON body is
  fine except for half of a surrogate pair (such as `\ud83d` alone). No key goes
  into such a body, but a caller may send it unchanged.

## Vault scopes

`scope::SecretScope::parse_input(kind, fields)` accepts only scope fields:
`host`/`path_prefix`, `rules`, `origin`, or `origins`. Transport metadata and
location remain the caller's responsibility. It checks shape, count, entries in
sent order, exact-rule singletons, duplicates, and then the public suffix policy;
`ScopeRefusal::code()` maps refusals to `invalid_params` or `limit_exceeded`.
Successful scopes emit canonical fields through `to_value()`.

A rule (the single `host`/`path_prefix` form or an entry of `rules`) may also
name:

- **One port.** `port` is an integer from 1 to 65535 beside `host`; absent means
  443. There are no ranges or lists. Input may spell out 443, but `to_value()`
  never writes it, so scopes without a port keep their bytes. Rules are ordered
  by host, then prefix, then port number (443 when absent), and two rules that
  differ only in the port are different rules.
- **An IP address as `host`,** in one spelling only: dotted decimal IPv4 without
  leading zeros (`192.0.2.10`), or compressed lower-case IPv6 (RFC 5952)
  without brackets (`2001:db8::1`). Every other spelling is refused, never
  translated, including names made only of numbers, such as `127.1` or `0x7f.1`,
  which resolvers read as addresses. An address takes no `*.`, and the public
  suffix policy doesn't apply to it. Private networks are allowed. These are
  refused: `0.0.0.0/8`, `127.0.0.0/8`, `169.254.0.0/16`, `224.0.0.0/4`,
  `255.255.255.255`, `::`, `::1`, `fe80::/10`, `ff00::/8`, and IPv6 addresses
  that carry an IPv4 address (`::/96`, `::ffff:0:0/96`,
  `::ffff:0:0:0/96`, `64:ff9b::/96`, `64:ff9b:1::/48`, `2001::/32`,
  `2002::/16`).

`origin` and `origins` have neither: a login origin is a name on port 443.

`decode_stored` instead requires canonical order and both `host` and
`path_prefix` in emitted rules, refuses an explicit port 443, treats empty
prefixes as absent, and never consults the PSL. `matches` compares one concrete
`UseTarget` without decoding paths, for both legacy and extended scopes. The
target's port must equal the rule's, and an address matches only in the spelling
above. The proxy side (`target`, `redirect`, `LabelRule`) writes IPv6 hosts in
brackets, as in a URL, so a caller removes them for a `UseTarget`. These vault rules are separate from the existing proxy wire
normalization in `target`. For the vault's `admin.secret_put` operation, callers
omit null legacy optional fields before parsing. For `secret.deposit` requests
from the phone, callers preserve field presence even when a value is null.

The creation-only PSL is parsed once lazily, including PRIVATE, wildcard and
exception rules, with IDNA conversion. `scope::PSL_SNAPSHOT` exposes its URL,
date and SHA-256. The unmodified file `src/scope/public_suffix_list.dat` is
MPL-2.0, from publicsuffix/list commit
`ab73a956765706dc3f42dbac5c7e48df2297e1ac`; its original license header is
preserved. Programs embed `public_suffix_rules.txt`, the same rules without the
comments, under the same license. The rest of this crate remains MIT. Tests pin
the list's SHA-256 and compare the two files.
