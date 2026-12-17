Prepare the local cache and configure Gat's Git hooks and <Tooltip tip="A Git integration that merges lock entries by path and content ID. Independent changes can merge automatically; conflicting versions of the same path need a decision." cta="Resolve lock conflicts" href="/guides/branching-and-merging">semantic lock merge driver</Tooltip>. Run this in every clone; Git does not copy repository-local integration.
Until it runs, common commands print a reminder. See
[Automatic sync](/concepts/automatic-sync) for hook triggers and fetching behavior.

To restore files in a fresh clone, run init and then {{command:pull}}. A new
project first needs a [remote](/set-up-a-remote).

<Note>
Re-running init updates the integration to match the supplied flags.
`--no-hooks` removes existing Gat-managed hooks while preserving other hook code.
`--example-config` creates a commented `gat.yaml` only if none exists.
</Note>

Init also tells Git to combine both branches' rules when the root `.gitignore`
merges. Rerun it after changing `git.manage_gitignore`.

If the project has no `.gatignore`, init writes a starter file that keeps secrets
and dependency directories out of a broad `gat add .`. Edit it to fit the project
and commit it.

<Accordion title="Git configuration is locked">
  Wait for the Git process to finish. Gat leaves an existing configuration lock
  intact; remove a stale lock only after confirming that no process owns it.
</Accordion>
