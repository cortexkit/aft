# Cingulate consent decoder fixtures

Copied byte for byte from `https://github.com/cortexkit/cingulate` at
`6806844406a484d9588662359123886897e23533`:

- `sealed-text-filing-request.json`: `test-vectors/sealed-text-v1.1/filing-request.json`.
- `secret-local-use-vectors.json`: `test-vectors/secret-local-use-v1.1/vectors.json`.

The latter contains vault statements, not a filing envelope. The test wraps each
unchanged `approval_required.json` request id and statement in the closed
`secret_use.items` filing shape documented in `docs/contracts/consent-requester-v2.md:595-604`.
It compares the resulting request bytes with AFT's vault card encoder and passes
each through the real decoder. All keys and material are upstream test data.
