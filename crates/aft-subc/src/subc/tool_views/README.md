# Served tool views

`served.json` is the committed lookup table for `tool.views` responses and the
snapshot of views published to the display bus. It stores input schemas by
schema digest and shares templates and record schemas across pins. Notice views
are maintained separately.

Edit the current `.ui` sources or the tool catalog, then run the generator from
the repository root:

```sh
AFT_SERVED_TOOL_VIEWS_OUT=crates/aft-subc/src/subc/tool_views/served.json \
  cargo test -p aft-subc --lib regenerate_served_tool_views -- --ignored
```

On the build server, set `AFT_SERVED_TOOL_VIEWS_OUT` to a writable path and copy
the result back. Review and commit the regenerated file with the source change.
The generator keeps retired pins, raises the revision of each changed manifest,
and starts a new pin at the highest revision of its template family. Do not
edit the generated revisions by hand.
