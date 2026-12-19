# Daemon boundaries

The daemon implements the shell's local-secret `approval::Provider`. It owns
consent RPCs, checks scope and runtime liveness, and uses `aft-db` to recover
pending cards and persist rule leases. It implements aft-net's `PendingConsent`
for the lifetime of a delivery card, without giving the proxy or launcher a
consent transport or SQLite connection. Runtime loss and scope revocation
stop custody transfers before cleanup starts.
