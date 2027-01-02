`gat mv SOURCE DEST` moves a tracked file or directory and updates its paths in
`gat.lock`. The content IDs stay the same, so renaming does not create new objects.
Supply the complete destination path. Use `--force` only when you intend to
replace an existing destination. Gat's own files and Git metadata are always
protected.

On a case-insensitive volume, rename a directory directly to change its
capitalization. For example, run `gat mv Data data` before renaming a file
inside it. A move of one child cannot rename the parent for its siblings.

A move can change the [route](/guides/using-multiple-remotes#remote-selection-at-a-glance)
that selects storage for the new path. Upload the required objects before
[publishing the changed lock](/guides/branching-and-merging#typical-workflows).

<Accordion title="Recover from a partial failure">
If tracking-state publication fails, Gat attempts to rename the path back.
The error distinguishes a completed rollback from a failed rollback. After a
failed rollback, preserve the moved files and inspect `gat.lock` before
reconciling tracking. A rollback also restores a destination that `--force`
replaced. If it cannot, the error names the backup that still holds that file.

On Linux, two spellings can refer to the same entry. Gat moves it through
a temporary name in the same directory. If a move or sync is interrupted,
preserve any `.gat-materialize-*.rename` entry. It can hold the only copy
of a file or directory. Check its contents and `gat.lock` before restoring it.

If metadata cleanup fails after publication, the move is already recorded in
`gat.lock`. Repeating the original move does not resume cleanup. Inspect the
moved files and tracking state before running `gat sync`.
</Accordion>
