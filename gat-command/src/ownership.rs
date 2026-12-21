use gat_core::lexical_path::{GatPath, GatPathRef};
use gat_core::lock::Entry;
use gat_core::name::MountName;
use gat_engine::MountOwnership;

#[derive(Debug, Clone, thiserror::Error)]
#[error(
    "`{path}` is owned by mount `{mount}` (target `{target}`); only `gat mount` commands can change it"
)]
pub struct OwnershipError {
    pub path: GatPath,
    pub mount: MountName,
    pub target: GatPath,
}

pub(crate) fn assert_root_owned<'p>(
    policy: &MountOwnership,
    path: impl Into<GatPathRef<'p>>,
) -> Result<(), OwnershipError> {
    let path = path.into();
    if let Some(owner) = policy.owner_for_path(path) {
        return Err(OwnershipError {
            path: path.to_owned(),
            mount: owner.name.clone(),
            target: owner.target.clone(),
        });
    }
    Ok(())
}

pub(crate) fn assert_no_owned_entry(
    policy: &MountOwnership,
    entries: &[Entry],
) -> Result<(), OwnershipError> {
    for entry in entries {
        assert_root_owned(policy, &entry.path)?;
    }
    Ok(())
}
