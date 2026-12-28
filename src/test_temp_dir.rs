//! A private temporary directory for one test process, removed when it exits.
//!
//! The tests build their scratch paths from `std::env::temp_dir()` and many
//! never remove them. A cargo runner, wrapper script or environment setting
//! misses a test binary started directly, so the redirect happens inside the
//! test program: a constructor entry point runs before `main` and before any
//! thread exists, creates a fresh directory below the temporary directory and
//! points `TMPDIR` at it. An `atexit` hook removes exactly the directory this
//! process created, including a tree a failing test left read-only.
//!
//! A pre-existing entry is never adopted, changed or removed: when a name is
//! already taken another candidate name is tried. Only when no candidate can
//! be created is `TMPDIR` left as it was, and nothing is then removed at exit.
//!
//! Unix only. Included under `#[cfg(all(test, unix))]` by `src/main.rs` and by
//! path from the integration tests in `tests/`.

use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::OnceLock;

/// The directory this process created and its creator, recorded before exit
/// can reach the hook.
struct Created {
    path: PathBuf,
    pid: u32,
}

static CREATED: OnceLock<Created> = OnceLock::new();

/// Alphabet of the short directory name: digits, uppercase letters, lowercase.
const DIGITS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// The process id in base 62: at most four characters, three below 238,328.
/// The name stays this short, and a retry adds only one character, because
/// tests bind Unix sockets below the directory, and a socket path is limited
/// to 104 bytes on macOS and 108 on Linux.
fn short_id(mut pid: u32) -> String {
    let mut chars = Vec::new();
    loop {
        chars.push(DIGITS[(pid % 62) as usize] as char);
        pid /= 62;
        if pid == 0 {
            break;
        }
    }
    chars.iter().rev().collect()
}

/// The total number of candidate names: the process-id name and one per
/// base-62 character appended to it.
const ATTEMPTS: u32 = 63;

/// The directory name for one attempt: the short process id, then the same id
/// with one base-62 character appended.
fn candidate(pid: u32, attempt: u32) -> String {
    let id = short_id(pid);
    if attempt == 0 {
        id
    } else {
        let suffix = DIGITS[((attempt - 1) % DIGITS.len() as u32) as usize] as char;
        format!("{id}{suffix}")
    }
}

/// Creates a fresh directory below `base` and returns its path. The
/// process-id name is tried first; when that name is already taken the next
/// candidate is tried, so an existing directory or file is never adopted,
/// changed or removed. Any other error ends the search, because every
/// candidate shares the same parent directory.
fn create_directory(base: &std::path::Path, pid: u32) -> Option<PathBuf> {
    for attempt in 0..ATTEMPTS {
        let path = base.join(candidate(pid, attempt));
        // `create_dir`, never `create_dir_all`: an existing directory or file
        // is not ours and must not be adopted.
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Some(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    None
}

/// Removes a directory tree, making each directory writable before removing
/// what it holds: a test that failed while a fixture directory was read-only
/// still leaves nothing behind. Errors are ignored because the process is
/// exiting.
fn remove_tree(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                remove_tree(&entry.path());
            }
        }
        let _ = std::fs::remove_dir(path);
    } else {
        let _ = std::fs::remove_file(path);
    }
}

/// Creates this process's directory and points `TMPDIR` at it.
extern "C" fn init() {
    let base = std::env::temp_dir();
    if !base.is_absolute() {
        return;
    }
    let pid = std::process::id();
    let Some(path) = create_directory(&base, pid) else {
        return;
    };
    // SAFETY: `cleanup` is an `extern "C"` function that returns normally, as
    // `atexit` requires, and `atexit` is called with nothing running yet.
    if unsafe { libc::atexit(cleanup) } != 0 {
        remove_tree(&path);
        return;
    }
    std::env::set_var("TMPDIR", &path);
    let _ = CREATED.set(Created { path, pid });
}

/// Removes the directory `init` created, and only from the process that
/// created it: a forked child inherits the static and must not delete its
/// parent's directory.
extern "C" fn cleanup() {
    let Some(created) = CREATED.get() else {
        return;
    };
    if created.pid != std::process::id() {
        return;
    }
    remove_tree(&created.path);
}

// A constructor entry point: `.init_array` on Linux and `__mod_init_func` on
// macOS both run before `main`.
#[used]
#[cfg_attr(target_os = "linux", link_section = ".init_array")]
#[cfg_attr(target_os = "macos", link_section = "__DATA,__mod_init_func")]
static INIT: extern "C" fn() = init;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("test-temp-dir-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn an_existing_entry_is_not_adopted_and_another_name_is_used() {
        let base = scratch("taken");
        let pid = 54_321;
        let taken_dir = base.join(candidate(pid, 0));
        std::fs::create_dir(&taken_dir).unwrap();
        std::fs::write(taken_dir.join("keep.txt"), "not ours").unwrap();
        let taken_file = base.join(candidate(pid, 1));
        std::fs::write(&taken_file, "also not ours").unwrap();

        let created = create_directory(&base, pid).expect("another name must be free");

        assert_eq!(created, base.join(candidate(pid, 2)));
        assert_eq!(
            std::fs::read_to_string(taken_dir.join("keep.txt")).unwrap(),
            "not ours"
        );
        assert_eq!(
            std::fs::read_to_string(&taken_file).unwrap(),
            "also not ours"
        );
        let mode = std::fs::metadata(&created).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        remove_tree(&created);
        assert!(!created.exists());
        assert!(taken_dir.join("keep.txt").exists());
        assert!(taken_file.exists());
        remove_tree(&base);
    }
}
