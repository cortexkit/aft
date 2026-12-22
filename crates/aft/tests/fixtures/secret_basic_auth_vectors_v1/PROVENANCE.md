# Secret Basic sign-in vectors provenance

Vendored unchanged from the CKCRED owner repository (`claustrum`), using `git show`
at the pinned commit rather than reading the source checkout's working tree.

- Tag: `secret-basic-auth-vectors-v1`
- Commit: `d8c204775c6de1576e78e4bcf20eb16fb7200ef5`
- Source directory: `crates/credentials-core/tests/vectors/secret-basic-auth-vectors-v1/`
- Digest algorithm: SHA-256 (verified before vendoring)

| File | SHA-256 |
| --- | --- |
| vectors.json | `f126a8ccfee6756872eee829032aac6c94f4f17cea8fe3d1b984f1aa60917be7` |
| README.md | `74bdde295fd35ce20cc6aac6675e06a35d10559ce6a7ffd925318dfab632ecc6` |
| SHA256SUMS | `940e1876a2b17d01b7dd89fa07fdeb0aa3cc69d3c656c7c5f41487a842cd1106` |

Every raw file listed in SHA256SUMS was also read from the pinned commit and its
hash verified before use. The keys and tokens are public test-only values.

AFT compares all named and nameless `secret.use` request bytes, including the
not-found and ambiguous cases, and decodes approval-required, release and refusal
replies. Approval statement bytes remain opaque. Basic user-id grammar is checked
against the producer's validation records. The `secret_basic_auth_disabled`
refusal remains an existing typed vault-unavailable refusal, without new
agent-visible text or enabling the vault's default-off setting.

Phone deposit, operator put, approval signing and approval-result records belong
to the phone and vault, not AFT's request/reply codec. Their bytes and hashes are
verified, but AFT does not implement those producer-side operations here. The
vault constructs no Basic header; AFT retains the released token's exact bytes in
zeroizing memory, including NUL, non-UTF-8, colon and newline bytes.
