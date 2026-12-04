# Base boundaries

The local-secret wire codecs, caller identity checks, and proxy authorization
live here. The proxy trusts the caller only after checking the OS process and
image identity. `GitApproval` lets the shell supply credential-helper execution
and approval without making caller verification depend on the shell policy or
the daemon. `Approved` holds any released material until a synchronous handoff
while the authorization generation and consent runtime are both still live.
Its `PendingConsent` interface
settles or withdraws a card through the daemon without opening the database
from this crate.

Native AFT process creation uses `process_spawn`. The macOS lock covers setup
of a sudo password pipe and creation of its process, not waits or output drains.
