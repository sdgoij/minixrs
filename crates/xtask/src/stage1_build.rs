//! The stage1 release's LLVM/LLD build asset: its identity, whether it is
//! complete, and publishing or restoring it.
//!
//! `toolchain-release.yml` publishes the installed LLVM and LLD trees (and their
//! stamps) as one asset, and restores it before `just bootstrap`. `x.py` skips a
//! build on the stamp alone, so a partial tree would be restored and used rather
//! than rebuilt. This is the gate that decides whether the tree is published.
//!
//! The commands live here rather than inline in the workflow so `cargo test`
//! exercises them. `resolve`, `restore`, `publish` and `check --report` write
//! their `$GITHUB_OUTPUT` keys themselves, so the workflow holds only the
//! ordering and the gating.
//!
//! The check is structural on purpose: an earlier inline version ran
//! `lld --version`, but `lld` is the generic multi-driver, so it printed its
//! usage and exited 1 and a complete tree was reported incomplete. There is no
//! command to get wrong here; a build that reached this point produced the
//! binaries, and the stamps record that the build finished.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

use crate::fetch_stage1::{
    download, extract, remove_dir_if_present, sha256_file, short, verify,
};
use crate::toolchain;

const RELEASE_REPO: &str = "sdgoij/minixrs";

const LLVM_STAMP: &str = "llvm/.llvm-stamp";
const LLVM_LIB: &str = "llvm/lib";
const LLVM_INCLUDE: &str = "llvm/include";
const LLD_STAMP: &str = "lld/.lld-stamp";

/// The members the asset carries. The CMake build directories are excluded: they
/// are several GiB and are not read after the build.
const MEMBERS: [&str; 6] = [
    "llvm/bin",
    "llvm/lib",
    "llvm/include",
    LLVM_STAMP,
    "lld/bin",
    LLD_STAMP,
];

/// Bootstrap's inputs to the LLVM build, in the order the shell hashed them.
/// The generated `[llvm] targets` live in `rust_config.rs`, `llvm.rs` holds the
/// CMake flags, and the bootstrap config files hold the defaults those flags are
/// read from.
const CONFIG_INPUTS: [&str; 4] = [
    "crates/xtask/src/rust_config.rs",
    "rust/src/bootstrap/src/core/build_steps/llvm.rs",
    "rust/src/bootstrap/src/core/config/config.rs",
    "rust/src/bootstrap/src/core/config/toml/llvm.rs",
];

pub fn run(root: &Path, matches: &clap::ArgMatches) -> io::Result<bool> {
    match matches.subcommand() {
        Some(("check", matches)) => check_command(root, matches),
        Some(("resolve", _)) => resolve(root),
        Some(("restore", matches)) => restore_command(root, matches),
        Some(("publish", matches)) => publish_command(root, matches),
        _ => unreachable!("clap requires a stage1-build subcommand"),
    }
}

/// What a release is tagged and described by.
struct Identity<'a> {
    tag: &'a str,
    asset: &'a str,
    sha: &'a str,
    host: &'a str,
    config: &'a str,
    clang: &'a str,
}

fn value<'a>(matches: &'a clap::ArgMatches, name: &str) -> &'a str {
    matches
        .get_one::<String>(name)
        .map(String::as_str)
        .expect("clap requires this argument")
}

fn build_root(root: &Path, matches: &clap::ArgMatches) -> PathBuf {
    let value = value(matches, "root");
    if Path::new(value).is_absolute() {
        PathBuf::from(value)
    } else {
        root.join(value)
    }
}

/// Append `key=value` to `$GITHUB_OUTPUT`, when the runner set it. A local run
/// has no output file and prints its line instead.
fn write_output(key: &str, value: &str) -> io::Result<()> {
    let Some(path) = std::env::var_os("GITHUB_OUTPUT") else {
        return Ok(());
    };
    let mut file = fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{key}={value}")
}

/// The tag a build is published under.
///
/// The rust pin is not part of it, because `x.py`'s LLVM stamp hashes only
/// `src/llvm-project`: a rust-only pin bump can reuse an LLVM built earlier. The
/// stamp also ignores the bootstrap config (the `rust-fork-rebase` skill records
/// that trap), so the inputs that decide the build are hashed in explicitly. The
/// clang major version is there because `rustc_llvm` compiles its C++ shims with
/// the host compiler and against these libraries.
fn llvm_tag(sha: &str, config: &str, clang: &str, host: &str) -> String {
    format!("llvm-{sha}-{config}-clang{clang}-{host}")
}

