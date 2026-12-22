// SPDX-License-Identifier: GPL-2.0-or-later
//! `innkeep snapshot`: save a stopped VM's state and go back to it later.
//!
//! A snapshot freezes the VM's disks, UEFI variables and TPM state. The
//! disks aren't copied: each disk file moves into `snapshots/NAME/` and the
//! VM carries on in a new, empty qcow2 file on top of it, which stores only
//! what changes afterwards. Going back to a snapshot throws that top file
//! away and starts a fresh one on the snapshot. Deleting a snapshot copies
//! the data its dependents still need into them first.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Subcommand;
use innkeep_core::disk::{self, qcow2, DiskImage, Format};
use serde::{Deserialize, Serialize};

use crate::{diskcmd, vm};

const DIR: &str = "snapshots";
const META: &str = "snapshot.toml";
/// State besides the disks that a snapshot keeps.
const VARS: &str = "efi-vars.json";
const TPM: &str = "tpm";

#[derive(Subcommand)]
pub enum SnapshotCommand {
    /// Save the VM's current state as snapshot NAME.
    Take {
        name: String,
        /// A note to show in `innkeep snapshot VM list`.
        #[arg(long, default_value = "")]
        description: String,
    },
    /// List snapshots; `*` marks the one the VM is running from.
    List {
        /// Print JSON (for scripts and the manager app).
        #[arg(long)]
        json: bool,
    },
    /// Go back to snapshot NAME, discarding changes made since the VM was
    /// last at a snapshot.
    Revert {
        name: String,
        /// Confirm discarding the current changes.
        #[arg(long)]
        yes: bool,
    },
    /// Delete snapshot NAME. Later snapshots and the current state keep
    /// working (the data they need is copied into them first).
    Delete { name: String },
}

#[derive(Serialize, Deserialize, Default)]
struct Meta {
    /// Seconds since 1970.
    created: u64,
    #[serde(default)]
    parent: String,
    #[serde(default)]
    description: String,
}

fn load_meta(dir: &Path) -> Result<Meta, String> {
    let p = dir.join(META);
    let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    toml::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))
}

fn save_meta(dir: &Path, m: &Meta) -> Result<(), String> {
    let p = dir.join(META);
    let text = toml::to_string(m).map_err(|e| e.to_string())?;
    std::fs::write(&p, text).map_err(|e| format!("{}: {e}", p.display()))
}

fn io_err(p: &Path) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("{}: {e}", p.display())
}

/// The VM's disk files (inside its folder) and their file names.
fn disk_files(cfg: &vm::VmConfig, dir: &Path) -> Result<Vec<(PathBuf, String)>, String> {
    let mut out = Vec::new();
    for d in &cfg.disks {
        let p = Path::new(&d.path);
        if p.is_absolute() || p.components().count() != 1 {
            return Err(format!(
                "disk {} isn't a file in the VM's folder; snapshots only cover disks kept there",
                d.path
            ));
        }
        out.push((dir.join(p), d.path.clone()));
    }
    if out.is_empty() {
        return Err("this VM has no disks".into());
    }
    Ok(out)
}

/// The snapshot a disk file sits on: the `NAME` in a backing file
/// `snapshots/NAME/...` (or `../NAME/...` from inside the snapshots folder).
fn parent_of(file: &Path) -> Result<Option<String>, String> {
    if disk::detect(file).map_err(io_err(file))? != Format::Qcow2 {
        return Ok(None);
    }
    let info = qcow2::info(file).map_err(io_err(file))?;
    Ok(info.backing_file.and_then(|b| {
        let parts: Vec<&str> = b.split(['/', '\\']).collect();
        match parts.as_slice() {
            [DIR, name, _] | ["..", name, _] => Some(name.to_string()),
            _ => None,
        }
    }))
}

fn snapshot_names(vm_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(vm_dir.join(DIR))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().join(META).is_file())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(io_err(to))?;
    for e in std::fs::read_dir(from).map_err(io_err(from))? {
        let e = e.map_err(io_err(from))?;
        let dst = to.join(e.file_name());
        if e.file_type().map_err(io_err(from))?.is_dir() {
            copy_dir(&e.path(), &dst)?;
        } else {
            std::fs::copy(e.path(), &dst).map_err(io_err(&dst))?;
        }
    }
    Ok(())
}

