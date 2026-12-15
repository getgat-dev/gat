Fetch downloads selected objects into the <Tooltip tip="File bytes stored locally by content ID, ready for sync to restore into the working tree." cta="Cache and working files" href="/concepts/how-gat-works#what-lives-where">local cache</Tooltip> without changing working files.
Without history flags it reads the current lock; explicit history selectors use
selected committed snapshots instead. Fetch includes selected mount-owned paths.
The report on stderr counts downloads completed by this invocation. Cache
hits are excluded. Multiple paths with identical content can share one
download. If a later path has no route or a download fails, completed
objects stay cached and the diagnostic includes their count. When acting on
a status report, reuse the same selection options from the same directory.
See [fetch, sync, and pull](/concepts/how-gat-works#fetch-sync-and-pull) to choose an operation,
or [history selection](/concepts/history-selection) to prefetch older versions.
