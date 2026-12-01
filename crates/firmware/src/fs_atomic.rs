//! Atomic file persistence via `sync_all()` + Win32 `MoveFileExW` write-through replace.

use crate::acl::to_wide_null;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows_core::PCWSTR;

/// Atomically writes `contents` to `path` via `<path>.tmp` + `sync_all()` + `MoveFileExW`.
pub fn atomic_write_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let tmp_name = match path.file_name() {
        Some(name) => {
            let mut s = name.to_os_string();
            s.push(".tmp");
            s
        }
        None => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "target path has no file name",
            ));
        }
    };
    let tmp_path = path.with_file_name(tmp_name);

    {
        let mut file = File::create(&tmp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
    }

    let src_w = to_wide_null(tmp_path.as_os_str());
    let dst_w = to_wide_null(path.as_os_str());
    let res = unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(io::Error::from_raw_os_error(err.code().0));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn atomic_write_creates_and_replaces_without_leaving_tmp() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("victus_cap_atomic_{nanos}"));
        let file = dir.join("config.toml");

        atomic_write_file(&file, b"version = 1\n").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "version = 1\n");

        atomic_write_file(&file, b"version = 2\n").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "version = 2\n");
        assert!(!dir.join("config.toml.tmp").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
