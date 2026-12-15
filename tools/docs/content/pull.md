Pull fetches missing content, then updates working files to match the current lock.
[History selectors](/concepts/history-selection) prefetch additional objects; they do not
restore an older revision. Check out that revision with Git first.
Use {{command:fetch}} to download without changing working files.

The report on stderr counts fetched objects separately from updated files.
If routing or downloading fails, pull stops before updating working files.
Any objects already fetched stay cached and appear in the diagnostic count.
If selected paths remain unresolved, pull exits with status 1. To review
conflicts, run `gat sync --dry-run` from the same directory with the same
selection options. Omitting the options can change which paths are affected.

See [how sync plans changes](/concepts/how-gat-works#how-sync-decides-what-to-change)
and [resolving local conflicts](/concepts/automatic-sync#local-changes-and-conflicts).
