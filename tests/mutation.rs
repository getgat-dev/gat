mod common;

use common::{gp, layout};

#[path = "mutation/add.rs"]
mod add;
#[path = "mutation/move.rs"]
mod move_cmd;
#[path = "mutation/remove.rs"]
mod remove;

fn matching_lock_shape(
    repo: &gat_engine::Repository,
    root: &std::path::Path,
) -> Result<Option<gat_core::lock::LockShardLevels>, Box<dyn std::error::Error>> {
    let target = repo.load_config()?.lock.shard_levels();
    Ok(
        match gat_io::LockStore::current_repository_shard_levels(&layout(root))? {
            Some(levels) if levels == target => Some(levels),
            _ => None,
        },
    )
}
