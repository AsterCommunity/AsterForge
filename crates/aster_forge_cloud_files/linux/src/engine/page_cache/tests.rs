use super::{LinuxPageCache, PageCacheState};
use crate::LinuxInode;
use aster_forge_cloud_files_core::ContentRevision;

fn revision(name: &str) -> ContentRevision {
    ContentRevision::from_slice(name.as_bytes()).unwrap()
}

#[test]
fn the_cache_serves_one_revision_per_inode() {
    let mut state = PageCacheState::default();
    let inode = LinuxInode::new(2).unwrap();
    let other = LinuxInode::new(3).unwrap();
    let (v1, v2) = (revision("v1"), revision("v2"));

    // First open replaces, same revision keeps, another revision bypasses while v1 is open.
    assert_eq!(state.open(inode, &v1), LinuxPageCache::Replace);
    assert_eq!(state.open(inode, &v1), LinuxPageCache::Keep);
    assert_eq!(state.open(inode, &v2), LinuxPageCache::Bypass);
    // Inodes are independent.
    assert_eq!(state.open(other, &v2), LinuxPageCache::Replace);

    // A bypassing handle does not count; v1 handles do, until the last one goes.
    state.release(inode, LinuxPageCache::Bypass);
    state.release(inode, LinuxPageCache::Keep);
    assert_eq!(state.open(inode, &v2), LinuxPageCache::Bypass);
    state.release(inode, LinuxPageCache::Replace);

    // No cached handle is open: v2 replaces the cache, then v1 must bypass.
    assert_eq!(state.open(inode, &v2), LinuxPageCache::Replace);
    assert_eq!(state.open(inode, &v1), LinuxPageCache::Bypass);
    state.release(inode, LinuxPageCache::Replace);

    // Reopening the revision the pages hold keeps them.
    assert_eq!(state.open(inode, &v2), LinuxPageCache::Keep);
}
