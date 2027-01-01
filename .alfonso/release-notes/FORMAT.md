# Release notes format

Every release's notes (`.alfonso/release-notes/vX.Y.Z.md`, published as the GitHub release body) follow this format. The v0.58.0 notes are the reference example.

```
# vX.Y.Z

<One sentence: what this version is about for a person who uses it.>

## New
- **<what the person sees or does>** <one line per feature>

## Better
- <one line per behaviour that changed>

## Repaired
- <one line per repair>

## Upgrading
- <an action a user must take; exact commands and keys; everything for developers>
```

This is the form that all CortexKit parts share since January 2027: Alfonso shows the texts side by side under Updates, up to a heading that starts with "Install", "Upgrading", "Download", "Files", "Going back" or "Checksums". Commands, setting keys, issue numbers and thanks with names belong below such a heading. Before 0.88.0 AFT used "Changes" and "Fixes".

Rules:
- **A point begins with what the person sees or does,** with the page or setting in bold, by the name it has in Alfonso. No file names, crate names or commit ids.
- **No headings for three points or fewer.**
- **A point that needs another part says so at its end:** "This needs Credential Vault 0.14.0."
- **One line per item, at most about 25 words where possible:** what changed for the user, not how it works inside. No mechanism explanations, and no internal vocabulary (component, train, slice or task names).
- **Group related fixes into one line** where a user would think of them as one thing.
- **Link to the docs for details** instead of explaining them in the notes. If the detail a user needs isn't in the docs, add it there.
- **Omit empty sections.**
- **Credit every reporter and contributor** by name below "Upgrading", with the issue number.
- **Build the notes from an inventory of every commit since the previous release,** grouped into user-visible changes. Check each change against the released code, not commit subjects: provenance merges list branches whose code never shipped. Leave out internal work (tests, CI, benchmarks, refactors) unless users feel it.
- **Each paragraph is a single source line.** GitHub renders release bodies with hard line breaks. `node scripts/check-release-notes.mjs <file>` must pass.
- As a guide, aim for under about 1,200 words even for a large release.

## Notes for the next release

Each landing PR records its user-facing line as its own file, `.alfonso/release-notes/next/<branch-name>.md` (one line, the same rules as above), instead of appending to `next-notes.md`. Separate files never conflict, so a PR merged ahead of another doesn't force a rebase. When cutting a release, fold `next-notes.md` and every file in `next/` into the release's notes, then empty them in the release PR. These lines are drafts: the inventory of commits is still the source of truth.
