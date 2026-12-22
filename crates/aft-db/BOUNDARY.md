# Database boundaries

The local-secret tables store pending-card identifiers and authorization-bound
SSH and Git rules. They do not store material or recipient private keys. The
daemon supplies liveness for rule lookup and an async withdrawal callback for
startup recovery; no SQLite lock remains held while that callback waits.

The two tables are additive and unversioned. Writable opens create them, the
database stays at schema 29 and the reader floor is unchanged, so an older
binary keeps opening the database and ignores them. Read-only paths must accept
a database without them.
