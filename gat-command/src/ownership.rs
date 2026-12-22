use gat_core::config::MountOwner;
use gat_core::lexical_path::{GatPath, GatPathRef};
use gat_core::lock::Entry;
use gat_core::name::MountName;
use gat_engine::{MountFileOwnership, MountOwnership};

#[derive(Debug, Clone, thiserror::Error)]
#[error("`{path}` conflicts with mount `{mount}` (target `{target}`)")]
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
    check_ownership(path, policy.owner_for_path(path))
}

pub(crate) fn assert_root_file(
    policy: &MountFileOwnership<'_>,
    path: &GatPath,
) -> Result<(), OwnershipError> {
    check_ownership(path.as_borrowed(), policy.conflict_for_file(path))
}

fn check_ownership(
    path: GatPathRef<'_>,
    conflict: Option<MountOwner<'_>>,
) -> Result<(), OwnershipError> {
    if let Some(owner) = conflict {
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
