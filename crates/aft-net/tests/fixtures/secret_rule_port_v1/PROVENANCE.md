# Provenance

`targets.json` and `use.json` are copied byte for byte from the Credential Vault
repository, folder `crates/credentials-module/tests/fixtures/secret-rule-port-v1`,
commit `8cb02df9`, before a tag was set. `SHA256SUMS` was made from the copies.

They are recorded requests and replies of the vault's own handlers for API keys whose
rule names a port or an IP address. The replies stand without the `result` member that
wraps them on the wire. All names, addresses, ids and keys in them are invented.

`targets.json` holds `secret.targets` calls. `use.json` holds, for each key,
`secret.use` before and after the person's approval, and the refusal for the same
address on another port.
