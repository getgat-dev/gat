Compare tracked paths and content IDs across <Tooltip tip="Git commit identifiers such as a branch, tag, commit hash, or HEAD~2. Gat reads the lock at each selected commit to compare file versions." cta="Resolve ambiguous names" href="/concepts/history-selection#when-a-branch-and-tag-share-a-name">revisions</Tooltip>.
This shows which file versions changed, not differences within binary contents.
With fewer than two revisions, the right side is the working lock: the current
`gat.lock` on disk, shown as `working lock`. Diff never reads working files; run
{{command:add}} first to include unrecorded edits, or `gat sync --dry-run` to find them. Mount-owned entries show their mount name.

Rows use `A` for added, `M` for modified, and `D` for removed paths. Use
`gat diff -o` to see every changed path.

| Revisions supplied | Comparison |
| --- | --- |
| None | `HEAD` against the current lock. |
| One | That revision against the current lock. |
| Two | The two committed snapshots. |

Gat validates both complete locks before reporting changes. A path filter
cannot hide a malformed row or a file/directory conflict in another shard.
Gat stores recent validation results in `gat-validated-locks` in the local
Git directory. It can skip unchanged shards when a previous validation and
the changed paths rule out conflicts. The first comparison of unfamiliar
revisions may read every shard. You can delete this file at any time.
Diff changes no Gat state, so comparisons also work in a read-only repository.
If a mount change was interrupted, a comparison with the working lock stops and
asks you to run `gat mount list`, which finishes that change.

To compare the working lock with Git’s staged lock, use {{command:status}}. For the commit and upload sequence,
see [Branching and merging](/guides/branching-and-merging#typical-workflows).