fn asset_name(host: &str) -> String {
    format!("stage1-build-{host}.tar.xz")
}

fn check_command(root: &Path, matches: &clap::ArgMatches) -> io::Result<bool> {
    let build_root = build_root(root, matches);
    if matches.get_flag("report") {
        match check(&build_root) {
            Ok(()) => {
                write_output("complete", "true")?;
                println!("{} is a complete LLVM/LLD build tree", build_root.display());
            }
            Err(error) => {
                write_output("complete", "false")?;
                println!("{error}");
                println!("::warning::the LLVM/LLD build did not finish, so it is not published");
            }
        }
        return Ok(true);
    }

    check(&build_root)?;
    println!(
        "ok: {} is a complete LLVM/LLD build tree",
        build_root.display()
    );
    Ok(true)
}

fn resolve(root: &Path) -> io::Result<bool> {
    let host = toolchain::host_triple().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "cannot run `rustc -vV` to detect the host triple, which names the build directory",
        )
    })?;
    let sha = git_rev_parse(&root.join("rust"), "HEAD:src/llvm-project")?;
    let checkout = git_rev_parse(&root.join("rust/src/llvm-project"), "HEAD")?;
    if checkout != sha {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "src/llvm-project is at {checkout}, not the pinned {sha}; \
                 run `git -C rust submodule update --init src/llvm-project`"
            ),
        ));
    }
    let config = config_digest(root)?;
    let clang = clang_major()?;
    let tag = llvm_tag(&sha, &config, &clang, &host);
    let asset = asset_name(&host);
    let build_root = format!("rust/build/{host}");

    for (key, value) in [
        ("host", host.as_str()),
        ("sha", sha.as_str()),
        ("config", config.as_str()),
        ("clang", clang.as_str()),
        ("root", build_root.as_str()),
        ("tag", tag.as_str()),
        ("asset", asset.as_str()),
    ] {
        write_output(key, value)?;
    }
    println!(
        "LLVM {}, config {}, clang {}: {}",
        short(&sha),
        config,
        clang,
        tag
    );
    Ok(true)
}

fn restore_command(root: &Path, matches: &clap::ArgMatches) -> io::Result<bool> {
    let tag = value(matches, "tag");
    let asset = value(matches, "asset");
    let build_root = build_root(root, matches);
    let base = std::env::var("MINIXRS_STAGE1_BUILD_BASE")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| format!("https://github.com/{RELEASE_REPO}/releases/download/{tag}"));
    let base = base.trim_end_matches('/');
    let tmp = root.join("target").join("stage1-build-restore");

    if restore_build(base, asset, &build_root, &tmp)? {
        write_output("restored", "true")?;
        println!("restored {asset} from {tag}");
    } else {
        write_output("restored", "false")?;
        println!("no {tag} with {asset} yet; this run builds LLVM and LLD");
    }
    Ok(true)
}

/// Restore a published build into `build_root`, or report `false` when the
/// release has no such asset.
fn restore_build(base: &str, asset: &str, build_root: &Path, tmp: &Path) -> io::Result<bool> {
    remove_dir_if_present(tmp)?;
    fs::create_dir_all(tmp)?;
    let archive = tmp.join(asset);
    match download(
        &format!("{base}/{asset}"),
        &archive,
        &format!("no {asset} in the release at {base}"),
    ) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            remove_dir_if_present(tmp)?;
            return Ok(false);
        }
        Err(error) => return Err(error),
    }
    let sums = tmp.join("SHA256SUMS");
    download(
        &format!("{base}/SHA256SUMS"),
        &sums,
        &format!("the release at {base} has {asset} but no SHA256SUMS"),
    )?;
    verify(&archive, &sums)?;

    // Replace rather than merge: a tree from another LLVM pin may not contain
    // everything this one does, and leftovers from it would be used.
    remove_dir_if_present(&build_root.join("llvm"))?;
    remove_dir_if_present(&build_root.join("lld"))?;
    fs::create_dir_all(build_root)?;
    extract(&archive, build_root)?;
    check(build_root)?;
    remove_dir_if_present(tmp)?;
    Ok(true)
}

