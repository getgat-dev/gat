Upload objects needed by the current lock. Explicit history selectors replace
that set with objects from selected committed snapshots. Path filters apply
before content is <Tooltip tip="Selected paths with identical content IDs need only one object within the applicable storage destination. Different filenames or revisions can reference the same bytes." cta="Content identity" href="/concepts/how-gat-works#content-identity-is-independent-of-path">deduplicated</Tooltip>.

A broad push skips [mount-owned paths](/guides/consuming-gat-assets) and lists
each skipped mount. With routes to several remotes, each remote receives the
objects its paths need. The counter advances once per eligible file, including
files that share an object or already have a remote copy. With a history
selector, it counts each object once per destination. If a push fails partway,
completed uploads stay in place and you can run it again.

<Accordion title="Content is missing or corrupt in the local cache">
  Push checks the destination first. If both the remote and cache lack an
  object from the current lock, Gat tries to recover it from a matching working
  file. History-only pushes use the cache.

  If an object is still missing or corrupt, use `gat fetch --remote NAME` with
  the same path and history options to get it from a remote that has it. Then
  retry the push before sharing your Git commits.
</Accordion>

<Accordion title="Upload imported content explicitly">
  A selection rooted at or inside a mount can upload its objects.
  At the repository root, `--path .` still skips mounts. Selecting a mount's
  path opts it in.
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
