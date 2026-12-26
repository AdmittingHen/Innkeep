// SPDX-License-Identifier: GPL-2.0-or-later
//! `innkeep disk`: make, inspect and convert disk images.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Subcommand;
use innkeep_core::disk::{self, qcow2, Format};

#[derive(Subcommand)]
pub enum DiskCommand {
    /// Make a new disk image. qcow2 images start small and grow as the
    /// guest writes.
    Create {
        file: PathBuf,
        /// Size, e.g. 64G (defaults to the backing file's size).
        #[arg(long)]
        size: Option<String>,
        /// `qcow2` or `raw`.
        #[arg(long, default_value = "qcow2")]
        format: String,
        /// Start from this image: the new one only stores changes to it
        /// (qcow2 only). The backing file must then stay unchanged.
        #[arg(long)]
        backing: Option<PathBuf>,
    },
    /// Show an image's format, size, space used and backing files.
    Info { file: PathBuf },
    /// Make a disk bigger (the guest then needs to grow its partition).
    Resize {
        file: PathBuf,
        /// New size, e.g. 100G. Disks can only grow.
        size: String,
    },
    /// Copy an image into a new file, e.g. qcow2 to raw or the reverse.
    /// Reads any format Innkeep opens (with its backing files); unused
    /// areas stay unallocated.
    Convert {
        input: PathBuf,
        output: PathBuf,
        /// Output format: `qcow2` or `raw`. Without it, an output ending in
        /// .raw or .img is raw and anything else qcow2.
        #[arg(long)]
        format: Option<String>,
    },
}

fn parse_format(s: &str) -> Result<Format, String> {
    Format::parse(s).ok_or_else(|| format!("unknown format `{s}` (use qcow2 or raw)"))
}

fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// The name to store for `backing` in an image at `image`: just the file
/// name when both are in the same folder (so the pair can move together),
/// otherwise the absolute path.
pub fn backing_name(image: &Path, backing: &Path) -> Result<String, String> {
    let abs = backing
        .canonicalize()
        .map_err(|e| format!("{}: {e}", backing.display()))?;
    let dir = image
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()
        .map_err(|e| format!("{}: {e}", image.display()))?;
    let name = match abs.strip_prefix(&dir) {
        Ok(rel) => rel.to_path_buf(),
        Err(_) => abs,
    };
    name.to_str()
        .map(str::to_string)
        .ok_or_else(|| format!("{}: path isn't valid UTF-8", backing.display()))
}

/// Makes a qcow2 image on top of `backing` (stored as `name`).
pub fn create_overlay(path: &Path, backing: &Path, name: &str) -> Result<(), String> {
    let base = disk::open(backing, true).map_err(|e| format!("{}: {e}", backing.display()))?;
    qcow2::create(path, base.size(), Some((name, base.format())))
        .map_err(|e| format!("cannot create {}: {e}", path.display()))
}

pub fn run(cmd: DiskCommand) -> Result<ExitCode, String> {
    match cmd {
        DiskCommand::Create {
            file,
            size,
            format,
            backing,
        } => {
            let format = parse_format(&format)?;
            if file.exists() {
                return Err(format!("{} already exists", file.display()));
            }
            match (backing, format) {
                (Some(b), Format::Qcow2) => {
                    if size.is_some() {
                        return Err(
                            "--size can't be used with --backing (the size is the backing file's)"
                                .into(),
                        );
                    }
                    let name = backing_name(&file, &b)?;
                    create_overlay(&file, &b, &name)?;
                }
                (Some(_), Format::Raw) => {
                    return Err("only qcow2 images can have a backing file".into())
                }
                (None, f) => {
                    let size = crate::vm::parse_size(
                        size.as_deref().ok_or("give a size, e.g. --size 64G")?,
                    )?;
                    create_image(&file, size, f)?;
                }
            }
            println!("Created {}", file.display());
            Ok(ExitCode::SUCCESS)
        }
        DiskCommand::Info { file } => {
            let mut path = file;
            let mut first = true;
            loop {
                let d = disk::open(&path, true).map_err(|e| format!("{}: {e}", path.display()))?;
                let on_disk = std::fs::metadata(&path)
                    .map(|m| file_usage(&m))
                    .unwrap_or(0);
                if !first {
                    println!("backed by:");
                }
                println!("{}", path.display());
                println!("  format:       {}", d.format().name());
                println!("  virtual size: {} ({} bytes)", human(d.size()), d.size());
                println!("  file uses:    {}", human(on_disk));
                if d.format() != Format::Qcow2 {
                    break;
                }
                let q = qcow2::Qcow2::open(&path, true, 0).map_err(|e| e.to_string())?;
                let info = q.info();
                println!(
                    "  qcow2:        version {}, {} clusters",
                    info.version,
                    human(1 << info.cluster_bits)
                );
                println!(
                    "  data held:    {}",
                    human(q.allocated_bytes().map_err(|e| e.to_string())?)
                );
                if info.snapshots > 0 {
                    println!(
                        "  internal snapshots: {} (read-only in Innkeep)",
                        info.snapshots
                    );
                }
                let Some(name) = info.backing_file.clone() else {
                    break;
                };
                path = qcow2::backing_path(&path, &name);
                first = false;
            }
            Ok(ExitCode::SUCCESS)
        }
        DiskCommand::Resize { file, size } => {
            let size = crate::vm::parse_size(&size)?;
            disk::grow(&file, size).map_err(|e| format!("{}: {e}", file.display()))?;
            println!("{} is now {}", file.display(), human(size));
            Ok(ExitCode::SUCCESS)
        }
        DiskCommand::Convert {
            input,
            output,
            format,
        } => {
            let format = match format {
                Some(f) => parse_format(&f)?,
                None => match output.extension().and_then(|e| e.to_str()) {
                    Some(e) if e.eq_ignore_ascii_case("raw") || e.eq_ignore_ascii_case("img") => {
                        Format::Raw
                    }
                    _ => Format::Qcow2,
                },
            };
            if output.exists() {
                return Err(format!("{} already exists", output.display()));
            }
            let src = disk::open(&input, true).map_err(|e| format!("{}: {e}", input.display()))?;
            let mut last = 0;
            let mut progress = |done: u64, total: u64| {
                let pct = done * 100 / total.max(1);
                if pct != last {
                    last = pct;
                    eprint!("\r{pct:3}%");
                    let _ = std::io::stderr().flush();
                }
            };
            let r = disk::convert(src.as_ref(), &output, format, &mut progress);
            eprintln!();
            if let Err(e) = r {
                let _ = std::fs::remove_file(&output);
                return Err(format!("converting to {}: {e}", output.display()));
            }
            println!("Wrote {} ({})", output.display(), format.name());
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Makes an empty image of `size` bytes.
pub fn create_image(path: &Path, size: u64, format: Format) -> Result<(), String> {
    match format {
        Format::Qcow2 => qcow2::create(path, size, None),
        Format::Raw => std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .and_then(|f| f.set_len(size)),
    }
    .map_err(|e| format!("cannot create {}: {e}", path.display()))
}

#[cfg(unix)]
fn file_usage(m: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::blocks(m) * 512
}

#[cfg(not(unix))]
fn file_usage(m: &std::fs::Metadata) -> u64 {
    m.len()
}