fn publish_command(root: &Path, matches: &clap::ArgMatches) -> io::Result<bool> {
    let identity = Identity {
        tag: value(matches, "tag"),
        asset: value(matches, "asset"),
        sha: value(matches, "sha"),
        host: value(matches, "host"),
        config: value(matches, "config"),
        clang: value(matches, "clang"),
    };
    let build_root = build_root(root, matches);
    let tmp = root.join("target").join("stage1-build-publish");
    publish_build(&build_root, &tmp, &identity)?;

    let server =
        std::env::var("GITHUB_SERVER_URL").unwrap_or_else(|_| "https://github.com".to_string());
    let repo = std::env::var("GITHUB_REPOSITORY").unwrap_or_else(|_| RELEASE_REPO.to_string());
    println!(
        "published {server}/{repo}/releases/tag/{}",
        identity.tag
    );
    Ok(true)
}

/// Package `build_root` and publish it under `identity`.
///
/// The workflow calls this only after `check --report` set `complete=true`, but
/// that verdict is advisory for the job's status; refusing an incomplete tree
/// here keeps a partial build from being published and then trusted.
fn publish_build(build_root: &Path, tmp: &Path, identity: &Identity) -> io::Result<()> {
    check(build_root)?;
    remove_dir_if_present(tmp)?;
    fs::create_dir_all(tmp)?;
    let archive = tmp.join(identity.asset);
    archive_build(build_root, &archive)?;
    let hash = sha256_file(&archive)?;
    let sums = tmp.join("SHA256SUMS");
    fs::write(&sums, sums_line(identity.asset, &hash))?;

    let notes = release_notes(identity);
    publish_release(identity, &notes, &archive, &sums)?;
    remove_dir_if_present(tmp)
}

/// Write `llvm/{bin,lib,include,.llvm-stamp}` and `lld/{bin,.lld-stamp}` from
/// `build_root` into `out` as a tar.xz, the same members the shell packaged.
fn archive_build(build_root: &Path, out: &Path) -> io::Result<()> {
    let file = fs::File::create(out)?;
    let encoder = xz2::write::XzEncoder::new(file, 6);
    let mut builder = tar::Builder::new(encoder);
    for member in MEMBERS {
        let path = build_root.join(member);
        if path.is_dir() {
            builder.append_dir_all(member, &path)?;
        } else {
            builder.append_path_with_name(&path, member)?;
        }
    }
    builder.into_inner()?.finish()?;
    Ok(())
}

fn sums_line(name: &str, hash: &str) -> String {
    format!("{hash}  {name}\n")
}

fn release_notes(identity: &Identity) -> String {
    let sha = identity.sha;
    let host = identity.host;
    format!(
        "Installed LLVM and LLD trees from `src/llvm-project` commit `{sha}`,\n\
         built from source on `{host}`.\n\
         \n\
         - llvm: `{sha}`\n\
         - config: `{config}` (`rust_config.rs`, `llvm.rs`)\n\
         - clang: `{clang}`\n\
         - payload: `llvm/{{bin,lib,include,.llvm-stamp}}` and `lld/{{bin,.lld-stamp}}` (no CMake build directories)\n\
         \n\
         Consumed by `toolchain-release.yml` so a rust-only pin bump rebuilds only the\n\
         Rust half of the stage1. Tagged by the LLVM pin, not the rust commit, so the\n\
         asset outlives the stage1 that built it.",
        config = identity.config,
        clang = identity.clang,
    )
}

fn publish_release(
    identity: &Identity,
    notes: &str,
    archive: &Path,
    sums: &Path,
) -> io::Result<()> {
    if release_exists(identity.tag)? {
        run_gh(
            Command::new("gh")
                .args(["release", "upload", identity.tag, "--clobber"])
                .arg(archive)
                .arg(sums),
        )?;
        run_gh(
            Command::new("gh")
                .args(["release", "edit", identity.tag, "--prerelease", "--notes"])
                .arg(notes),
        )?;
    } else {
        run_gh(
            Command::new("gh")
                .args(["release", "create", identity.tag, "--prerelease", "--title"])
                .arg(format!("llvm+lld {} ({})", short(identity.sha), identity.host))
                .arg("--notes")
                .arg(notes)
                .arg(archive)
                .arg(sums),
        )?;
    }
    Ok(())
}

