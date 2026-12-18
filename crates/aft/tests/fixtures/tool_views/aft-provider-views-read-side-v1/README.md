# AFT read-side views: sample set v1

Real requests and replies for the rows of `read`, `grep`, `search`, `glob`,
`outline`, `zoom`, `bash_status`, `bash_watch` and `bash_kill`, for Desktop,
the phone and Occipital to replay. Catalog digest `sha256:91c70fc8da7937f8c1acfa4d7b41c0ac4a716fde3a224d14124b65bcaaedc0e1`.

## Recording

```sh
cargo test -p aft-subc --lib record_read_side_samples -- --ignored --test-threads=1 --nocapture
```

Each call is registered under the pin `tool.views` serves for it, with no
test resolver, then run through AFT's native handler. Every display write
passes through the production `Outbox`, so each saved frame is the exact
`display.write` request AFT sends. The recorder evaluates each case's row
and page with occipital-lang and checks the row's title, second part and
right end (62 evaluations). File contents are synthetic, and the
temporary project root is written as `<fixture-root>` in replies.

## Layout

- `tool-views/`: the one-pin `tool.views` answer for each of the 13
read-side pins. Colons in pins become underscores.
- `calls/<case>/input.json`: the agent's arguments.
- `calls/<case>/reply.txt`: the reply as the agent saw it; the page shows it.
- `calls/<case>/case.json`: the tool, whether the call failed, and the row's
expected title, second part and right end. Bash task records also carry
the task's masked command when it is one line of at most 200 bytes;
the rows don't draw it yet.
- `calls/<case>/001-*.json`, …: each display write in order, named by kind.
Served pins publish a record (and a completion after a held call),
never a detail: the page shows `reply.txt`, which the apps already hold.
- `SHA256SUMS`: SHA-256 of every other file. Timings and task ids change
between recordings.

## Cases

`read-file`, `read-lines`, `read-one-line`, `read-picture`, `read-folder`, `read-not-found`, `read-not-allowed`, `read-failed`, `read-issue`, `read-pull-request`, `grep-matches`, `grep-no-matches`, `search-results`, `search-no-results`, `glob-files`, `glob-no-files`, `outline-file`, `outline-folder`, `outline-not-found`, `zoom-symbols`, `bash-status-running`, `bash-status-exit-0`, `bash-status-exit-101`, `bash-status-stopped`, `bash-status-not-found`, `bash-watch-exit-0`, `bash-watch-still-running`, `bash-watch-timed-out`, `bash-kill-stopped`, `bash-kill-already-finished`, `bash-kill-not-stopped`
