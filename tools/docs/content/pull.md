Pull checks the local cache for the selected objects. For the current lock, Gat
can recover a missing object from a matching regular working file. It downloads
the remaining objects before updating working files. The counter advances
once per selected file in the current lock, including files that share an
object. Prefetching history and updating the checkout add no extra credits.

[History selectors](/concepts/history-selection) prefetch additional objects.
Check out an older revision with Git first to restore it.
Use {{command:fetch}} to download without changing working files.

If a download fails, pull stops before changing working files. Recovered and
downloaded objects stay cached. On retry, Gat checks the working file's bytes
before replacing a previous version with recovered content. It keeps and
reports conflicting local edits. Review them with `gat sync --dry-run` using
the same selection options.

See [how sync plans changes](/concepts/how-gat-works#how-sync-decides-what-to-change)
and [resolving local conflicts](/concepts/automatic-sync#local-changes-and-conflicts).
