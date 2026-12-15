Upload objects needed by the current lock. Explicit history selectors replace
that set with objects from selected committed snapshots. Path filters apply
before content is <Tooltip tip="Selected paths with identical content IDs need only one object within the applicable storage destination. Different filenames or revisions can reference the same bytes." cta="Content identity" href="/concepts/how-gat-works#content-identity-is-independent-of-path">deduplicated</Tooltip>.

A broad push skips [mount-owned paths](/guides/consuming-gat-assets) and summarizes
each excluded mount. These exclusions alone leave the exit status at 0.
Gat reports uploads and objects already present separately for each remote.
Identical bytes routed to two remotes require a copy at each one.
If a later path has no destination, Gat finishes the uploads it already
started. When they succeed, the error reports how many copies were uploaded.

If a required object cannot be published because the local cache entry is
missing or corrupt, push reports the affected object once using a representative
path and its object ID. Use `-o` for full IDs. Push exits with status 1.
Other objects may already have been uploaded. If a current file outside a
mount still has its original content, run `gat add <path>` from the repository root.
For historical content, use `gat fetch --remote <name>` with the same path
and history options from a source that holds those bytes. Retry the original
push before sharing the Git commits. The report goes to stderr.

<Accordion title="Upload imported content explicitly">
  A selection rooted at or inside a mount can upload its objects.
  `--path .` still skips mounts; selecting a mount's path opts it in.
  See [mount ownership](/guides/consuming-gat-assets#local-modifications)
  before publishing imported content.
</Accordion>

Choose a [default remote](/set-up-a-remote#select-the-default), configure
[routes](/guides/using-multiple-remotes#remote-selection-at-a-glance), or pass
`--remote NAME`. Adding a named remote alone does not select it for transfers.

<Tip>
Run `gat push` before `git push` so collaborators can fetch the bytes referenced
by your commits. See [History selection](/concepts/history-selection) to publish
objects from earlier snapshots too.
</Tip>
