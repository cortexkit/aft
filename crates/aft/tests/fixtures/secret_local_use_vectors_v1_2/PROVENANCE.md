# Secret local-use vectors provenance

Vendored unchanged from the vault owner repository (`cortexkit/claustrum`).

- Tag: `secret-local-use-vectors-v1.2`
- Tag object: `589b750cd9ba9d0dcfc246aa3feb807f2c8ce391`
- Commit: `54535076690efbb116bedead5f3a8ac5970c15bc`
- Source directory: `crates/credentials-core/tests/vectors/secret-local-use-vectors-v1.2/`
- Digest algorithm: SHA-256 (verified before vendoring)

| File | SHA-256 |
| --- | --- |
| vectors.json | `02b6c9a5cff3f67434e9d74a6d510ca9ee81c7118002b3767dfe6250359f1e18` |
| README.md | `c798ff7263fa698244c03a1e7ace792fe483e59882bc7d859f47666ba44ae780` |
| SHA256SUMS | `6d5d00f897425709b1796813ae1d40b654da2092c40152e803d79e3c7ddb0b56` |

SSH requests and statements no longer carry `purpose`; sudo cases remain byte
identical to v1.1. The statement format remains `ck-secret-local-use-statement/v1`.
Request and reply byte records are compact RFC 8785 JSON. AFT tests compare the
parsed request and its encoded bytes with the pinned record, and retain approval
statement bytes unchanged. Phone deposit opening and envelope/signature
verification belong to the vault and phone, not this codec.