/// Whether `tag` names an existing release. Any `gh` failure is treated as
/// "create it", which then fails loudly if the tag exists but is unreadable.
fn release_exists(tag: &str) -> io::Result<bool> {
    let output = Command::new("gh")
        .args(["release", "view", tag])
        .output()
        .map_err(|error| io::Error::new(error.kind(), format!("cannot run `gh`: {error}")))?;
    Ok(output.status.success())
}

fn run_gh(command: &mut Command) -> io::Result<()> {
    let output = command
        .output()
        .map_err(|error| io::Error::new(error.kind(), format!("cannot run `gh`: {error}")))?;
    if output.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "`gh` failed (exit {}): {}",
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

fn git_rev_parse(dir: &Path, rev: &str) -> io::Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", rev])
        .output()
        .map_err(|error| io::Error::new(error.kind(), format!("cannot run `git`: {error}")))?;
    if !output.status.success() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "cannot read {} (`git -C {} rev-parse {rev}`): {}",
                rev,
                dir.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The hash of the files that decide the LLVM build, truncated the way the
/// workflow spells it.
fn config_digest(root: &Path) -> io::Result<String> {
    let paths: Vec<PathBuf> = CONFIG_INPUTS.iter().map(|rel| root.join(rel)).collect();
    let hash = digest_files(&paths)?;
    Ok(short(&hash).to_string())
}

/// SHA-256 over the concatenation of `paths`, in order. This is what
/// `cat <files> | sha256sum` computed.
fn digest_files(paths: &[PathBuf]) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    for path in paths {
        let mut file = fs::File::open(path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot read {}: {error}", path.display()),
            )
        })?;
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// The clang major version, which `rustc_llvm`'s C++ shims depend on.
fn clang_major() -> io::Result<String> {
    let output = Command::new("clang")
        .arg("--version")
        .output()
        .map_err(|error| io::Error::new(error.kind(), format!("cannot run `clang`: {error}")))?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "`clang --version` failed (exit {}): {}",
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next().unwrap_or_default();
    let after = line
        .rfind("version ")
        .map(|index| &line[index + "version ".len()..])
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot read the clang version from {line:?}"),
            )
        })?;
    let major = after
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .split('.')
        .next()
        .unwrap_or_default();
    if major.is_empty() || !major.chars().all(|c| c.is_ascii_digit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cannot read the clang major version from {line:?}"),
        ));
    }
    Ok(major.to_string())
}

#[derive(Clone, Copy)]
enum Kind {
    File,
    Dir,
    Executable,
}

impl Kind {
    fn satisfied(self, path: &Path) -> bool {
        match self {
            Kind::File => path.is_file(),
            Kind::Dir => path.is_dir(),
            Kind::Executable => is_executable(path),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Kind::File => "file",
            Kind::Dir => "directory",
            Kind::Executable => "executable",
        }
    }
}

/// What a complete tree must contain, relative to `rust/build/<host>`.
fn required(build_root: &Path) -> Vec<(PathBuf, Kind)> {
    let llvm = build_root.join("llvm");
    let lld = build_root.join("lld");
    vec![
        (build_root.join(LLVM_STAMP), Kind::File),
        (build_root.join(LLVM_LIB), Kind::Dir),
        (build_root.join(LLVM_INCLUDE), Kind::Dir),
        (
            llvm.join("bin").join(toolchain::exe("llvm-config")),
            Kind::Executable,
        ),
        (build_root.join(LLD_STAMP), Kind::File),
        (lld.join("bin").join(toolchain::exe("lld")), Kind::Executable),
    ]
}

/// The required paths that are missing, each named with what was expected.
pub(crate) fn problems(build_root: &Path) -> Vec<String> {
    required(build_root)
        .into_iter()
        .filter(|(path, kind)| !kind.satisfied(path))
        .map(|(path, kind)| format!("missing {}: {}", kind.name(), path.display()))
        .collect()
}

