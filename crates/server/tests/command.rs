//! The commands that only print something.

use std::{path::Path, process::Command};

/// What it prints, if it succeeds.
fn run(args: &[&str], spare: Option<&str>) -> Option<String> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lilypad-server"));
    command.args(args).env_remove("LILYPAD_SPARE_PIN");
    command.envs(spare.map(|s| ("LILYPAD_SPARE_PIN", s)));
    let output = command.output().unwrap();
    output.status.success().then(|| String::from_utf8(output.stdout).unwrap().trim().to_string())
}

#[test]
fn keys_for_later() {
    let dir = std::env::temp_dir().join(format!("lilypad-new-key-{}", std::process::id()));
    let text = |p: &Path| p.to_str().unwrap().to_string();
    let (data, next) = (text(&dir.join("data")), dir.join("next.key"));
    let address = |spare| run(&["address", "--data", &data, "--public-host", "a"], spare).unwrap();
    let plain = address(None);
    let (place, pin) = plain.split_once('/').unwrap();
    assert_eq!((place, pin.len()), ("a:5459", 52));

    let spare = run(&["new-key", &text(&next)], None).unwrap();
    assert_eq!(address(Some(&spare)), format!("{plain},{spare}"));
    assert_eq!(address(None), plain);
    let flag = ["address", "--data", &data, "--public-host", "a", "--spare-pin", &spare];
    assert_eq!(run(&flag, None).unwrap(), address(Some(&spare)));
    let proxied = ["--behind-proxy", "--data", &data, "--public-host", "a", "address"];
    assert_eq!(run(&proxied, Some(&spare)).unwrap(), "a:5459", "no pins at all");
    assert_eq!(run(&["address", "--data", &data], Some("junk")), None);

    let before = std::fs::read(&next).unwrap();
    assert_eq!(run(&["new-key", &text(&next)], None), None);
    assert_eq!(std::fs::read(&next).unwrap(), before, "left alone");

    // The day it is needed. The setting may stay.
    std::fs::rename(&next, dir.join("data/server.key")).unwrap();
    assert_eq!(address(Some(&spare)), format!("a:5459/{spare}"));
    std::fs::remove_dir_all(dir).unwrap();
}
