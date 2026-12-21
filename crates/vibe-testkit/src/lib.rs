//! What the workspace's tests share. Not shipped: a dev-dependency only.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Writes `body` to `path` as a program a test can run straight away, mode
/// 755, replacing what's there.
///
/// A test must not write a program itself. While the file is open for
/// writing, another test thread may start a process, and the child holds a
/// copy of that descriptor until it execs; running the program meanwhile
/// fails with "Text file busy" (ETXTBSY). Writing beside its place and
/// renaming it in doesn't help, as the busy file is the same one under its
/// new name. So a child writes it: this process never has it open, and has
/// nothing to pass on.
pub fn write_executable(path: impl AsRef<Path>, body: impl AsRef<[u8]>) {
    let path = path.as_ref();
    let mut child = Command::new("/bin/sh")
        .args(["-c", r#"rm -f "$1" && cat >"$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("can't start sh to write {}: {e}", path.display()));
    let mut stdin = child.stdin.take().expect("a pipe");
    stdin
        .write_all(body.as_ref())
        .unwrap_or_else(|e| panic!("can't write {}: {e}", path.display()));
    drop(stdin);
    let status = child.wait().expect("sh was started");
    assert!(status.success(), "writing {}: {status}", path.display());
}

/// Copies the program at `from` to `to`, mode 755, for a test to run
/// straight away: [`write_executable`] for a file that's there already.
pub fn copy_executable(from: impl AsRef<Path>, to: impl AsRef<Path>) {
    let (from, to) = (from.as_ref(), to.as_ref());
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r#"rm -f "$2" && cat "$1" >"$2" && chmod 755 "$2""#,
            "sh",
        ])
        .args([from, to])
        .status()
        .unwrap_or_else(|e| panic!("can't start sh to copy {}: {e}", from.display()));
    assert!(
        status.success(),
        "copying {} to {}: {status}",
        from.display(),
        to.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Threads start processes without a pause while programs are written
    /// and run at once: what `fs::write` and `set_permissions` fail at
    /// in a few of every hundred tries on Linux.
    #[test]
    fn a_program_runs_as_soon_as_its_written_whatever_else_is_starting() {
        let dir = tempfile::tempdir().unwrap();
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        Command::new("/bin/sh").args(["-c", ":"]).status().unwrap();
                    }
                });
            }
            for i in 0..100 {
                let program = dir.path().join(format!("p{i}"));
                write_executable(&program, format!("#!/bin/sh\necho {i}\n"));
                let out = Command::new(&program)
                    .output()
                    .unwrap_or_else(|e| panic!("{i}: {e}"));
                assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{i}\n"));
                let copy = dir.path().join(format!("c{i}"));
                copy_executable(&program, &copy);
                let out = Command::new(&copy)
                    .output()
                    .unwrap_or_else(|e| panic!("{i}: {e}"));
                assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{i}\n"));
            }
            done.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn a_program_replaces_the_one_before_and_can_be_run() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("p");
        write_executable(&program, "#!/bin/sh\necho one\n");
        write_executable(&program, b"#!/bin/sh\necho two\n");
        let mode = std::fs::metadata(&program).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let out = Command::new(&program).output().unwrap();
        assert_eq!(out.stdout, b"two\n");
    }
}
