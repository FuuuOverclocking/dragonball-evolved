//! Root disks for tests, with a program that does what the test needs and reboots.
//!
//! Also used by the tests inside `vmm`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The only program on the root disk.
const INIT_SOURCE: &str = include_str!("init.c");

/// Runs a host tool that the calling test cannot do without.
pub fn run(command: &mut Command) -> Vec<u8> {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{command:?}: {error}"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{command:?}: {stderr}");
    output.stdout
}

/// Contents that show it when any sector ends up in the wrong place.
pub fn pattern(len: usize) -> Vec<u8> {
    (0..len / 8)
        .flat_map(|i| (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes())
        .collect()
}

/// Creates a directory in `dir` with what goes on a root disk: [`INIT_SOURCE`], a file `/from-host`,
/// and the empty `files`.
pub fn create_tree(dir: &Path, from_host: &[u8], files: &[&str]) -> PathBuf {
    let root = dir.join("root");
    for dir in ["dev", "sbin", "sys"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("from-host"), from_host).unwrap();
    for file in files {
        fs::write(root.join(file), []).unwrap();
    }
    let source = dir.join("init.c");
    fs::write(&source, INIT_SOURCE).unwrap();
    run(Command::new("cc")
        .args(["-static", "-O1", "-o"])
        .arg(root.join("sbin/init"))
        .arg(&source));
    root
}

/// Creates an ext4 image in `dir` of what [`create_tree`] creates.
pub fn create(dir: &Path, from_host: &[u8], files: &[&str]) -> PathBuf {
    let root = create_tree(dir, from_host, files);
    let image = dir.join("root.ext4");
    run(Command::new("mkfs.ext4")
        .args(["-q", "-d"])
        .arg(&root)
        .arg(&image)
        .arg("32M"));
    image
}
