Fetch downloads selected objects into the <Tooltip tip="File bytes stored locally by content ID, ready for sync to restore into the working tree." cta="Cache and working files" href="/concepts/how-gat-works#what-lives-where">local cache</Tooltip> without changing working files.
By default, fetch reads the current lock. Explicit history selectors choose
committed snapshots. Fetch includes selected mount-owned paths.

Fetch leaves working files unread. Use {{command:pull}} to reuse matching
working files and update the checkout. As objects become available, the counter
advances once per selected file, including cache hits. With a history selector,
it counts distinct objects. Completed downloads stay cached after a failure.

See [fetch, sync, and pull](/concepts/how-gat-works#fetch-sync-and-pull) to choose an operation,
or [history selection](/concepts/history-selection) to prefetch older versions.
