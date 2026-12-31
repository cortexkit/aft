# Governed publication

## Publication outcomes and crates.io retries

A release tag builds nothing. It publishes the files of a manual run of
`release.yml` that built, signed and tested the same source. The job
`Find the tested build` (`scripts/release-tested-run.py`) finds that run: its
commit is the tagged one or an ancestor with an equal Git tree, all its jobs
succeeded, its files haven't expired, and no other run qualifies. On Linux x64,
macOS ARM64 and Windows x64, the shipped program must pass its service smoke and
the upgrade from the previous public installer. The run must also build the
installer assets and rehearse release packaging. A skipped step is not a pass.
The files listed in `PUBLISHING_ONLY` and the notes in
`benchmarks/aft-search/slice-descriptors/` may differ. They do not change the
files to publish, so a fix in them needs no new build.
`scripts/release.sh` asks the same script before it creates the tag. Start such a
run with `gh workflow run release.yml --ref <branch>`. Its files last 14 days.

`gh workflow run release.yml --ref <branch> -f rehearse_publishing=true` rehearses
the publishing jobs with those files, up to the steps that make something public.

On a release tag, crates.io publication and the GitHub release require the
exact-commit CI gate and the tested build. GitHub does not wait for crates.io.
A crates.io refusal or outage fails `Publish to crates.io` and leaves the
Actions run red, but it does not stop the GitHub release.

`scripts/release.sh` stops after tagging; it does not wait for publication.
Use `scripts/wait-release.sh <tag>` to monitor the release run. The waiter does
not cancel the other publications when crates.io fails. Once the run finishes,
it reports when GitHub succeeded but crates.io failed, and still exits
1. Other blocking job failures retain fail-fast cancellation. Check the named
jobs before treating a red run as a complete release failure.

The GitHub release includes `release-manifest.json` alongside the `ck-aft` ZIPs
and checksum sidecars. Its `requires_core` is the oldest `ck-subc` version this
AFT release can register with. To change the floor for future releases, edit
`REQUIRES_CORE` in `scripts/release-installer-assets.py` before tagging. The
release job checks the ZIP inventory, digests, archive contents and manifest
before uploading them to the draft. The manifest records the tested binary's
version output for `ck setup` to check after installation. Its `stores` and
`formats` tell `ck upgrade` which database to copy and which data formats an
undo must be able to read; the numbers come from the tested binary's
`aft --formats`.

The installer ZIPs cover ARM64 and x64 on macOS, Linux and Windows. Each ZIP
contains `ck-aft` and `THIRD-PARTY-NOTICES.md`. macOS puts these inside the
signed app; Windows puts `ck-aft.exe`, `aft-mxc-launch.exe` and the notices at
the ZIP root. The release job generates the notices for the binary's Rust
target and checks them in the finished ZIP. GitHub also publishes the
platform notices, debug symbols, `module-aft.md` and `causes-aft.json`.
Standalone programs and their aggregate checksums are not published.

After the GitHub release exists, retry crates.io without rebuilding, rerunning
tests or republishing the GitHub release:

```sh
gh workflow run crates-retry.yml --ref main -f tag=vX.Y.Z
gh run list --workflow crates-retry.yml --limit 5
gh run watch <retry-run-id> --exit-status
```

For a 0.x tag, select the `0.x` branch instead. In GitHub Actions, select
**Retry crates.io publication**, choose the branch and enter the existing tag.
The workflow must already be available on the default branch. It refuses absent
or draft GitHub releases, checks out `refs/tags/<tag>` as the publication source,
syncs the manifests to that tag's version, and runs only the crates.io publish
job. Retry tooling comes
from the selected workflow revision so tags older than the retry helper work.
The shared publisher retains the leaf-crate ordering, sparse-index wait and
`already exists` skips, so a partial publication can be retried safely. It does
not create or move a tag, change the released source or repair the original
run's red conclusion. If crates.io still refuses the unchanged package (for
example, its size limit), a retry will remain red until that refusal is resolved.
