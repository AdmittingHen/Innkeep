// SPDX-License-Identifier: GPL-2.0-or-later
//! End-to-end tests of the `innkeep` binary.

use std::path::Path;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_innkeep");

fn run(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(BIN).args(args).output().expect("run innkeep");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn demo_runs_on_emulator() {
    let (code, stdout, _) = run(&["run", "--demo", "--backend", "emu"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("sum(1..100) = 5050"), "{stdout}");
}

#[test]
fn guest_exit_code_becomes_process_exit_code() {
    // mov al,42 ; mov dx,0x504 ; out dx,al ; hlt
    let dir = std::env::temp_dir().join(format!("innkeep-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let image = dir.join("exit42.bin");
    std::fs::write(&image, [0xB0, 42, 0xBA, 0x04, 0x05, 0xEE, 0xF4]).unwrap();
    let (code, _, _) = run(&["run", "--backend", "emu", image.to_str().unwrap()]);
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(code, 42);
}

#[test]
fn backends_lists_emulator_as_available() {
    let (code, stdout, _) = run(&["backends"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("emu   available"), "{stdout}");
}

/// Runs only where KVM works (e.g. your Linux machines); skipped elsewhere.
#[test]
fn demo_runs_on_kvm_when_available() {
    if !Path::new("/dev/kvm").exists() {
        eprintln!("skipping: no /dev/kvm on this host");
        return;
    }
    let (code, stdout, stderr) = run(&["run", "--demo", "--backend", "kvm"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("self-test passed"), "{stdout}");
}
