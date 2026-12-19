//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The directory, metadata and temporary-file services of the file module
//!   (`std/fs/dir.code`): create and remove directories, `stat` a path, list a
//!   directory one name at a time, and create a uniquely named file that did
//!   not exist before.
//!
//! The conventions are those of the parent module: paths are `(addr, len)`
//! UTF-8, a failure is a negative `FS_ERR_*` code and `codira_fs_last_os_error`
//! has the OS error. Each system call runs through `retry`, so in a task it
//! releases its worker and parks for the collector.
//!
//! `codira_fs_stat` writes four little-endian `u64`s to a 32-byte record:
//! the kind ([`FS_KIND_FILE`], [`FS_KIND_DIR`], [`FS_KIND_SYMLINK`],
//! [`FS_KIND_OTHER`]), the size in bytes, the modification time in seconds
//! since the Unix epoch (an `i64` stored as `u64`; 0 where the platform has
//! none), and a word whose bit 0 is "read-only" and whose bits 32..64 are the
//! modification time's nanoseconds.
//!
//! A directory listing is a handle (same generation-checked scheme as
//! `native_handles`, its own kind tag). `codira_fs_dir_next` copies the next
//! entry's name (not a path; never `.` or `..`) to the buffer and returns its
//! length, `0` at the end. The order is the operating system's. A name that is
//! not UTF-8 is skipped over with `FS_ERR_PATH_NOT_UTF8` returned for it, and
//! the next call goes on.
//!
//! `codira_fs_temp_file` creates `<dir>/.codira-<16 hex digits>` with
//! `O_CREAT | O_EXCL` (mode 0600 on Unix), so it never opens a file that was
//! there, whatever an attacker plants in a shared directory; the 64 random
//! bits come from the operating system. It returns an open read-write handle
//! and writes the path so that the program can rename or remove it.

use std::{
    fs::{self, File, OpenOptions, ReadDir},
    io,
    sync::Arc,
    time::UNIX_EPOCH,
};

use parking_lot::Mutex;

use super::{
    check_buffer, error_code, guarded, path_from, refuse, retry, OpenFile, FILES,
    FS_ERR_INVALID_ARGUMENT, FS_ERR_PATH_NOT_UTF8, FS_ERR_PATH_TOO_LONG, FS_ERR_TOO_MANY_OPEN,
};
use crate::{native_handles::HandleTable, FunctionDefinition, IntoFunctionDefinition};

/// `stat` kind: a regular file.
pub const FS_KIND_FILE: u64 = 1;
/// `stat` kind: a directory.
pub const FS_KIND_DIR: u64 = 2;
/// `stat` kind: a symbolic link (only when not following links).
pub const FS_KIND_SYMLINK: u64 = 3;
/// `stat` kind: anything else (device, socket, pipe).
pub const FS_KIND_OTHER: u64 = 4;

static DIRS: Mutex<HandleTable<Arc<Mutex<ReadDir>>>> = Mutex::new(HandleTable::new(6));

/// Creates the directory at a path; with `recursive` non-zero also its
/// missing parents, and an existing directory is then not an error. Returns
/// `0` or a negative `FS_ERR_*` code (`FS_ERR_ALREADY_EXISTS` for an existing
/// path when not recursive).
pub extern "C" fn codira_fs_mkdir(path_addr: usize, path_len: usize, recursive: u32) -> i32 {
    guarded(|| {
        // Safety: the program passes a path it owns.
        let path = match unsafe { path_from(path_addr, path_len) } {
            Ok(path) => path,
            Err(code) => return code,
        };
        let result = retry(|| {
            if recursive != 0 {
                fs::create_dir_all(path)
            } else {
                fs::create_dir(path)
            }
        });
        match result {
            Ok(()) => 0,
            Err(error) => error_code(&error),
        }
    })
}

