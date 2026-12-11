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

With `--remote`, check whether required objects exist. A bare
{{arg:status:remote}} follows path routing; a named value forces one remote.
See [remote routing](/guides/using-multiple-remotes#remote-selection-at-a-glance)
for storage precedence. [History flags](/concepts/history-selection) apply only to remote checks. Mount-owned entries show their mount name.

Missing cache objects use the short `uncached` annotation, with recovery guidance
below the rows. Rows and long metadata are limited by default; use `gat status --full-output`
(or `gat status -o`) to inspect every row and complete metadata.
