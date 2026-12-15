`gat status` shows tracking changes not yet staged with Git by comparing the
current `gat.lock` with the <Tooltip tip="The gat.lock version in Git’s index, prepared by git add for the next commit. This can differ from both the working lock and the last committed lock." cta="Review and publish changes" href="/guides/branching-and-merging#typical-workflows">staged lock</Tooltip>.
Paths remain visible even when their working files are missing.

<Note>
Status reads only `gat.lock`, Git's index, and the cache. It never reads
working files, so it costs the same however large they are, and it does not
see a tracked file that was edited or deleted without {{command:add}} or
{{command:rm}}: such a path is reported as unchanged. Run `gat sync --dry-run`
to check working files against `gat.lock`, and {{command:add}} to record
edits. Cache presence does not verify cached bytes.
</Note>

The compact report lists changed paths first, followed by unchanged paths
missing cached content. When the report needs to omit rows, it keeps at
least one uncached path visible if any exist. Use `gat status -o` for
every row in lock path order.
For paths marked `uncached`, run {{command:fetch}} from the same directory
with the same selection options. Keep an explicit `--path .` if you used it
to override the configured default.

With `--remote`, check whether required objects exist. A bare
{{arg:status:remote}} follows path routing. A named value forces one remote.
Each required copy represents one distinct object at one destination. Two
paths with identical content require one copy if they use the same remote
and two copies if they use different remotes. Each missing row shows a
representative path, the destination, the route when applicable and a short
object ID. Use `gat status --remote -o` to see full IDs. A successful check
exits with status 0 even when it reports missing copies.
See [remote routing](/guides/using-multiple-remotes#remote-selection-at-a-glance)
for storage precedence. [History flags](/concepts/history-selection) apply only to remote checks. Mount-owned entries show their mount name.
