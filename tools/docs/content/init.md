Prepare the local cache and configure Gat's Git hooks and <Tooltip tip="A Git integration that merges lock entries by path and content ID. Independent changes can merge automatically; conflicting versions of the same path need a decision." cta="Resolve lock conflicts" href="/guides/branching-and-merging">semantic lock merge driver</Tooltip>. Run this in every clone; Git does not copy repository-local integration.
Until it runs, successful `gat status`, `sync`, `pull`, `fetch`, and `add` commands
print a hint in a clone that tracks files. See
[Automatic sync](/concepts/automatic-sync) for hook triggers and fetching behavior.

Check `gat remote list` before transferring files. If necessary, add a remote and
select it with `gat remote default NAME`, or pass `--remote NAME` for a single
transfer. Once storage is selected or covered by matching routes, use
{{command:pull}} to restore files in a clone.

<Note>
Re-running init updates the integration to match the supplied flags.
`--no-hooks` removes existing Gat-managed hooks while preserving other hook code.
`--example-config` creates a commented `gat.yaml` only if none exists.
</Note>

While Gat manages the root `.gitignore` (`git.manage_gitignore`, on by default),
init also tells Git to merge that file by union, so the rules two branches add
combine instead of conflicting. Rerun init after changing the setting.

Init also writes a starter `.gatignore` when the project has none. It lists
secrets and dependency directories that a broad `gat add .` should skip; edit it
to fit the project and commit it.

<Accordion title="Git configuration is locked">
  Wait for the Git process to finish. Gat leaves an existing configuration lock
  intact; remove a stale lock only after confirming that no process owns it.
</Accordion>
