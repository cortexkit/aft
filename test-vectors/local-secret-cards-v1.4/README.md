# Local secret approval cards v1.4

The production AFT encoder generates these synthetic `consent.request` params.
Ordinary cards include both the revised English and the matching `words` for
peers that support `card-words/v1`. The typed input public key is the fake
recipient from sealed-text-v1.1. No sample uses live credentials.

Compared with v1.3, the ordinary cards change only displayed text and add
`words`; option IDs, authority, targets, and untrusted facts are unchanged.
The two vault cards remain byte-for-byte identical, including the request IDs
and statements for `sudo_password-local` and `ssh_sign-local` from
[Claustrum's vault vectors](../../crates/aft/tests/fixtures/secret_local_use_vectors_v1_2/vectors.json).

| Case | Choices |
|---|---|
| `sudo-typed.json` | send (once), decline |
| `sudo-vault.json` | once, decline (vault statement) |
| `ssh-agent.json` | once, hour, session, decline |
| `ssh-vault.json` | once, hour, session, decline (vault statement) |
| `ssh-passphrase.json` | send (once), decline |
| `git-push.json` | once, hour, session, decline |
| `git-fetch.json` | once, hour, session, decline |

Check (default, fails on drift):
`cargo test -p aft-subc --lib -- local_secret::approval::tests::card_samples_match_production_encoder`

Regenerate intentionally: prefix that command with `AFT_UPDATE_LOCAL_SECRET_CARDS=1`.
To generate outside the source tree, also set `AFT_LOCAL_SECRET_CARDS_OUTPUT_DIR=<directory>`.
The SHA256SUMS file covers the request JSON files, in the table order.