pub(crate) fn check(build_root: &Path) -> io::Result<()> {
    let missing = problems(build_root);
    if missing.is_empty() {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "{} is not a complete LLVM/LLD build tree:\n  {}",
            build_root.display(),
            missing.join("\n  ")
        ),
    ))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_executable(path: &Path) {
        fs::write(path, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mut permissions = fs::metadata(path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
    }

    fn complete_tree(dir: &Path) {
        fs::create_dir_all(dir.join(LLVM_LIB)).unwrap();
        fs::create_dir_all(dir.join(LLVM_INCLUDE)).unwrap();
        fs::create_dir_all(dir.join("llvm/bin")).unwrap();
        fs::create_dir_all(dir.join("lld/bin")).unwrap();
        fs::write(dir.join(LLVM_STAMP), b"").unwrap();
        fs::write(dir.join(LLD_STAMP), b"").unwrap();
        fs::write(dir.join(LLVM_LIB).join("libLLVM.a"), b"stub").unwrap();
        write_executable(&dir.join("llvm/bin").join(toolchain::exe("llvm-config")));
        write_executable(&dir.join("lld/bin").join(toolchain::exe("lld")));
    }

    fn members_of(asset: &Path) -> Vec<String> {
        let file = fs::File::open(asset).unwrap();
        let mut archive = tar::Archive::new(xz2::read::XzDecoder::new(file));
        let mut names: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        names.sort();
        names
    }

    fn identity() -> Identity<'static> {
        Identity {
            tag: "llvm-abc-def-clang1-host",
            asset: "stage1-build-host.tar.xz",
            sha: "abc",
            host: "host",
            config: "def",
            clang: "1",
        }
    }

    #[test]
    fn the_tag_names_the_llvm_pin_the_config_the_clang_and_the_host() {
        assert_eq!(
            llvm_tag("abc", "def", "22", "x86_64-unknown-linux-gnu"),
            "llvm-abc-def-clang22-x86_64-unknown-linux-gnu"
        );
    }

    #[test]
    fn the_asset_is_named_for_the_host() {
        assert_eq!(
            asset_name("x86_64-unknown-linux-gnu"),
            "stage1-build-x86_64-unknown-linux-gnu.tar.xz"
        );
    }

    #[test]
    fn the_members_are_the_installed_trees_and_their_stamps() {
        assert_eq!(
            MEMBERS,
            [
                "llvm/bin",
                "llvm/lib",
                "llvm/include",
                "llvm/.llvm-stamp",
                "lld/bin",
                "lld/.lld-stamp",
            ]
        );
    }

    #[test]
    fn a_digest_covers_every_input_in_order() {
        let dir = temp_dir("minixrs-xtask-stage1-build-digest");
        let first = dir.join("first");
        let second = dir.join("second");
        fs::write(&first, b"one").unwrap();
        fs::write(&second, b"two").unwrap();

        let digest = digest_files(&[first.clone(), second.clone()]).unwrap();
        assert_eq!(digest.len(), 64);
        assert_ne!(
            digest_files(&[second.clone(), first.clone()]).unwrap(),
            digest
        );
        fs::write(&second, b"three").unwrap();
        assert_ne!(digest_files(&[first, second]).unwrap(), digest);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sum_line_is_what_verify_reads() {
        let line = sums_line("stage1-build-host.tar.xz", "abcd");
        assert_eq!(line, "abcd  stage1-build-host.tar.xz\n");
        assert_eq!(
            crate::fetch_stage1::wanted_hash(&line, "stage1-build-host.tar.xz").as_deref(),
            Some("abcd")
        );
    }

    #[test]
    fn the_notes_name_the_build_and_the_payload() {
        let identity = identity();
        let notes = release_notes(&identity);
        assert!(notes.contains("`abc`"), "{notes}");
        assert!(notes.contains("on `host`"), "{notes}");
        assert!(notes.contains("config: `def`"), "{notes}");
        assert!(notes.contains("clang: `1`"), "{notes}");
        assert!(notes.contains("`lld/{bin,.lld-stamp}`"), "{notes}");
        assert!(!notes.contains('\u{2014}'), "notes must not use an em dash");
    }

    #[test]
    fn an_archive_carries_only_the_published_trees() {
        let dir = temp_dir("minixrs-xtask-stage1-build-archive");
        let tree = dir.join("build");
        complete_tree(&tree);
        // A CMake build directory: present in the tree, never in the asset.
        fs::create_dir_all(tree.join("llvm/build")).unwrap();
        fs::write(tree.join("llvm/build/CMakeCache.txt"), b"x").unwrap();

        let asset = dir.join("stage1-build-host.tar.xz");
        archive_build(&tree, &asset).unwrap();

        let names = members_of(&asset);
        for member in MEMBERS {
            assert!(
                names
                    .iter()
                    .any(|name| name == member || name.starts_with(&format!("{member}/"))),
                "no {member} in {names:?}"
            );
        }
        for name in &names {
            assert!(
                MEMBERS
                    .iter()
                    .any(|member| name == member || name.starts_with(&format!("{member}/"))),
                "unexpected {name}"
            );
        }
        assert!(
            names.iter().any(|name| name == "llvm/lib/libLLVM.a"),
            "{names:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn publishing_refuses_an_incomplete_tree() {
        let dir = temp_dir("minixrs-xtask-stage1-build-publish-incomplete");
        let build_root = dir.join("build");
        fs::create_dir_all(&build_root).unwrap();
        let identity = identity();
        let error = publish_build(&build_root, &dir.join("tmp"), &identity).unwrap_err();
        assert!(error.to_string().contains("not a complete"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_published_asset_restores_into_a_complete_tree() {
        let dir = temp_dir("minixrs-xtask-stage1-build-roundtrip");
        let tree = dir.join("build");
        complete_tree(&tree);
        let name = asset_name("host");
        let asset = dir.join(&name);
        archive_build(&tree, &asset).unwrap();
        let hash = sha256_file(&asset).unwrap();
        fs::write(dir.join("SHA256SUMS"), sums_line(&name, &hash)).unwrap();

        let restored = dir.join("restored");
        let base = format!("file://{}", dir.display());
        assert!(restore_build(&base, &name, &restored, &dir.join("tmp")).unwrap());
        let missing = problems(&restored);
        assert!(missing.is_empty(), "{missing:?}");
        assert!(restored.join("llvm/lib/libLLVM.a").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_release_without_the_asset_restores_nothing() {
        let dir = temp_dir("minixrs-xtask-stage1-build-absent");
        let empty = dir.join("empty");
        fs::create_dir_all(&empty).unwrap();
        let base = format!("file://{}", empty.display());
        let restored = dir.join("restored");
        assert!(!restore_build(&base, "stage1-build-host.tar.xz", &restored, &dir.join("tmp"))
            .unwrap());
        assert_eq!(
            problems(&restored).len(),
            6,
            "nothing should have been unpacked"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outputs_are_appended_to_the_github_output_file() {
        let dir = temp_dir("minixrs-xtask-stage1-build-output");
        let path = dir.join("output");
        fs::write(&path, b"").unwrap();
        // SAFETY: the suite runs single-threaded (`RUST_TEST_THREADS = 1`), and
        // the variable is set, read and removed in one test.
        unsafe {
            std::env::set_var("GITHUB_OUTPUT", &path);
        }
        write_output("tag", "t").unwrap();
        write_output("restored", "true").unwrap();
        unsafe {
            std::env::remove_var("GITHUB_OUTPUT");
        }
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "tag=t\nrestored=true\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_complete_tree_has_no_problems() {
        let dir = temp_dir("minixrs-xtask-stage1-build-complete");
        complete_tree(&dir);
        assert!(problems(&dir).is_empty(), "{:?}", problems(&dir));
        assert!(check(&dir).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_missing_path_is_named() {
        let dir = temp_dir("minixrs-xtask-stage1-build-missing");
        for (relative, is_dir) in [
            (LLVM_STAMP, false),
            (LLVM_LIB, true),
            (LLVM_INCLUDE, true),
            (LLD_STAMP, false),
        ] {
            complete_tree(&dir);
            let path = dir.join(relative);
            if is_dir {
                fs::remove_dir_all(&path).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            let missing = problems(&dir);
            assert_eq!(missing.len(), 1, "{relative}: {missing:?}");
            assert!(missing[0].contains(relative), "{missing:?}");
            let _ = fs::remove_dir_all(&dir);
        }

        for relative in [
            Path::new("llvm")
                .join("bin")
                .join(toolchain::exe("llvm-config")),
            Path::new("lld").join("bin").join(toolchain::exe("lld")),
        ] {
            complete_tree(&dir);
            fs::remove_file(dir.join(&relative)).unwrap();
            let missing = problems(&dir);
            assert_eq!(missing.len(), 1, "{}: {missing:?}", relative.display());
            assert!(
                missing[0].contains(&relative.display().to_string()),
                "{missing:?}"
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_binary_without_an_execute_bit_is_not_complete() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("minixrs-xtask-stage1-build-no-exec-bit");
        complete_tree(&dir);
        let lld = dir.join("lld/bin").join(toolchain::exe("lld"));
        let mut permissions = fs::metadata(&lld).unwrap().permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&lld, permissions).unwrap();
        let missing = problems(&dir);
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(missing[0].contains("executable"), "{missing:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
