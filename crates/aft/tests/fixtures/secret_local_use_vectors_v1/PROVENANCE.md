# Secret local-use vectors provenance

Vendored unchanged from the CKCRED owner repository (`claustrum`).

- Tag: `secret-local-use-vectors-v1.1`
- Commit: `d8c204775c6de1576e78e4bcf20eb16fb7200ef5`
- Source directory: `crates/credentials-core/tests/vectors/secret-local-use-vectors-v1/`
- Digest algorithm: SHA-256 (verified before vendoring)

| File | SHA-256 |
| --- | --- |
| vectors.json | `daa5f74bcf8e5bcebe1ec6dd0137a4214dca19fceafe152438beb11f9bac965a` |
| README.md | `c242ec2067679b703363aa6913707c9e2f7bc8085157f665c23afeee5316ed46` |
| SHA256SUMS | `257d5e7d6b169a4d84ce0b555e5e74fe2b5ef727e2f80d609bbbc7b0993ed374` |

Request and reply byte records are compact RFC 8785 JSON. AFT tests compare the
parsed request and its encoded bytes with the pinned record, and retain approval
statement bytes unchanged. Phone deposit opening and envelope/signature
verification belong to the vault and phone, not this codec. Git proxy and Basic
location samples are absent from this local-use pack.