/// Copies the VM's UEFI variables and TPM state from `from` to `to`;
/// state missing in `from` is removed from `to`.
fn copy_state(from: &Path, to: &Path) -> Result<(), String> {
    let (vf, vt) = (from.join(VARS), to.join(VARS));
    if vf.is_file() {
        std::fs::copy(&vf, &vt).map_err(io_err(&vt))?;
    } else if vt.exists() {
        std::fs::remove_file(&vt).map_err(io_err(&vt))?;
    }
    let (tf, tt) = (from.join(TPM), to.join(TPM));
    if tt.exists() {
        std::fs::remove_dir_all(&tt).map_err(io_err(&tt))?;
    }
    if tf.is_dir() {
        copy_dir(&tf, &tt)?;
    }
    Ok(())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn run(vm_name: &str, cmd: SnapshotCommand) -> Result<ExitCode, String> {
    vm::check_name(vm_name)?;
    let dir = vm::vm_dir(vm_name);
    if !dir.join(vm::CONFIG_FILE).is_file() {
        return Err(format!("no VM called `{vm_name}` (see `innkeep list`)"));
    }
    let cfg = vm::VmConfig::load(&dir)?;
    let disks = disk_files(&cfg, &dir)?;
    if let SnapshotCommand::List { json } = cmd {
        return list(&dir, &disks, json);
    }
    if let Some(pid) = vm::running_pid(&dir) {
        return Err(format!(
            "VM `{vm_name}` is running (process {pid}); shut it down first"
        ));
    }
    match cmd {
        SnapshotCommand::Take { name, description } => take(&dir, &disks, &name, description),
        SnapshotCommand::Revert { name, yes } => revert(&dir, &disks, &name, yes),
        SnapshotCommand::Delete { name } => delete(&dir, &disks, &name),
        SnapshotCommand::List { .. } => unreachable!(),
    }
}

fn list(dir: &Path, disks: &[(PathBuf, String)], json: bool) -> Result<ExitCode, String> {
    let names = snapshot_names(dir);
    if json {
        let current = parent_of(&disks[0].0)?;
        let mut out = Vec::new();
        for n in names {
            let m = load_meta(&dir.join(DIR).join(&n))?;
            out.push(serde_json::json!({
                "name": n,
                "created": m.created,
                "created_text": format_time(m.created),
                "parent": m.parent,
                "description": m.description,
                "current": current.as_deref() == Some(n.as_str()),
            }));
        }
        println!("{}", serde_json::Value::Array(out));
        return Ok(ExitCode::SUCCESS);
    }
    if names.is_empty() {
        println!("No snapshots. Take one with `innkeep snapshot VM take NAME`.");
        return Ok(ExitCode::SUCCESS);
    }
    let current = parent_of(&disks[0].0)?;
    for n in names {
        let m = load_meta(&dir.join(DIR).join(&n))?;
        let mark = if current.as_deref() == Some(&n) {
            "*"
        } else {
            " "
        };
        let parent = if m.parent.is_empty() {
            String::new()
        } else {
            format!("  (after {})", m.parent)
        };
        println!(
            "{mark} {n:20} {}{parent}{}",
            format_time(m.created),
            if m.description.is_empty() {
                String::new()
            } else {
                format!("  {}", m.description)
            }
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// UTC date and time from seconds since 1970 (no time zone database).
fn format_time(secs: u64) -> String {
    let days = secs / 86400;
    let (h, mi) = ((secs % 86400) / 3600, (secs % 3600) / 60);
    // Civil date from days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02} UTC")
}

fn take(
    dir: &Path,
    disks: &[(PathBuf, String)],
    name: &str,
    description: String,
) -> Result<ExitCode, String> {
    vm::check_name(name)?;
    let snap = dir.join(DIR).join(name);
    if snap.exists() {
        return Err(format!("there's already a snapshot called `{name}`"));
    }
    for (path, _) in disks {
        if !path.is_file() {
            return Err(format!("disk {} is missing", path.display()));
        }
    }
    let parent = parent_of(&disks[0].0)?.unwrap_or_default();
    std::fs::create_dir_all(&snap).map_err(io_err(&snap))?;
    for (path, file) in disks {
        let frozen = snap.join(file);
        std::fs::rename(path, &frozen).map_err(io_err(&frozen))?;
        // A frozen file on an earlier snapshot names it from the VM's
        // folder; from its new folder that's one level up.
        if let Some(p) = parent_of(&frozen)? {
            let backing = format!("../{p}/{file}");
            let format = disk::detect(&snap.join(&backing)).map_err(io_err(&frozen))?;
            qcow2::set_backing(&frozen, Some((&backing, format))).map_err(io_err(&frozen))?;
        }
        diskcmd::create_overlay(path, &frozen, &format!("{DIR}/{name}/{file}"))?;
    }
    copy_state(dir, &snap)?;
    save_meta(
        &snap,
        &Meta {
            created: now(),
            parent,
            description,
        },
    )?;
    println!("Took snapshot `{name}`.");
    Ok(ExitCode::SUCCESS)
}

fn revert(
    dir: &Path,
    disks: &[(PathBuf, String)],
    name: &str,
    yes: bool,
) -> Result<ExitCode, String> {
    let snap = dir.join(DIR).join(name);
    if !snap.join(META).is_file() {
        return Err(format!("no snapshot called `{name}`"));
    }
    if !yes {
        // Refuse only if there's something to lose.
        for (path, _) in disks {
            let changed = match disk::detect(path) {
                Ok(Format::Qcow2) if parent_of(path)?.is_some() => {
                    let q = qcow2::Qcow2::open(path, true, 0).map_err(io_err(path))?;
                    !q.allocated_clusters().map_err(io_err(path))?.is_empty()
                }
                Err(_) => false,
                _ => true,
            };
            if changed {
                return Err(format!(
                    "this discards changes made since the last snapshot; run again with --yes to go back to `{name}` anyway (or take a snapshot first)"
                ));
            }
        }
    }
    for (path, _) in disks {
        if path.exists() && parent_of(path)?.is_none() {
            return Err(format!(
                "{} isn't on a snapshot, so going back would lose it; take a snapshot first",
                path.display()
            ));
        }
    }
    for (path, file) in disks {
        if path.exists() {
            std::fs::remove_file(path).map_err(io_err(path))?;
        }
        diskcmd::create_overlay(path, &snap.join(file), &format!("{DIR}/{name}/{file}"))?;
    }
    copy_state(&snap, dir)?;
    println!("Back at snapshot `{name}`.");
    Ok(ExitCode::SUCCESS)
}

/// Copies into `child` every cluster `old` provides that `child` doesn't
/// hold itself, so `child` can skip `old` and use `old`'s backing file.
fn copy_up(old: &Path, child: &Path, old_has_backing: bool) -> Result<(), String> {
    let src = disk::open(old, true).map_err(io_err(old))?;
    let dst = qcow2::Qcow2::open(child, false, 0).map_err(io_err(child))?;
    let cs = dst.cluster_size();
    let offsets: Vec<u64> = if src.format() == Format::Qcow2 {
        qcow2::Qcow2::open(old, true, 0)
            .and_then(|q| q.allocated_clusters())
            .map_err(io_err(old))?
    } else {
        (0..src.size().div_ceil(cs)).map(|i| i * cs).collect()
    };
    let mut buf = vec![0u8; cs as usize];
    for off in offsets {
        if dst.is_allocated(off).map_err(io_err(child))? {
            continue;
        }
        let n = (cs.min(src.size() - off)) as usize;
        src.read_at(&mut buf[..n], off).map_err(io_err(old))?;
        // Zeros needn't be stored when nothing lies beneath.
        if !old_has_backing && buf[..n].iter().all(|&b| b == 0) {
            continue;
        }
        dst.write_at(&buf[..n], off).map_err(io_err(child))?;
    }
    dst.flush().map_err(io_err(child))
}

fn delete(dir: &Path, disks: &[(PathBuf, String)], name: &str) -> Result<ExitCode, String> {
    let snaps = dir.join(DIR);
    let snap = snaps.join(name);
    if !snap.join(META).is_file() {
        return Err(format!("no snapshot called `{name}`"));
    }
    let meta = load_meta(&snap)?;
    // Everything resting on this snapshot: later snapshots and the VM's
    // current disks.
    let mut children: Vec<(PathBuf, Option<String>)> = Vec::new(); // (folder, snapshot name)
    for n in snapshot_names(dir) {
        if n != name && load_meta(&snaps.join(&n))?.parent == name {
            children.push((snaps.join(&n), Some(n)));
        }
    }
    if parent_of(&disks[0].0)?.as_deref() == Some(name) {
        children.push((dir.to_path_buf(), None));
    }
    for (folder, child_name) in &children {
        for (_, file) in disks {
            let old = snap.join(file);
            let child = folder.join(file);
            let old_backing = parent_of(&old)?;
            copy_up(&old, &child, old_backing.is_some())?;
            match &old_backing {
                Some(p) => {
                    let name_from_child = if child_name.is_some() {
                        format!("../{p}/{file}")
                    } else {
                        format!("{DIR}/{p}/{file}")
                    };
                    let format = disk::detect(&snaps.join(p).join(file)).map_err(io_err(&old))?;
                    qcow2::set_backing(&child, Some((&name_from_child, format)))
                }
                None => qcow2::set_backing(&child, None),
            }
            .map_err(io_err(&child))?;
        }
        if child_name.is_some() {
            let mut m = load_meta(folder)?;
            m.parent = meta.parent.clone();
            save_meta(folder, &m)?;
        }
    }
    std::fs::remove_dir_all(&snap).map_err(io_err(&snap))?;
    println!("Deleted snapshot `{name}`.");
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(format_time(0), "1970-01-01 00:00 UTC");
        assert_eq!(
            format_time(1_766_361_600 + 3600 * 13 + 60 * 5),
            "2025-12-22 13:05 UTC"
        );
    }
}
