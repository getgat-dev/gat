Inspect and maintain <Tooltip tip="Clone-specific bookkeeping, cache data, and Git integration. These commands operate on local maintenance concerns rather than publishing new asset versions." cta="Understand the local files" href="/concepts/how-gat-works#what-lives-where">local repository state</Tooltip> with these experimental commands.

| Command | Purpose |
| --- | --- |
| `inspect` | Read-only checks of lock, state, cache, and Git integration. |
| `repair` | Restore repository consistency. |
| `clean` | Remove disposable state. Explicit purge flags can delete cached objects or temporary files. |

Start with `gat system inspect`. Unresolved lock problems stop `repair all` before
it reaches the other areas. After a repair, preview working file changes with
`gat sync --path . --dry-run` before applying them.

If a repair or cleanup stops early, completed steps stay in effect. Review the
error before retrying.

<Warning>
Purging cached objects can remove your only copy of unpublished content.
Upload or back up needed objects before using `--purge-objects`.
Wait for other operations using this cache to finish before purging
temporary files.
</Warning>

Use `gat system repair cache` to rebuild cache metadata when needed and look
for missing objects across the current lock. Gat can recover each missing
object from any matching regular working file, even without local state.
This operation leaves working files and the lock alone and uses no remote.
Progress counts each tracked file once. The summary counts distinct objects.
Missing objects can be normal in a partial checkout.

If the local state database is busy or access is denied, Gat stops before
recovering more objects. Retry once Gat can read and update local state.

If repair finds different content in a file whose size and modification time
still match its records, Gat discards the stale metadata. The next validating
sync rechecks that file. Repair stops looking once it finds a matching copy. See
[working-tree validation](/concepts/automatic-sync#working-tree-validation)
for how to detect edits to files Gat skipped.

For missing working files or damaged cached content, start with
[missing and corrupted objects](/concepts/automatic-sync#missing-and-corrupted-objects).
To remove unneeded stored content using history-based protection, see {{command:gc}}.

<Accordion title="An interrupted lock update needs recovery">
  Gat reports unresolved lock state and any validated recovery commands.
  Choose one recovery option. Restoring the backup returns to the previous
  lock. Promoting the staged lock adopts the new layout.
  `repair all` repairs other domains only after blocking lock problems are resolved.

  | Report | Next step |
  | --- | --- |
  | One recovery completed, but other problems remain | Review the remaining findings before continuing. |
  | Several transactions support the requested recovery | Run the suggested command with a matching transaction ID. Use `-o` to see full IDs. |
  | No transaction supports the requested recovery | Review the findings; a transaction ID alone cannot make the recovery valid. |

  A <Tooltip tip="A recorded attempt to change the lock's layout. After an interruption, Gat inspects its saved state before offering recovery.">lock transaction</Tooltip>
  can remain after an interrupted [layout conversion](/guides/improving-performance#shard-a-very-large-gat-lock).
</Accordion>
