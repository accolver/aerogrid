use std::process::Command;

#[test]
fn aerospaced_binary_handles_help_version_and_invalid_flags() {
    let bin = env!("CARGO_BIN_EXE_aerospaced");

    for flag in ["-h", "--help"] {
        let res = Command::new(bin).arg(flag).output();
        assert!(res.is_ok());
        if let Ok(out) = res {
            assert_eq!(out.status.code(), Some(0));
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("aerospaced "));
        }
    }

    for flag in ["-v", "--version"] {
        let res = Command::new(bin).arg(flag).output();
        assert!(res.is_ok());
        if let Ok(out) = res {
            assert_eq!(out.status.code(), Some(0));
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("aerospaced "));
        }
    }

    let trailing = Command::new(bin).args(["--help", "--bogus"]).output();
    assert!(trailing.is_ok());
    if let Ok(out) = trailing {
        assert_eq!(out.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("ERROR:"));
    }
}
