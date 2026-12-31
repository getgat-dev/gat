mod common;

#[path = "mutation/add.rs"]
mod add;
#[path = "mutation/move.rs"]
mod move_cmd;
#[path = "mutation/remove.rs"]
mod remove;

fn gp(path: &str) -> gat_core::lexical_path::GatPath {
    gat_core::lexical_path::GatPath::parse_canonical(path).unwrap()
}

fn layout(root: &std::path::Path) -> gat_io::RepositoryLayout {
    gat_io::RepositoryLayout::at(root.to_path_buf())
}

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
