use super::*;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};

#[test]
fn the_nofile_limit_caps_open_files() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "ulimit -n"]).stdout(Stdio::piped());
    // SAFETY: the closure only makes setrlimit(2) calls, which are
    // async-signal-safe.
    unsafe {
        cmd.pre_exec(|| apply_rlimits(37, 0));
    }
    let out = cmd.output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "37");
}

#[test]
fn sigterm_reaches_the_child() {
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    sigterm(&mut child).unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(15));
}
