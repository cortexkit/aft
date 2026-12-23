# Bots that AFT may not use, version 1

Tag: `github-bindings-unusable-v1`.

For a repository without a bot, AFT's `gh` filter lets a Fonso use the person's
own GitHub sign-in. It reads which repositories have a bot from two reads. Both
leave out a bot that AFT has no permission for. So that this never looks like
"no bot here", both also name such bots in `unusable`. Only AFT
(`reserved:aft`) gets this member.

The replies were recorded from the real handlers by the test
`bots_without_a_permission_are_named_for_aft`. `app-x` belongs to `agent-x` and
`o/x`; `app-y` belongs to `agent-y`, `o/a` and `o/z`. Between "before" and
"after", AFT's permission for `app-y` was revoked.

| File | Read | What it shows |
|---|---|---|
| `list-before.reply.json` | `github.bindings.list` | every bot can be used, `unusable` is `[]` |
| `list-after.reply.json` | `github.bindings.list` | `o/a` and `o/z` moved to `unusable`, and the generation moved |
| `agent-before.reply.json` | `bindings.read_for_agent` for `agent-y` | the same bot before |
| `agent-after.reply.json` | `bindings.read_for_agent` for `agent-y` | no usable repository, two unusable ones |
| `other-agent-after.reply.json` | `bindings.read_for_agent` for `agent-x` | another Fonso's lost bot isn't named here |
| `synthetic-unknown-reason.reply.json` | `github.bindings.list` | written by hand: a reason that this version doesn't know |
| `synthetic-both-lists.reply.json` | `github.bindings.list` | written by hand, never sent: a repository in both lists |

- `unusable` is always there for AFT. A reply without it is from an older
  version, which doesn't say anything about such bots.
- `reason` is `no_permission`: AFT has no live permission for the bot. Later
  versions may add reasons. Every row means: don't write there, with the bot or
  as the person.
- A retired Fonso's bot is in neither list. Nobody posts as that bot any more.
- The generation moves when such a permission is given, taken away, or gets
  another end date. It doesn't move when a permission reaches its end date.

`SHA256SUMS` covers every JSON file. To record the replies again, run the test
with `PLEXUS_REGENERATE_GITHUB_BINDINGS_UNUSABLE=1` and update the checksums.
