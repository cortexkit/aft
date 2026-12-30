# Choosing a folder on a file permission card

These are requests and replies from the real Approvals handler, filed in a
scratch store. Names, paths and device identities are invented. The test clock
and store instance are fixed, and the handler is told the sample home folder.

- `cards.json`: the same six folders through list, get and watch on the local
  desktop, paired app and phone, with and without `folder-choice`. It also shows
  a name written right to left, a suggested folder, a Windows drive and a share.
- `answers.json`: a narrower, suggested and wider answer; a refusal without the
  feature and a refusal of an unoffered id; the settled card for both kinds of
  app, requester reads and notice, and answer history.
- `refusals.json`: file requests that cannot offer folder choices.

Regenerate or check from the workspace root:

```sh
cargo run -p cingulate-vectors --example generate_folder_choice_vectors --locked
cargo run -p cingulate-vectors --example generate_folder_choice_vectors --locked -- --check
```

`SHA256SUMS` covers every file except itself. The tests pin the manifest and
regenerate the JSON from the handler.
