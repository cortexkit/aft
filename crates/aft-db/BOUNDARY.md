# Database boundaries

The local-secret tables store pending-card identifiers and authorization-bound
SSH and Git rules. They do not store material or recipient private keys. The
daemon supplies liveness for rule lookup and an async withdrawal callback for
startup recovery; no SQLite lock remains held while that callback waits.

Schema 30 adds the two tables to schema 29. Older binaries refuse the upgraded
database. To go back to an older binary, restore a pre-upgrade backup. The
migration test also verifies that removing the added tables and restoring the
version row in a disposable database preserves the schema and data from 29.
