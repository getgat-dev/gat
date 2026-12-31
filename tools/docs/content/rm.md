`gat rm PATH` stops tracking matching files and deletes their working copies.
Use `gat rm --cached PATH` to stop tracking while keeping the files on disk.
Paths and glob patterns match entries in `gat.lock`, so you can also remove
entries whose working files are missing.
If any argument matches no tracked file, the command fails and removes nothing.

It also removes nothing if a selected file has local edits, meaning its content is
neither the version in `gat.lock` nor the one Gat last placed there. Add the file
again to store the new version, keep it with `--cached`, or delete it and its
edits with `--force`.

Commit the changed `gat.lock` and `.gitignore` to share the removal; see the
[publishing workflow](/guides/branching-and-merging#typical-workflows). Earlier
Git snapshots still reference the old content. To reclaim stored bytes, review
{{command:gc}} and its history-protection rules.

<Accordion title="Recover from a partial failure">
The lock is updated before working files are deleted. A later failure can leave
file deletion, local ownership, or `.gitignore` incomplete. The diagnostic names
the failed stage; the paths are already untracked. A directory that is in use or
write-protected can stay behind empty.

Repeating `gat rm` does not resume cleanup. Inspect the remaining files and
metadata first. The next `gat sync` deletes unmodified files that were not
removed. With `--cached`, Gat gives up ownership of the files before untracking
them, so an interrupted command never causes sync to delete them.
See [how sync uses local state](/concepts/how-gat-works#how-sync-decides-what-to-change).
</Accordion>
