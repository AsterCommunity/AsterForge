//! Keeping a configuration file that holds secrets private to the service user (#479).
//!
//! Only an existing file that no key was added to needs this: a file Forge writes is `0600`
//! already. Unix only. On Windows nothing is checked or changed: the file has its directory's
//! ACL, so restrict the directory.
//!
//! What is changed is the file, not a name: a hard-linked file is private under every name, and
//! a symlink counts as the file it leads to. Only the permission bits of the group and other users
//! are removed; the owner's bits and the setuid, setgid and sticky bits stay. Access control lists
//! (macOS, or POSIX ACLs on Linux) are not inspected: an ACL entry can still grant access to a
//! file whose mode is private.

/// What was done about a configuration file that holds secrets and that its group or other users
/// could access. Modes are permission bits, such as `0o644`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAccess {
    /// The group's and other users' permissions were removed; the owner's are unchanged.
    Tightened {
        /// The mode before.
        before: u32,
        /// The mode now.
        after: u32,
    },
    /// They are still there, and the file is used as it is: a warning for the operator.
    Open {
        /// The file's mode.
        mode: u32,
        /// Why it was not tightened.
        reason: OpenReason,
    },
    /// The file's mode could not be read through the open file, so it was neither checked nor
    /// changed: a warning for the operator.
    Unchecked(std::io::ErrorKind),
}

/// Why a [`FileAccess::Open`] file was not tightened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenReason {
    /// Another user owns the file. It is left alone even when the process may change it (root).
    OtherOwner,
    /// Changing the mode failed, on a read-only mount for example.
    Failed(std::io::ErrorKind),
    /// The change succeeded, but the filesystem still reports access for others.
    NoEffect,
}

impl std::fmt::Display for OpenReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OtherOwner => formatter.write_str("another user owns it"),
            Self::Failed(kind) => write!(formatter, "changing its mode failed: {kind}"),
            Self::NoEffect => formatter.write_str("its filesystem ignores mode changes"),
        }
    }
}

/// An operator's line about a file: information, or a warning.
pub(super) enum Notice {
    Info(String),
    Warning(String),
}

impl FileAccess {
    /// The operator's line about `file`.
    pub(super) fn notice(self, file: &std::path::Path) -> Notice {
        let file = file.display();
        let advice = "make it accessible to the service user only (mode 0600 or 0400), for a \
                      mounted file where the mount is defined";
        match self {
            Self::Tightened { before, after } => Notice::Info(format!(
                "changed the mode of {file} from {before:04o} to {after:04o}, because it holds \
                 secrets"
            )),
            Self::Open { mode, reason } => Notice::Warning(format!(
                "{file} holds secrets, but its mode {mode:04o} gives its group or other users \
                 access, and it could not be changed ({reason}); {advice}"
            )),
            Self::Unchecked(kind) => Notice::Warning(format!(
                "{file} holds secrets, and its mode could not be checked ({kind}); {advice}"
            )),
        }
    }
}

/// Removes the permissions of the group and other users from `file` when `service_user` (the
/// process's effective user id) owns it; `None` when it has none. The mode is read from the open
/// file right before it is changed, so a mode the operator set after the file was read is never
/// widened.
#[cfg(unix)]
pub(super) fn restrict(file: &std::fs::File, service_user: u32) -> Option<FileAccess> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    const PERMISSIONS: u32 = 0o7777;
    const GROUP_AND_OTHERS: u32 = 0o077;

    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => return Some(FileAccess::Unchecked(error.kind())),
    };
    let mode = metadata.mode() & PERMISSIONS;
    if mode & GROUP_AND_OTHERS == 0 {
        return None;
    }
    let open = |reason| Some(FileAccess::Open { mode, reason });
    if metadata.uid() != service_user {
        return open(OpenReason::OtherOwner);
    }
    let private = std::fs::Permissions::from_mode(mode & !GROUP_AND_OTHERS);
    let changed = file.set_permissions(private).and_then(|()| file.metadata());
    match changed {
        Ok(metadata) if metadata.mode() & GROUP_AND_OTHERS == 0 => Some(FileAccess::Tightened {
            before: mode,
            after: metadata.mode() & PERMISSIONS,
        }),
        Ok(_) => open(OpenReason::NoEffect),
        Err(error) => open(OpenReason::Failed(error.kind())),
    }
}