/// Removes the empty directory at a path. Returns `0` or a negative
/// `FS_ERR_*` code (`FS_ERR_DIRECTORY_NOT_EMPTY`, `FS_ERR_NOT_A_DIRECTORY`).
pub extern "C" fn codira_fs_rmdir(path_addr: usize, path_len: usize) -> i32 {
    guarded(|| {
        // Safety: the program passes a path it owns.
        let path = match unsafe { path_from(path_addr, path_len) } {
            Ok(path) => path,
            Err(code) => return code,
        };
        match retry(|| fs::remove_dir(path)) {
            Ok(()) => 0,
            Err(error) => error_code(&error),
        }
    })
}

/// Writes the 32-byte metadata record (module docs) of the path to
/// `out_addr`. `follow` non-zero follows a final symbolic link (`stat`),
/// zero describes the link itself (`lstat`). Returns `0` or a negative
/// `FS_ERR_*` code, writing nothing.
pub extern "C" fn codira_fs_stat(
    path_addr: usize,
    path_len: usize,
    follow: u32,
    out_addr: usize,
) -> i32 {
    guarded(|| {
        // Safety: the program passes a path it owns.
        let path = match unsafe { path_from(path_addr, path_len) } {
            Ok(path) => path,
            Err(code) => return code,
        };
        if out_addr == 0 {
            return refuse(FS_ERR_INVALID_ARGUMENT);
        }
        let result = retry(|| {
            if follow != 0 {
                fs::metadata(path)
            } else {
                fs::symlink_metadata(path)
            }
        });
        let metadata = match result {
            Ok(metadata) => metadata,
            Err(error) => return error_code(&error),
        };
        let kind = if metadata.is_file() {
            FS_KIND_FILE
        } else if metadata.is_dir() {
            FS_KIND_DIR
        } else if metadata.file_type().is_symlink() {
            FS_KIND_SYMLINK
        } else {
            FS_KIND_OTHER
        };
        let (secs, nanos) = match metadata.modified() {
            Ok(time) => match time.duration_since(UNIX_EPOCH) {
                Ok(after) => (after.as_secs() as i64, after.subsec_nanos()),
                Err(before) => {
                    let d = before.duration();
                    // Whole seconds before the epoch, rounded toward minus
                    // infinity, with the fraction counted forward.
                    if d.subsec_nanos() == 0 {
                        (-(d.as_secs() as i64), 0)
                    } else {
                        (-(d.as_secs() as i64) - 1, 1_000_000_000 - d.subsec_nanos())
                    }
                }
            },
            Err(_) => (0, 0),
        };
        let flags = u64::from(metadata.permissions().readonly()) | (u64::from(nanos) << 32);
        let record = [kind, metadata.len(), secs as u64, flags];
        for (i, word) in record.iter().enumerate() {
            // Safety: the program passes 32 writable bytes; the address may
            // be unaligned.
            unsafe { ((out_addr + 8 * i) as *mut u64).write_unaligned(word.to_le()) };
        }
        0
    })
}

/// Opens the directory at a path for listing. Returns a handle (positive) or
/// a negative `FS_ERR_*` code (`FS_ERR_NOT_A_DIRECTORY` for a file).
pub extern "C" fn codira_fs_dir_open(path_addr: usize, path_len: usize) -> i64 {
    guarded(|| {
        // Safety: the program passes a path it owns.
        let path = match unsafe { path_from(path_addr, path_len) } {
            Ok(path) => path,
            Err(code) => return i64::from(code),
        };
        let listing = match retry(|| fs::read_dir(path)) {
            Ok(listing) => listing,
            Err(error) => return i64::from(error_code(&error)),
        };
        match DIRS.lock().insert(Arc::new(Mutex::new(listing))) {
            Ok(handle) => handle,
            Err(_) => i64::from(refuse(FS_ERR_TOO_MANY_OPEN)),
        }
    })
}

