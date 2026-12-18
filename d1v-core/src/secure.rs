//! Files only the current user may read: mode 0600 on Unix; on Windows a protected
//! DACL with one entry, full access for the current user's SID (nothing inherited,
//! so a project folder readable by `Users` does not leak a `.env` or a key file).

use std::{io, path::Path};

/// Restricts an existing file to the current user.
pub fn make_private(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(windows)]
    {
        crate::ipc::windows_security::make_private(path)
    }
}

/// True when only the current user can open `path` (no group or other bits on Unix;
/// exactly the owner-only DACL of [`make_private`] on Windows).
pub fn is_private(path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(std::fs::metadata(path)?.permissions().mode() & 0o077 == 0)
    }
    #[cfg(windows)]
    {
        crate::ipc::windows_security::is_private(path)
    }
}
