//! Build script for kernel-boot.
//!
//! Assembles the ELF32 multiboot trampoline (trampoline.S → trampoline.elf)
//! which QEMU qboot loads to transition to 64-bit long mode before jumping
//! to the 64-bit kernel.
//!
//! This one has no kernel address compiled in and no kernel image in it: it
//! only keeps a plain `cargo build` of the x86 target bootable with a
//! separately loaded kernel.bin. `cargo xtask image mkboot` rebuilds the same
//! trampoline with kmain and the kernel embedded, and that is what the
//! recipes boot.
//!
//! If clang or lld are not available (e.g., in rust-analyzer), the build
//! script silently skips rebuilding the trampoline. A previously built
//! trampoline.elf is used if present.
//!
//! It also assembles the AP startup trampoline (`ap_trampoline.S`), links it at
//! physical 0x8000 through `ap_trampoline.ld` and objcopies it to
//! `OUT_DIR/ap_trampoline.bin` for the kernel to include. This lives here, not
//! in `arch-x86_64`, so the host test/clippy and the userland build (which pull
//! in `arch-x86_64` but not this crate) never run clang; a missing objcopy or a
//! failed step skips only the AP blob.

use std::path::{Path, PathBuf};
use std::process::Command;

use host_tools::{find_tool, host_triple, tool_dirs};

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace = manifest_dir.parent().unwrap().parent().unwrap();
    let target_dir = workspace.join("target");

    let trampoline_s = manifest_dir.join("src").join("trampoline.S");
    let trampoline_ld = manifest_dir.join("trampoline.ld");
    let trampoline_elf = target_dir.join("trampoline.elf");

    // Cargo hands build scripts the host triple, which is also what x.py names
    // its build directory after.
    let host = std::env::var("HOST").unwrap_or_else(|_| host_triple());
    let dirs = tool_dirs(workspace, &host);

    // Skip rebuild if tools aren't available (e.g. rust-analyzer).
    let clang = match find_tool(&dirs, &["clang"]) {
        Some(clang) => clang,
        None => {
            if trampoline_elf.exists() {
                return;
            }
            eprintln!("kernel-boot: clang not found, cannot build trampoline");
            return;
        }
    };

    let lld = match find_tool(&dirs, &["rust-lld", "lld"]) {
        Some(lld) => lld,
        None => {
            if trampoline_elf.exists() {
                return;
            }
            eprintln!("kernel-boot: lld not found, cannot link trampoline");
            return;
        }
    };

    // objcopy produces the raw AP trampoline binary. A missing objcopy skips
    // only the AP blob, not the boot trampoline.
    let objcopy = find_tool(&dirs, &["rust-objcopy", "llvm-objcopy", "objcopy"]);

    println!("cargo::rerun-if-changed={}", trampoline_s.display());
    println!("cargo::rerun-if-changed={}", trampoline_ld.display());

    let ap_trampoline_s = manifest_dir.join("src").join("ap_trampoline.S");
    let ap_trampoline_ld = manifest_dir.join("src").join("ap_trampoline.ld");
    println!("cargo::rerun-if-changed={}", ap_trampoline_s.display());
    println!("cargo::rerun-if-changed={}", ap_trampoline_ld.display());

    std::fs::create_dir_all(&target_dir).ok();

    // Assemble trampoline.S → trampoline.o
    let trampoline_obj = target_dir.join("trampoline.o");
    let status = Command::new(&clang)
        .args([
            "-c",
            "-target",
            "i386-pc-none-elf",
            "-m32",
            "-o",
            &trampoline_obj.to_string_lossy(),
            &trampoline_s.to_string_lossy(),
        ])
        .status();
    match status {
        Ok(s) if s.success() => {}
        _ => {
            eprintln!("kernel-boot: clang assembly failed");
            return;
        }
    }

    // Link trampoline.o → trampoline.elf
    let status = Command::new(&lld)
        .args([
            "-flavor",
            "gnu",
            "-m",
            "elf_i386",
            "-T",
            &trampoline_ld.to_string_lossy(),
            "-o",
            &trampoline_elf.to_string_lossy(),
            &trampoline_obj.to_string_lossy(),
        ])
        .status();
    match status {
        Ok(s) if s.success() => {}
        _ => {
            eprintln!("kernel-boot: lld linking failed");
        }
    }

    // Clean up object file
    std::fs::remove_file(&trampoline_obj).ok();

    // AP startup trampoline: assembled, linked at 0x8000 and objcopied to a raw
    // binary that the kernel includes. Skipped when objcopy is unavailable, the
    // same tolerance the boot trampoline has for rust-analyzer.
    match objcopy {
        Some(objcopy) => build_ap_trampoline(
            &clang,
            &lld,
            &objcopy,
            &ap_trampoline_s,
            &ap_trampoline_ld,
        ),
        None => eprintln!("kernel-boot: objcopy not found, cannot build the AP trampoline"),
    }
}

/// Assemble, link at 0x8000 and objcopy the AP trampoline into
/// `OUT_DIR/ap_trampoline.bin`.
fn build_ap_trampoline(
    clang: &Path,
    lld: &Path,
    objcopy: &Path,
    source: &Path,
    script: &Path,
) {
    let out_dir = match std::env::var("OUT_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => {
            eprintln!("kernel-boot: OUT_DIR is not set, cannot build the AP trampoline");
            return;
        }
    };
    let object = out_dir.join("ap_trampoline.o");
    let elf = out_dir.join("ap_trampoline.elf");
    let binary = out_dir.join("ap_trampoline.bin");

    let assembled = Command::new(clang)
        .args([
            "-c",
            "-target",
            "i386-pc-none-elf",
            "-m32",
            "-o",
            &object.to_string_lossy(),
            &source.to_string_lossy(),
        ])
        .status();
    match assembled {
        Ok(status) if status.success() => {}
        _ => {
            eprintln!("kernel-boot: clang failed to assemble ap_trampoline.S");
            return;
        }
    }

    let linked = Command::new(lld)
        .args([
            "-flavor",
            "gnu",
            "-m",
            "elf_i386",
            "-T",
            &script.to_string_lossy(),
            "-o",
            &elf.to_string_lossy(),
            &object.to_string_lossy(),
        ])
        .status();
    match linked {
        Ok(status) if status.success() => {}
        _ => {
            eprintln!("kernel-boot: lld failed to link ap_trampoline at 0x8000");
            return;
        }
    }

    let copied = Command::new(objcopy)
        .args([
            "-O",
            "binary",
            &elf.to_string_lossy(),
            &binary.to_string_lossy(),
        ])
        .status();
    match copied {
        Ok(status) if status.success() => {}
        _ => {
            eprintln!("kernel-boot: objcopy failed to write ap_trampoline.bin");
            return;
        }
    }

    for path in [&object, &elf] {
        if let Err(error) = std::fs::remove_file(path) {
            eprintln!("kernel-boot: could not remove {}: {error}", path.display());
        }
    }
}
