# AFT read picture pages: sample set v1

The `read` view against catalog digest
`sha256:91c70fc8da7937f8c1acfa4d7b41c0ac4a716fde3a224d14124b65bcaaedc0e1`.
Both cases read a synthetic 4×3 PNG through AFT's native handler and keep the
exact `display.write` request sent by the production outbox. The second case
replays the record and reply without media, as in an older transcript.

## Recording

```sh
cargo test -p aft-subc --lib record_read_picture_samples -- --ignored --test-threads=1 --nocapture
```

Set `AFT_READ_PICTURE_SAMPLES_OUT` to an alternate output directory on a build
server with read-only tracked files. The recorder replaces that directory.

## Layout

- `tool-views/`: the single-pin `tool.views` answer for `read`.
- `calls/<case>/`: `input.json`, `reply.txt`, `case.json` and `001-record.json`
  follow the read-side sample format. Use `media.json` as `view.media`.
- `calls/read-picture/`: the page draws `Picture` with the one media item's
  `id`, the SHA-256 of `picture.png`, and does not draw `reply.txt`.
- `calls/read-picture-without-media/`: `media.json` is empty, the page has no
  `Picture`, and it draws `reply.txt` in the code block used by read revision 2.
- `SHA256SUMS`: SHA-256 of every other file. Record timings may vary.
