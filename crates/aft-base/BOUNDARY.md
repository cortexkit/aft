# Base boundaries

`local_secret_types` holds only the local-secret records that `aft-db`
persists: the authorization stamp, pending cards, rule leases and the Git
operation. Delivery, codecs and caller checks live in `aft-net`.

Native AFT process creation uses `process_spawn`. The macOS lock covers setup
of a sudo password pipe and creation of its process, not waits or output drains.
