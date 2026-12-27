# The facts of a card's texts

[`cards.json`](cards.json) records filings and replies from Approvals. The cards
cover a spending limit, a mail plugin, calendar picks, an automation update,
a password field and a command that the filer could not read in full. An app
that can't sign sees the mail choice for this computer. An app that can't run
the check on the send choice doesn't get that choice. The command keeps its
English note, which Approvals writes alongside its phrase. A second command
outside the sandbox shows the card without the note. `sandbox-always-app` and
`sandbox-always-label-app` are the same card for an app that compares the label of its
lasting answer and for one that shows it as it comes. The module's own read of the
calendar card (`picks-requester-get`) has no `words`.

Permission examples cover one file, a folder and everything in it, paths in
one or separate folders, and a command. They show a worker's choices, a quick
session, a macOS permission, and the same request before and after the asker's
name is known. The filer describes its reason or steps with a phrase, or uses
`as_written` for the worker's own words. A hidden character is replaced in both
the no-answer text and its phrase values. A path with a line break and a filing
without any words for its reason both leave their cards in English without
`words`.

The spending request is filed again with another phrase for the same title; it
gets a new id. Five filings show what is refused: too few facts, one too many,
an unknown join, a thing without a name and `words` on a command outside the sandbox.
Two permission filings are refused: one omits words for the reason; the other
includes words for a text that it doesn't file.

See the [requester](../../docs/contracts/consent-requester-v2.md#the-facts-of-a-cards-texts-0890)
and [app](../../docs/contracts/consent-phone-v2.md#the-facts-of-a-cards-texts-0890) contracts.

```sh
cargo run -p cingulate-vectors --example generate_card_words_vectors --locked
cargo run -p cingulate-vectors --example generate_card_words_vectors --locked -- --check
```
