//! Helpers shared by the tests of the other crates.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Write `script` to `path` and make it executable, ready to be run at once.
///
/// The file is written by a child process, never by this one. Tests run on threads of
/// one process, and starting a program copies every open file descriptor into the new
/// process until it calls `exec`. A script written here with `std::fs::write` could
/// therefore still be open for writing in a process another test had just started, and
/// running it then fails with "Text file busy" (`ETXTBSY`). Closing the file first, or
/// writing under another name and renaming, does not help: the copy belongs to the other
/// process and follows the file. A child that does the writing keeps the descriptor out
/// of this process altogether.
pub fn write_executable(path: &Path, script: &str) {
    let mut writer = Command::new("sh")
        .args(["-c", "cat > \"$0\""])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start sh to write {}: {e}", path.display()));
    let mut stdin = writer.stdin.take().expect("stdin was piped");
    stdin.write_all(script.as_bytes()).unwrap_or_else(|e| panic!("cannot write {}: {e}", path.display()));
    drop(stdin);
    let status = writer.wait().unwrap_or_else(|e| panic!("cannot write {}: {e}", path.display()));
    assert!(status.success(), "cannot write {}: {status}", path.display());
    set_executable(path);
}

#[cfg(unix)]
fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    // Changing the mode does not open the file, so it is safe to do from this process.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|e| panic!("cannot make {} executable: {e}", path.display()));
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) {}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn writes_the_script_whole_and_replaces_an_older_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a stub");
        write_executable(&path, "#!/bin/sh\necho one\n");
        write_executable(&path, "#!/bin/sh\necho \"$1\" 'two'\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "#!/bin/sh\necho \"$1\" 'two'\n");
        let out = Command::new(&path).arg("is").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "is two\n");
    }

    /// The race this helper exists for: many threads each writing a script and running it.
    #[test]
    fn scripts_written_on_many_threads_start_every_time() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let dir = dir.path();
                scope.spawn(move || {
                    for round in 0..25 {
                        let path = dir.join(format!("stub-{thread}-{round}"));
                        write_executable(&path, "#!/bin/sh\nexit 0\n");
                        let status = Command::new(&path).status().unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                        assert!(status.success());
                    }
                });
            }
        });
    }
}