/// Copies the next entry's name to `buf_addr..buf_addr + cap` and returns its
/// length; `0` at the end; a negative `FS_ERR_*` code on failure
/// (`FS_ERR_PATH_NOT_UTF8` skips an entry, `FS_ERR_PATH_TOO_LONG` is a name
/// longer than `cap`, which is also consumed).
pub extern "C" fn codira_fs_dir_next(handle: i64, buf_addr: usize, cap: usize) -> i64 {
    guarded(|| {
        if let Err(code) = check_buffer(buf_addr, cap) {
            return i64::from(code);
        }
        let Some(listing) = DIRS.lock().get(handle).cloned() else {
            return i64::from(refuse(super::FS_ERR_BAD_HANDLE));
        };
        let entry = match retry(|| listing.lock().next().transpose()) {
            Ok(Some(entry)) => entry,
            Ok(None) => return 0,
            Err(error) => return i64::from(error_code(&error)),
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return i64::from(refuse(FS_ERR_PATH_NOT_UTF8));
        };
        if name.len() > cap {
            return i64::from(refuse(FS_ERR_PATH_TOO_LONG));
        }
        // Safety: the program passes `cap` writable bytes; names are not
        // empty.
        unsafe { std::ptr::copy_nonoverlapping(name.as_ptr(), buf_addr as *mut u8, name.len()) };
        name.len() as i64
    })
}

/// Closes a directory listing. Returns `0` or `FS_ERR_BAD_HANDLE`.
pub extern "C" fn codira_fs_dir_close(handle: i64) -> i32 {
    guarded(|| {
        if DIRS.lock().remove(handle).is_some() {
            0
        } else {
            refuse(super::FS_ERR_BAD_HANDLE)
        }
    })
}

