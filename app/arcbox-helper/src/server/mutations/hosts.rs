//! `/etc/hosts` alias for the guest-data NFS mount.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use arcbox_helper::HelperError;
use arcbox_helper::{HOSTS_ALIAS_LINE as MANAGED_LINE, hosts_alias_installed};

use crate::server::fs_root;

const HOSTS_PATH: &str = "/etc/hosts";
const MARKER: &str = "# managed by arcbox-helper";

/// Serializes `/etc/hosts` read-modify-write updates across concurrent RPCs.
static HOSTS_LOCK: Mutex<()> = Mutex::new(());

fn hosts_path() -> PathBuf {
    fs_root::resolve(HOSTS_PATH)
}

pub fn install() -> Result<(), HelperError> {
    install_at(&hosts_path(), fs_root::test_root().is_some())
}

pub fn uninstall() -> Result<(), HelperError> {
    uninstall_at(&hosts_path(), fs_root::test_root().is_some())
}

pub fn status() -> Result<bool, HelperError> {
    let _guard = HOSTS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(hosts_alias_installed(&read_hosts_at(
        &hosts_path(),
        fs_root::test_root().is_some(),
    )?))
}

fn install_at(hosts: &Path, allow_missing: bool) -> Result<(), HelperError> {
    let _guard = HOSTS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let content = read_hosts_at(hosts, allow_missing)?;
    match with_alias(&content) {
        Some(updated) => write_hosts_at(hosts, &updated),
        None => Ok(()),
    }
}

fn uninstall_at(hosts: &Path, allow_missing: bool) -> Result<(), HelperError> {
    let _guard = HOSTS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let content = read_hosts_at(hosts, allow_missing)?;
    match without_alias(&content) {
        Some(updated) => write_hosts_at(hosts, &updated),
        None => Ok(()),
    }
}

fn with_alias(content: &str) -> Option<String> {
    if hosts_alias_installed(content) {
        return None;
    }
    let mut updated = content.to_string();
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(MANAGED_LINE);
    updated.push('\n');
    Some(updated)
}

fn without_alias(content: &str) -> Option<String> {
    if !content.lines().any(is_managed) {
        return None;
    }
    let mut updated: String = content
        .lines()
        .filter(|line| !is_managed(line))
        .collect::<Vec<_>>()
        .join("\n");
    if !updated.is_empty() {
        updated.push('\n');
    }
    Some(updated)
}

fn is_managed(line: &str) -> bool {
    line.contains(MARKER)
}

fn read_hosts_at(path: &Path, allow_missing: bool) -> Result<String, HelperError> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && allow_missing => Ok(String::new()),
        Err(e) => Err(HelperError::io("read", path, e)),
    }
}

fn write_hosts_at(hosts: &Path, content: &str) -> Result<(), HelperError> {
    if let Some(parent) = hosts.parent() {
        fs::create_dir_all(parent).map_err(|e| HelperError::io("create_dir", parent, e))?;
    }
    arcbox_atomic_file::write_public(hosts, content.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use arcbox_helper::hosts_alias_installed;

    use super::{MANAGED_LINE, MARKER, install_at, uninstall_at, with_alias, without_alias};

    const BASE: &str = "##\n127.0.0.1\tlocalhost\n255.255.255.255\tbroadcasthost\n";

    #[test]
    fn managed_line_carries_the_uninstall_marker() {
        assert!(MANAGED_LINE.ends_with(MARKER));
    }

    #[test]
    fn install_appends_one_managed_line() {
        let updated = with_alias(BASE).expect("alias missing, should rewrite");
        assert!(updated.starts_with(BASE));
        assert!(updated.ends_with(&format!("{MANAGED_LINE}\n")));
        assert_eq!(with_alias(&updated), None);
    }

    #[test]
    fn install_handles_missing_trailing_newline() {
        let updated = with_alias("127.0.0.1\tlocalhost").expect("should rewrite");
        assert_eq!(updated, format!("127.0.0.1\tlocalhost\n{MANAGED_LINE}\n"));
    }

    #[test]
    fn uninstall_removes_only_managed_lines() {
        let installed = with_alias(BASE).expect("should rewrite");
        let removed = without_alias(&installed).expect("managed line present");
        assert_eq!(removed, BASE);
        assert_eq!(without_alias(&removed), None);
    }

    #[test]
    fn uninstall_keeps_user_arcbox_entries() {
        let content = format!("10.0.0.1\tArcBox\n{MANAGED_LINE}\n");
        let removed = without_alias(&content).expect("managed line present");
        assert_eq!(removed, "10.0.0.1\tArcBox\n");
    }

    #[test]
    fn atomic_install_and_uninstall_preserve_public_mode_and_leave_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let hosts = dir.path().join("hosts");
        fs::write(&hosts, BASE).unwrap();
        fs::set_permissions(&hosts, fs::Permissions::from_mode(0o644)).unwrap();

        install_at(&hosts, false).unwrap();
        let after_install = fs::read_to_string(&hosts).unwrap();
        assert!(hosts_alias_installed(&after_install));
        assert_eq!(
            fs::metadata(&hosts).unwrap().permissions().mode() & 0o777,
            0o644
        );

        uninstall_at(&hosts, false).unwrap();
        assert_eq!(fs::read_to_string(&hosts).unwrap(), BASE);
        assert_eq!(
            fs::metadata(&hosts).unwrap().permissions().mode() & 0o777,
            0o644
        );

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, ["hosts"]);
    }

    #[test]
    fn concurrent_updates_stay_serialized_without_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let hosts = dir.path().join("hosts");
        fs::write(&hosts, BASE).unwrap();

        std::thread::scope(|scope| {
            for i in 0..8 {
                let hosts = &hosts;
                scope.spawn(move || {
                    for _ in 0..10 {
                        if i % 2 == 0 {
                            install_at(hosts, false).unwrap();
                        } else {
                            uninstall_at(hosts, false).unwrap();
                        }
                    }
                });
            }
        });

        install_at(&hosts, false).unwrap();
        let final_content = fs::read_to_string(&hosts).unwrap();
        assert!(final_content.starts_with(BASE));
        assert_eq!(final_content.matches(MANAGED_LINE).count(), 1);
    }
}
