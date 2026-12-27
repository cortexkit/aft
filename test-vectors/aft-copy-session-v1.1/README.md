# AFT `agent_data.copy_session` vectors

Each JSON file pairs the daemon management request body with the response body.
Refusal bodies are carried in daemon error frames. The caller is daemon-stamped
`reserved:prefrontal` except in `not-allowed.json`, which uses a direct principal.

`/projects/chat/subfolder` stands for an existing folder in a registered project;
the test substitutes an absolute path in its temporary checkout. `already-done`
and `request-key-conflict` follow `done` in the same store. `target-not-empty`
uses another key against that same target. Other cases use their own setup.

The handler test `copy_session_wire_vectors` checks all eight pairs. To regenerate
the files from that handler, set `AFT_UPDATE_COPY_SESSION_VECTORS=1` when running
`cargo test -p aft-subc --lib -- copy_session_wire_vectors`.

Since v1, a refusal that a person can act on carries `detail.causes` (`cortexkit-causes`).
Nothing else changed; `aft-copy-session-v1` stays for older readers.
