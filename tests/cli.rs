//! End-to-end tests that run the real cpupig binary.

use std::process::Command;

fn cpupig(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cpupig"))
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("failed to run cpupig")
}

#[test]
fn default_view_shows_cpu_and_pigs() {
    let out = cpupig(&["-n", "5"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("cpupig"), "{text}");
    assert!(text.contains("CPU"), "{text}");
    assert!(text.contains("The pigs"), "{text}");
    assert!(
        !text.contains("\x1b["),
        "NO_COLOR should disable ANSI codes"
    );
}

#[test]
fn grouped_and_user_views_run() {
    for args in [
        &["-g"][..],
        &["-u", "-n", "3"],
        &["--no-color", "-g", "-u"],
        &["-c", "-t"],
    ] {
        let out = cpupig(args);
        assert!(out.status.success(), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("CPU"));
    }
}

#[test]
fn user_view_does_not_depend_on_the_environment() {
    for user in [None, Some("no-such-user-zzz")] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cpupig"));
        cmd.args(["-u", "-n", "3"]).env("NO_COLOR", "1");
        cmd.env_remove("USER").env_remove("LOGNAME");
        if let Some(user) = user {
            cmd.env("USER", user);
        }
        let out = cmd.output().expect("failed to run cpupig");
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("The pigs"), "USER={user:?}: {text}");
    }
}

#[test]
fn filter_finds_nothing_gracefully() {
    let out = cpupig(&["-f", "no-such-process-zzz"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("No processes matched."));
}

#[test]
fn kill_unknown_name_fails() {
    let out = cpupig(&["kill", "no-such-process-zzz", "-y"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no process matching"));
}

#[test]
fn kill_terminates_own_child() {
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let pid = child.id().to_string();
    let out = cpupig(&["kill", &pid, "-y"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let status = child.wait().unwrap();
    assert!(!status.success(), "sleep should have been terminated");
}

#[test]
fn kill_skips_a_process_that_exited_while_asking() {
    use std::io::{Read, Write};
    use std::process::Stdio;

    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let mut pig = Command::new(env!("CARGO_BIN_EXE_cpupig"))
        .args(["kill", &child.id().to_string()])
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait for the question, then let the process go before answering.
    let mut stdout = pig.stdout.take().unwrap();
    let (mut seen, mut byte) = (Vec::new(), [0u8]);
    while !String::from_utf8_lossy(&seen).contains("Proceed?") {
        assert_eq!(stdout.read(&mut byte).unwrap(), 1, "no question asked");
        seen.push(byte[0]);
    }
    child.kill().unwrap();
    child.wait().unwrap();
    pig.stdin.take().unwrap().write_all(b"y\n").unwrap();

    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    assert!(pig.wait().unwrap().success());
    assert!(rest.contains("Nothing killed."), "{rest}");
    assert!(rest.contains("1 process(es) had already exited."), "{rest}");
    assert!(!rest.contains("Sent SIGTERM"), "{rest}");
}

#[test]
fn version_flag() {
    let out = cpupig(&["--version"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("cpupig "));
}

#[test]
fn rejects_silly_samples() {
    assert_eq!(cpupig(&["-s", "0"]).status.code(), Some(2));
    assert_eq!(cpupig(&["-w", "nan"]).status.code(), Some(2));
}
