//! Which open file handles may use the kernel page cache.
//!
//! Every handle reads one content revision, captured at open. The page cache is per inode, so
//! it may serve only one revision at a time: pages are filled by reads through cached handles,
//! and those handles must all read the same revision. A handle that opens while cached handles
//! of another revision are still open bypasses the cache (`FOPEN_DIRECT_IO`) instead. A handle
//! that opens when no cached handle is open replaces the cache (no flag: the kernel drops the
//! inode's pages on such an open) unless the pages already hold its revision, which it keeps
//! (`FOPEN_KEEP_CACHE`).
//!
//! So a changed remote file is never served stale to an open that starts after the backend
//! reports the new revision: the open either drops the old pages or bypasses them. A handle keeps
//! serving the revision it opened, as it always did.

use std::collections::HashMap;

use aster_forge_cloud_files_core::ContentRevision;

use crate::LinuxInode;

/// How the kernel may cache one open file handle's pages; the native adapter maps it to the
/// FUSE open flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxPageCache {
    /// The inode's cached pages hold this handle's revision: keep them (`FOPEN_KEEP_CACHE`).
    Keep,
    /// Cache this handle's pages, dropping whatever the inode had cached (no flag).
    Replace,
    /// Bypass the page cache (`FOPEN_DIRECT_IO`): handles caching another revision are open.
    Bypass,
}

/// The revision an inode's page cache holds, and how many cached handles are open on it.
struct InodeCache {
    revision: ContentRevision,
    open_handles: usize,
}

/// The page-cache state of every inode opened since the mount started: at most one entry per
/// inode of the restored inode table.
#[derive(Default)]
pub(super) struct PageCacheState {
    inodes: HashMap<LinuxInode, InodeCache>,
}

impl PageCacheState {
    /// Decides how a handle of `revision` opening on `inode` may cache, and counts it.
    pub(super) fn open(&mut self, inode: LinuxInode, revision: &ContentRevision) -> LinuxPageCache {
        match self.inodes.get_mut(&inode) {
            Some(cache) if cache.revision == *revision => {
                cache.open_handles = cache.open_handles.saturating_add(1);
                LinuxPageCache::Keep
            }
            Some(cache) if cache.open_handles > 0 => LinuxPageCache::Bypass,
            Some(cache) => {
                cache.revision = revision.clone();
                cache.open_handles = 1;
                LinuxPageCache::Replace
            }
            None => {
                self.inodes.insert(
                    inode,
                    InodeCache {
                        revision: revision.clone(),
                        open_handles: 1,
                    },
                );
                LinuxPageCache::Replace
            }
        }
    }

    /// Forgets a released handle. The inode keeps its revision: its pages stay cached after the
    /// last handle closes, and a later open of the same revision keeps them.
    pub(super) fn release(&mut self, inode: LinuxInode, page_cache: LinuxPageCache) {
        if page_cache == LinuxPageCache::Bypass {
            return;
        }
        if let Some(cache) = self.inodes.get_mut(&inode) {
            cache.open_handles = cache.open_handles.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests;
