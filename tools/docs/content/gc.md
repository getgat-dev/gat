<Tooltip tip="Deleting stored content that is not protected by the selected locks and histories. Protection depends on the repositories and history you supply, not on when an object was last downloaded.">Garbage collection</Tooltip> keeps objects referenced by the selected Git histories and
the current repository's working lock. Local-cache and remote collection use
the same rules to decide what to keep. See [history selection](/concepts/history-selection)
for snapshot traversal and [shared caches](/guides/improving-performance#reuse-a-cache-across-repositories)
for storage used by multiple clones. To stop tracking a file, use {{command:rm}}.

| History choice | Protected snapshots |
| --- | --- |
| No history flags | All available history, plus the current working lock. |
| Explicit history flags | Selected history from every repository, plus the current working lock. |
| `--no-history` | The current working lock and each additional repository's HEAD lock. |

Use repeatable `--repository <LOCATION>` to protect other Git repositories.

```sh
gat gc --dry-run --repository ../other-project --repository https://example.com/team/project.git
gat gc --remote origin --dry-run --repository ../other-project
```

<Warning>
Supply every repository that shares the storage, including shared local caches.
Gat does not discover them automatically. Only committed locks from additional
repositories are protected; their uncommitted changes are not included.
</Warning>

<Accordion title="How additional repositories are inspected">
  Local paths, file URLs, and remote Git URLs all use temporary
  <Tooltip tip="A Git copy containing commits and references, without checked-out working files. Gat reads committed locks from it.">bare clones</Tooltip>.
  Gat removes them after inspection.

  History flags apply to every repository. Revision and exclusion names must
  resolve in each one; per-repository selectors are not supported.
</Accordion>

Start with `--dry-run`. Gat identifies the local cache or named remote and
reports planned deletions on standard error. To save a preview, redirect
that stream with `gat gc --dry-run 2>gc-preview.txt`.

If Git history is shallow or an additional repository cannot be inspected,
the preview counts uncertain objects separately and explains the cause.
Restore access to the missing history and repeat the preview. In a shallow
clone, `git fetch --unshallow` can retrieve the full history.

Remote deletion requires `--unsafe`. Preview the **same options**, including
the override, before deleting anything.

```sh
gat gc --remote origin --dry-run --unsafe --repository ../other-project
gat gc --remote origin --unsafe --repository ../other-project
```

If remote deletion stops early, confirmed deletions remain in effect.
A failed storage batch may also have deleted objects before reporting an
error. Preview the same remote and history again before retrying.

<Danger>
An inspection failure or shallow history blocks deletion by default.
`--unsafe` permits deletion of uncertain objects that other histories may
still reference. A failed or shallow additional repository contributes no
locks to the protected set, even from its latest commit. Concurrent uploads
and unlisted repositories sharing storage also put content at risk.
</Danger>
