//! Filesystem helpers shared by the gateway and GUI.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Replace `path` with `tmp`, keeping the old file if replacement fails.
///
/// On Windows `rename` may fail when the destination exists. The fallback
/// moves the old file to a sibling backup, moves the new file in, and restores
/// the backup if the second move fails.
pub fn replace_file(tmp: &Path, path: &Path) -> std::io::Result<()> {
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let backup = path.with_extension(format!("bak-{}-{seq}", std::process::id()));
    replace_file_with(tmp, path, &backup, |from, to| std::fs::rename(from, to))
}

fn replace_file_with<F>(
    tmp: &Path,
    path: &Path,
    backup: &Path,
    mut rename: F,
) -> std::io::Result<()>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    match rename(tmp, path) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if !path.exists() {
                return Err(first_err);
            }
            rename(path, backup)?;
            match rename(tmp, path) {
                Ok(()) => {
                    let _ = std::fs::remove_file(backup);
                    Ok(())
                }
                Err(err) => match rename(backup, path) {
                    Ok(()) => Err(err),
                    Err(restore_err) => Err(std::io::Error::new(
                        restore_err.kind(),
                        format!(
                            "replace {} failed ({err}); restoring backup {} also failed ({restore_err})",
                            path.display(),
                            backup.display()
                        ),
                    )),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn replace_file_restores_existing_file_when_second_rename_fails() {
        let dir = std::env::temp_dir().join(format!(
            "mcp-gateway-fsutil-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("new.tmp");
        let path = dir.join("target.json");
        let backup = dir.join("target.bak");
        std::fs::write(&tmp, b"new").unwrap();
        std::fs::write(&path, b"old").unwrap();

        let mut calls = 0;
        let err = replace_file_with(&tmp, &path, &backup, |from, to| {
            calls += 1;
            match calls {
                1 => Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "exists")),
                2 => std::fs::rename(from, to),
                3 => Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "locked")),
                4 => std::fs::rename(from, to),
                _ => panic!("unexpected rename call"),
            }
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert!(!backup.exists());

        std::fs::write(&tmp, b"new").unwrap();
        replace_file(&tmp, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
