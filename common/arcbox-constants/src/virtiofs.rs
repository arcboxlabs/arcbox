/// Internal ArcBox host share tag.
pub const TAG_ARCBOX: &str = "arcbox";

/// Host `/Users` share tag.
pub const TAG_USERS: &str = "users";

/// Host `/private` share tag (macOS symlink targets: `/tmp`, `/var/folders`, etc.).
///
/// Retained during migration while Wave 3 switches `SystemVm` onto decomposed
/// `/private` sub-shares.
pub const TAG_PRIVATE: &str = "private";

/// Host `/private/tmp` share tag (read-write).
pub const TAG_PRIVATE_TMP: &str = "private-tmp";

/// Host `/private/var/folders` share tag (read-write).
pub const TAG_PRIVATE_VAR_FOLDERS: &str = "private-var-folders";

/// Host `/private/etc` share tag (read-only).
pub const TAG_PRIVATE_ETC: &str = "private-etc";

/// Guest mountpoint for the internal ArcBox share.
pub const MOUNT_ARCBOX: &str = "/arcbox";

/// Guest mountpoint for the host `/Users` share.
pub const MOUNT_USERS: &str = "/Users";

/// Guest mountpoint for the host `/private` share.
pub const MOUNT_PRIVATE: &str = "/private";

/// Guest mountpoint for the host `/private/tmp` share.
pub const MOUNT_PRIVATE_TMP: &str = "/private/tmp";

/// Guest mountpoint for the host `/private/var/folders` share.
pub const MOUNT_PRIVATE_VAR_FOLDERS: &str = "/private/var/folders";

/// Guest mountpoint for the host `/private/etc` share.
pub const MOUNT_PRIVATE_ETC: &str = "/private/etc";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtiofs_tags_and_mountpoints_match_contract() {
        assert_eq!(TAG_ARCBOX, "arcbox");
        assert_eq!(TAG_USERS, "users");
        assert_eq!(TAG_PRIVATE, "private");
        assert_eq!(TAG_PRIVATE_TMP, "private-tmp");
        assert_eq!(TAG_PRIVATE_VAR_FOLDERS, "private-var-folders");
        assert_eq!(TAG_PRIVATE_ETC, "private-etc");

        assert_eq!(MOUNT_ARCBOX, "/arcbox");
        assert_eq!(MOUNT_USERS, "/Users");
        assert_eq!(MOUNT_PRIVATE, "/private");
        assert_eq!(MOUNT_PRIVATE_TMP, "/private/tmp");
        assert_eq!(MOUNT_PRIVATE_VAR_FOLDERS, "/private/var/folders");
        assert_eq!(MOUNT_PRIVATE_ETC, "/private/etc");
    }
}
