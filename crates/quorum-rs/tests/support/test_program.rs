//! Stand-in programs for tests to run. Integration tests and the library's
//! unit tests include this file with `#[path]`.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Writes `script` to `path` as an executable program.
///
/// A child `sh` writes the file and has exited when this returns, so this
/// process never holds it open for writing. Linux refuses to run a file that
/// any process holds open for writing (`ETXTBSY`), and a descriptor this
/// process held would be copied into every child another test thread forks
/// until that child's exec.
pub(crate) fn write_program(path: &Path, script: &str) {
    let mut writer = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("sh starts");
    writer
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(script.as_bytes())
        .expect("the script reaches sh");
    let status = writer.wait().expect("sh ends");
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
}
