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

Use repeatable `--repository <REPO>` to protect other Git repositories.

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

Start with `--dry-run`. If history is shallow or a repository cannot be inspected,
the preview counts uncertain objects separately. Restore access, or run
`git fetch --unshallow` in a shallow clone, then preview again.

Local deletion waits up to ten seconds for other Gat commands that are using the
cache, such as {{command:add}} or {{command:fetch}}, including those in other
repositories. If they are still running, it stops without deleting anything. Commands
that start during a collection wait in the same way. Previews wait for nothing. This
protects an object only until its command finishes: another repository's result is
kept afterwards only if you list that repository.

Remote deletion requires `--unsafe`. Preview with the **same options** first:

```sh
gat gc --remote origin --dry-run --unsafe --repository ../other-project
gat gc --remote origin --unsafe --repository ../other-project
```

On a `file://` remote, this also removes the partial files that interrupted
pushes left behind, once they are older than 7 days. They are reported separately
from objects.

If remote deletion stops early, some objects may already be gone. Preview again
before retrying.

<Danger>
An inspection failure or shallow history blocks deletion. `--unsafe` overrides
this and can delete objects still in use, including everything a repository that
failed inspection needs. It does not protect against concurrent uploads to a
remote or unlisted repositories sharing storage.
</Danger>
