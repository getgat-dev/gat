`gat status` shows tracking changes not yet staged with Git by comparing the
current `gat.lock` with the <Tooltip tip="The gat.lock version in Git’s index, prepared by git add for the next commit. This can differ from both the working lock and the last committed lock." cta="Review and publish changes" href="/guides/branching-and-merging#typical-workflows">staged lock</Tooltip>.
Paths remain visible even when their working files are missing.

<Note>
Status compares tracking metadata without reading the tracked files.
If you edit or delete a tracked file without running {{command:add}} or
{{command:rm}}, status still reports that path as unchanged. Run
`gat sync --dry-run` to check working files against `gat.lock`, and
{{command:add}} to record edits. Cache presence does not verify cached bytes.
</Note>

Local status and scoped remote checks can reuse previously indexed paths
when the size and modification time of each lock file still match.
If a tool rewrites a lock file and preserves both, these checks can show
the previous object IDs until the file's size or modification time changes.

Status changes nothing, so it also works in a read-only repository. If a mount
change was interrupted, status stops and asks you to run `gat mount list`, which
finishes that change.

For paths marked `uncached`, run {{command:fetch}} with the same selection options.
Use `gat status -o` to see every row and full object IDs.

With `--remote`, check whether required objects exist. A bare
{{arg:status:remote}} follows path routing. A named value forces one remote.
Progress counts selected files, including files that share a single remote
check. With history flags, it counts distinct object and destination pairs.
Missing objects are listed with their destination and one path that needs them.
See [remote routing](/guides/using-multiple-remotes#remote-selection-at-a-glance)
for storage precedence. [History flags](/concepts/history-selection) apply only to remote checks. Mount-owned entries show their mount name.
