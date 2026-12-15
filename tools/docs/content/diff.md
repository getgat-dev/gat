Compare tracked paths and content IDs across <Tooltip tip="Git commit identifiers such as a branch, tag, commit hash, or HEAD~2. Gat reads the lock at each selected commit to compare file versions." cta="Resolve ambiguous names" href="/concepts/history-selection#when-a-branch-and-tag-share-a-name">revisions</Tooltip>.
This shows which file versions changed, not differences within binary contents.
With fewer than two revisions, the right side is the working lock: the current
`gat.lock` on disk, shown as `working lock`. Diff never reads working files; run
{{command:add}} first to include unrecorded edits, or `gat sync --dry-run` to find them. Mount-owned entries show their mount name.

The heading counts all changed paths in the selection. Rows use `A` for
added paths, `M` for modified content and `D` for removed paths. Use
`gat diff -o` to see every changed path.

| Revisions supplied | Comparison |
| --- | --- |
| None | `HEAD` against the current lock. |
| One | That revision against the current lock. |
| Two | The two committed snapshots. |

To compare the working lock with Git’s staged lock, use {{command:status}}. For the commit and upload sequence,
see [Branching and merging](/guides/branching-and-merging#typical-workflows).
