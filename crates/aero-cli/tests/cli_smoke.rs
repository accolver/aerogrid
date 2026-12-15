#![forbid(unsafe_code)]

use std::process::Command;

#[test]
fn aerospace_binary_exits_with_upstream_codes() {
    let bin = env!("CARGO_BIN_EXE_aerospace");

    let no_args = Command::new(bin).output();
    assert!(no_args.is_ok());
    if let Ok(out) = no_args {
        assert_eq!(out.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("USAGE: aerospace"));
    }

    let help = Command::new(bin).arg("--help").output();
    assert!(help.is_ok());
    if let Ok(out) = help {
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("USAGE: aerospace"));
    }

    let ok_true = Command::new(bin).arg("true").output();
    assert!(ok_true.is_ok());
    if let Ok(out) = ok_true {
        assert_eq!(out.status.code(), Some(0));
    }

    let ok_false = Command::new(bin).arg("false").output();
    assert!(ok_false.is_ok());
    if let Ok(out) = ok_false {
        assert_eq!(out.status.code(), Some(1));
    }

    let version = Command::new(bin).arg("--version").output();
    assert!(version.is_ok());
    if let Ok(out) = version {
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("aerospace CLI client version:"));
    }
}
