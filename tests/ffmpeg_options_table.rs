//! The checked-in option table has to match what the generator produces from
//! the checked-in dumps. Needs `python3`; no ffmpeg is run.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn table_is_what_the_generator_writes_from_the_checked_in_dumps() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let scratch = tempfile::tempdir().expect("temp dir");
    let regenerated = scratch.path().join("table.rs");

    let output = Command::new("python3")
        .arg(repo.join("scripts/generate-ffmpeg-options.py"))
        .arg("--output")
        .arg(&regenerated)
        .output()
        .expect("python3 is needed to check the ffmpeg option table");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        fs::read_to_string(&regenerated).expect("regenerated table")
            == fs::read_to_string(repo.join("src/ffmpeg_options/table.rs")).expect("table"),
        "src/ffmpeg_options/table.rs is stale; run scripts/generate-ffmpeg-options.py"
    );
}

#[test]
fn capture_checks_the_version_first_and_keeps_the_relative_binary_for_probes() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = tempfile::tempdir().unwrap();
    let binary = scratch.path().join("fake-ffmpeg");
    fs::write(&binary, r#"#!/bin/sh
case "$*" in
  "-hide_banner -version") echo "ffmpeg version $MAJOR.0" ;;
  "-hide_banner -h full")
    echo "help" >> "$LOG"
    printf '%s\n' '-ss <time>   ' 'AVCodecContext AVOptions:' 'AVFormatContext AVOptions:' 'AVFilter AVOptions:' ;;
  "-nostdin -hide_banner -ss") echo "Missing argument for option 'ss'" ;;
  *) echo "Unrecognized option" ;;
esac
"#).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let log = scratch.path().join("calls");
    let capture = |major: &str| {
        Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/generate-ffmpeg-options.py"))
            .args(["--capture", "dump", "--ffmpeg", "./fake-ffmpeg"])
            .current_dir(scratch.path())
            .env("MAJOR", major)
            .env("LOG", &log)
            .output()
            .unwrap()
    };
    let unsupported = capture("9");
    assert!(!unsupported.status.success());
    assert!(String::from_utf8_lossy(&unsupported.stderr).contains("expected ffmpeg 8.x"));
    assert!(!log.exists());
    let supported = capture("8");
    assert!(
        supported.status.success(),
        "{}",
        String::from_utf8_lossy(&supported.stderr)
    );
    let help = fs::read_to_string(scratch.path().join("dump/help-full.txt")).unwrap();
    assert!(help.lines().all(|line| line.trim_end() == line));
    let probes = fs::read_to_string(scratch.path().join("dump/probed-options.txt")).unwrap();
    assert!(probes.lines().any(|line| line == "ss Value"));
}