/// Creates a new, uniquely named file in the directory at `dir_addr` (the
/// system's temporary directory when `dir_len` is 0), opened for reading and
/// writing, and writes its path to `path_addr..path_addr + path_cap`, its
/// length to the `u64` at `len_addr`. Returns the file handle (positive) or a
/// negative `FS_ERR_*` code; on a failure after creating the file, the file
/// is removed.
pub extern "C" fn codira_fs_temp_file(
    dir_addr: usize,
    dir_len: usize,
    path_addr: usize,
    path_cap: usize,
    len_addr: usize,
) -> i64 {
    guarded(|| {
        if let Err(code) = check_buffer(path_addr, path_cap) {
            return i64::from(code);
        }
        if path_addr == 0 || len_addr == 0 {
            return i64::from(refuse(FS_ERR_INVALID_ARGUMENT));
        }
        let dir = if dir_len == 0 {
            std::env::temp_dir()
        } else {
            // Safety: the program passes a path it owns.
            match unsafe { path_from(dir_addr, dir_len) } {
                Ok(path) => path.to_path_buf(),
                Err(code) => return i64::from(code),
            }
        };
        for _ in 0..32 {
            let mut random = [0u8; 8];
            if getrandom::getrandom(&mut random).is_err() {
                return i64::from(refuse(super::FS_ERR_OTHER));
            }
            let name = format!(".codira-{:016x}", u64::from_le_bytes(random));
            let path = dir.join(name);
            let created = retry(|| {
                let mut options = OpenOptions::new();
                options.read(true).write(true).create_new(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                options.open(&path)
            });
            let file: File = match created {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return i64::from(error_code(&error)),
            };
            let Some(text) = path.to_str().filter(|text| text.len() <= path_cap) else {
                drop(file);
                let _ = fs::remove_file(&path);
                return i64::from(refuse(if path.to_str().is_some() {
                    FS_ERR_PATH_TOO_LONG
                } else {
                    FS_ERR_PATH_NOT_UTF8
                }));
            };
            let open = OpenFile {
                file: Arc::new(file),
                readable: true,
                writable: true,
            };
            let Some(handle) = FILES.lock().insert(open) else {
                let _ = fs::remove_file(&path);
                return i64::from(refuse(FS_ERR_TOO_MANY_OPEN));
            };
            // Safety: the program passes `path_cap` writable bytes and a
            // writable `u64`.
            unsafe {
                std::ptr::copy_nonoverlapping(text.as_ptr(), path_addr as *mut u8, text.len());
                (len_addr as *mut u64).write_unaligned((text.len() as u64).to_le());
            }
            return handle;
        }
        i64::from(refuse(super::FS_ERR_ALREADY_EXISTS))
    })
}

/// The definitions of every function in this module.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_fs_mkdir as extern "C" fn(usize, usize, u32) -> i32,
            "codira_fs_mkdir",
        ),
        IntoFunctionDefinition::into(
            codira_fs_rmdir as extern "C" fn(usize, usize) -> i32,
            "codira_fs_rmdir",
        ),
        IntoFunctionDefinition::into(
            codira_fs_stat as extern "C" fn(usize, usize, u32, usize) -> i32,
            "codira_fs_stat",
        ),
        IntoFunctionDefinition::into(
            codira_fs_dir_open as extern "C" fn(usize, usize) -> i64,
            "codira_fs_dir_open",
        ),
        IntoFunctionDefinition::into(
            codira_fs_dir_next as extern "C" fn(i64, usize, usize) -> i64,
            "codira_fs_dir_next",
        ),
        IntoFunctionDefinition::into(
            codira_fs_dir_close as extern "C" fn(i64) -> i32,
            "codira_fs_dir_close",
        ),
        IntoFunctionDefinition::into(
            codira_fs_temp_file as extern "C" fn(usize, usize, usize, usize, usize) -> i64,
            "codira_fs_temp_file",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_fs::{
        codira_fs_close, codira_fs_read, codira_fs_seek, codira_fs_write, FS_ERR_ALREADY_EXISTS,
        FS_ERR_DIRECTORY_NOT_EMPTY, FS_ERR_NOT_A_DIRECTORY, FS_ERR_NOT_FOUND,
    };

    fn raw(path: &str) -> (usize, usize) {
        (path.as_ptr() as usize, path.len())
    }

    fn stat(path: &str, follow: bool) -> Result<[u64; 4], i32> {
        let mut record = [0u64; 4];
        let (addr, len) = raw(path);
        match codira_fs_stat(addr, len, u32::from(follow), record.as_mut_ptr() as usize) {
            0 => Ok(record),
            code => Err(code),
        }
    }

    fn list(path: &str) -> Result<Vec<String>, i32> {
        let (addr, len) = raw(path);
        let handle = codira_fs_dir_open(addr, len);
        if handle < 0 {
            return Err(handle as i32);
        }
        let mut names = Vec::new();
        let mut buf = [0u8; 300];
        loop {
            match codira_fs_dir_next(handle, buf.as_mut_ptr() as usize, buf.len()) {
                0 => break,
                n if n > 0 => names.push(String::from_utf8(buf[..n as usize].to_vec()).unwrap()),
                code => panic!("dir_next: {code}"),
            }
        }
        assert_eq!(codira_fs_dir_close(handle), 0);
        assert_eq!(codira_fs_dir_close(handle), super::super::FS_ERR_BAD_HANDLE);
        names.sort();
        Ok(names)
    }

    #[test]
    fn directories_are_made_listed_and_removed() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().to_str().unwrap();
        let nested = format!("{base}/a/b/c");
        let (addr, len) = raw(&nested);
        // Not recursive: the parent is missing.
        assert_eq!(codira_fs_mkdir(addr, len, 0), FS_ERR_NOT_FOUND);
        assert_eq!(codira_fs_mkdir(addr, len, 1), 0);
        // Recursive is idempotent; plain mkdir on an existing path is not.
        assert_eq!(codira_fs_mkdir(addr, len, 1), 0);
        assert_eq!(codira_fs_mkdir(addr, len, 0), FS_ERR_ALREADY_EXISTS);
        std::fs::write(format!("{base}/a/file.txt"), b"hello").unwrap();
        assert_eq!(list(&format!("{base}/a")).unwrap(), ["b", "file.txt"]);
        assert_eq!(list(&nested).unwrap(), Vec::<String>::new());
        assert_eq!(
            list(&format!("{base}/a/file.txt")),
            Err(FS_ERR_NOT_A_DIRECTORY)
        );
        assert_eq!(list(&format!("{base}/missing")), Err(FS_ERR_NOT_FOUND));
        // rmdir: only empty directories.
        let parent = format!("{base}/a");
        let (aa, al) = raw(&parent);
        assert_eq!(codira_fs_rmdir(aa, al), FS_ERR_DIRECTORY_NOT_EMPTY);
        assert_eq!(codira_fs_rmdir(addr, len), 0);
        assert_eq!(codira_fs_rmdir(addr, len), FS_ERR_NOT_FOUND);
    }

    #[test]
    fn stat_reports_kind_size_time_and_permissions() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().to_str().unwrap();
        let file = format!("{base}/f.bin");
        std::fs::write(&file, vec![7u8; 1234]).unwrap();
        let record = stat(&file, true).unwrap();
        assert_eq!((record[0], record[1]), (FS_KIND_FILE, 1234));
        let expected = std::fs::metadata(&file).unwrap().modified().unwrap();
        let expected = expected.duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(record[2], expected.as_secs());
        assert_eq!(record[3] >> 32, u64::from(expected.subsec_nanos()));
        assert_eq!(record[3] & 1, 0);
        let mut permissions = std::fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&file, permissions).unwrap();
        assert_eq!(stat(&file, true).unwrap()[3] & 1, 1);
        assert_eq!(stat(base, true).unwrap()[0], FS_KIND_DIR);
        assert_eq!(stat(&format!("{base}/nope"), true), Err(FS_ERR_NOT_FOUND));
        #[cfg(unix)]
        {
            let link = format!("{base}/link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert_eq!(stat(&link, false).unwrap()[0], FS_KIND_SYMLINK);
            assert_eq!(stat(&link, true).unwrap()[0], FS_KIND_FILE);
        }
        let (addr, len) = raw(&file);
        assert_eq!(codira_fs_stat(addr, len, 1, 0), FS_ERR_INVALID_ARGUMENT);
    }

    #[test]
    fn temp_files_are_new_private_and_open() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().to_str().unwrap();
        let (da, dl) = raw(base);
        let mut path = [0u8; 512];
        let mut path_len = 0u64;
        let make = |path: &mut [u8], path_len: &mut u64| {
            codira_fs_temp_file(
                da,
                dl,
                path.as_mut_ptr() as usize,
                path.len(),
                path_len as *mut u64 as usize,
            )
        };
        let handle = make(&mut path, &mut path_len);
        assert!(handle > 0, "{handle}");
        let first = std::str::from_utf8(&path[..path_len as usize])
            .unwrap()
            .to_owned();
        // Under `base`, with the platform's separator.
        assert!(
            first.starts_with(&format!("{base}/.codira-"))
                || first.starts_with(&format!("{base}\\.codira-")),
            "{first}"
        );
        // It is writable and readable through the handle.
        assert_eq!(codira_fs_write(handle, b"scratch".as_ptr() as usize, 7), 7);
        assert_eq!(codira_fs_seek(handle, 0, 0), 0);
        let mut back = [0u8; 16];
        assert_eq!(codira_fs_read(handle, back.as_mut_ptr() as usize, 16), 7);
        assert_eq!(&back[..7], b"scratch");
        assert_eq!(codira_fs_close(handle), 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&first).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A second call makes a different file.
        let mut path2 = [0u8; 512];
        let mut len2 = 0u64;
        let second = make(&mut path2, &mut len2);
        assert!(second > 0);
        assert_ne!(&path[..path_len as usize], &path2[..len2 as usize]);
        assert_eq!(codira_fs_close(second), 0);
        // A buffer that is too small removes the file it made.
        let before = std::fs::read_dir(base).unwrap().count();
        let mut tiny = [0u8; 4];
        let mut tiny_len = 0u64;
        assert_eq!(
            make(&mut tiny, &mut tiny_len),
            i64::from(FS_ERR_PATH_TOO_LONG)
        );
        assert_eq!(std::fs::read_dir(base).unwrap().count(), before);
        // The default directory is the system's temporary directory.
        let mut sys = [0u8; 512];
        let mut sys_len = 0u64;
        let handle = codira_fs_temp_file(
            0,
            0,
            sys.as_mut_ptr() as usize,
            sys.len(),
            &mut sys_len as *mut u64 as usize,
        );
        assert!(handle > 0);
        let sys_path = std::str::from_utf8(&sys[..sys_len as usize])
            .unwrap()
            .to_owned();
        assert!(sys_path.starts_with(std::env::temp_dir().to_str().unwrap()));
        assert_eq!(codira_fs_close(handle), 0);
        std::fs::remove_file(sys_path).unwrap();
    }
}
