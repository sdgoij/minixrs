//! Boot-critical binary and device manifest.
//!
//! Single source of truth for which userland binaries go into both the
//! initramfs CPIO archive and the MinixFS root image, plus the device
//! nodes the initramfs must create.

/// Boot-critical binaries: destination path in the images → binary name
/// (the Cargo `[[bin]]` target name in the `userland`/`servers` crates).
pub const BOOT_BINS: &[(&str, &str)] = &[
    ("/sbin/init", "init"),
    ("/bin/sh", "sh"),
    ("/bin/cat", "cat"),
    ("/bin/echo", "echo"),
    ("/bin/ls", "ls"),
    ("/bin/mkdir", "mkdir"),
    ("/bin/rm", "rm"),
    ("/bin/cp", "cp"),
    ("/bin/ln", "ln"),
    ("/bin/chmod", "chmod"),
    ("/bin/id", "id"),
    ("/bin/su", "su"),
    ("/bin/sugid", "sugid"),
    ("/bin/sync", "sync"),
    ("/bin/ping", "ping"),
    ("/bin/udp", "udp"),
    ("/bin/tcp", "tcp"),
    ("/bin/tcpserver", "tcpserver"),
    ("/bin/udp_echo", "udp_echo"),
    // `/bin/keytest` is the PS/2 keyboard event consumer: polls /dev/kbd
    // and prints each decoded HID event (page, code, press).
    ("/bin/keytest", "keytest"),
    // `/bin/coreutils` is the uutils multicall binary, built from the
    // coreutils submodule. `just coreutils-<arch>` builds the `feat_minix`
    // feature set (text tools, checksums, filesystem basics, `rm` and `chmod`),
    // and the kernel embeds it on all three archs; `just test-coreutils-minix-<arch>`
    // is the gate.
    ("/bin/coreutils", "coreutils"),
    // `/bin/hello` is the std smoke-test binary: it is NOT a `userland`
    // cargo bin. Rebuild it with `cargo xtask build std-hello [target]`
    // (compiles `tools/std-hello.rs` with the rust fork's stage1 compiler
    // against the fork's std), then re-run `cargo xtask image mkboot` and
    // `cargo xtask image mkfs`
    // to embed it.
    ("/bin/hello", "hello"),
    // `/bin/helloc` is the C smoke-test binary: freestanding C linked
    // against `minix-libc`. Rebuild it with `cargo xtask build c-hello`
    // (clang + the fork's stage1 rustc), then re-assemble the images.
    // Built for x86_64 only today: only the x86 recipe builds them, and the
    // kernel build.rs skips them on other arches.
    ("/bin/helloc", "helloc"),
    // `/bin/ctest` is the second C smoke test: uses the full libc (errno,
    // malloc family, printf/stdio, strings). Same build path as helloc.
    ("/bin/ctest", "ctest"),
    // `/bin/cabi` is the C libc-ABI probe: it builds a `struct sockaddr_in` from
    // `tools/c-include`, binds it and reads it back through `getsockname`, checks that
    // `pipe2(O_NONBLOCK)` reaches the open file description the pipe read consults, and maps
    // anonymous memory. `just test-cabi <arch>` drives it. Same build path as helloc/ctest,
    // and like them it is carried by the x86_64 images only (kernel build.rs skips it
    // elsewhere); the probe's socket, pipe2 and mmap assertions are x86-gated too.
    ("/bin/cabi", "cabi"),
    // The dynamic-linking trio: the loader, the shared C library, and one C program
    // linked against it rather than against the `minix-libc` rlib. `just dynlib-<arch>`
    // builds them — the loader from `crates/ldso` with `tools/minix-ldso.ld`, the other
    // two with `cargo xtask build dynlibc` — and every image-assembling recipe depends on
    // it, so dynamic linking is something an image *has* rather than something only its
    // gate builds.
    //
    // The loader is here for `/bin/dynclib`'s sake: a binary carrying `PT_INTERP` cannot
    // be exec'd without it. None of the three is in the boot path — VFS's `PT_INTERP`
    // branch is reached only by a binary that carries one, and every program the boot
    // path runs is still static and non-PIE, which is D2 in `.notes/dynamic_linking.md`.
    ("/libexec/ld.so", "ldso"),
    ("/lib/libc.so", "libc.so"),
    ("/bin/dynclib", "dynclib"),
    // `/bin/threadtest` is the thread smoke test: spawns kernel threads
    // that share the process address space, do PM IPC, and are joined back.
    ("/bin/threadtest", "threadtest"),
    // `/bin/forkthread` is the fork-from-worker test: spawns a worker,
    // forks from it, and verifies the child is a copy of the worker
    // (deterministic fork via the plumbed tid, Phase F2).
    ("/bin/forkthread", "forkthread"),
    // `/bin/ptracetest` is the ptrace smoke test: TRACEME + SIGSTOP stop,
    // CONTINUE resume, and exit reap through PM_PTRACE (Phase J6).
    ("/bin/ptracetest", "ptracetest"),
    // `/bin/unametest` fetches the PM_SYSUNAME fields and verifies
    // sysname/nodename/machine (J6 follow-up).
    ("/bin/unametest", "unametest"),
    // `/bin/eptest` queries its own pid/uid/gid by endpoint through
    // PM_GETEPINFO and cross-checks getpid/getuid/getgid (J6 follow-up).
    ("/bin/eptest", "eptest"),
    // `/bin/utimetest` exercises the VFS_UTIMENS → MFS fs_utime chain
    // (explicit times, UTIME_OMIT, UTIME_NOW) on a scratch file.
    ("/bin/utimetest", "utimetest"),
    // `/bin/pipetest` is the PFS pipe smoke test: pipe() creates a
    // named-pipe inode on PFS, then fstat/ftruncate/fchmod on the fds route
    // to the PFS handlers and bytes round-trip through the block cache.
    ("/bin/pipetest", "pipetest"),
    // `/bin/dstest` verifies the DS wire protocol: publish EPERM without
    // a label, DS_GETSYSINFO size checks and the SI_DATA_STORE copy.
    ("/bin/dstest", "dstest"),
    // `/bin/allocprobe` is the allocator QEMU probe: alloc/free churn
    // through the rt mmap allocator while asserting the VM region count
    // returns to baseline (see `cargo xtask probe alloc`).
    ("/bin/allocprobe", "allocprobe"),
    // `/bin/mmapfd` is the file-backed mmap test: maps a file with
    // MAP_PRIVATE, verifies the mapping matches the file page-by-page
    // (exercising VM's FDIO demand path), and checks private writes do not
    // modify the file.
    ("/bin/mmapfd", "mmapfd"),
    // `/bin/fbmmap` is the char-device mmap test: maps /dev/fb with
    // MAP_SHARED and draws (K3). `paint`/`restore` subcommands keep
    // `cargo xtask probe fb` green after a probe run.
    ("/bin/fbmmap", "fbmmap"),
    // `/bin/fbterm` is the framebuffer console (K4): an 8×16 text console
    // over the mapped fb with PS/2 keyboard echo.
    ("/bin/fbterm", "fbterm"),
    // `/bin/wdemo` is the window-server demo client (K5): `info` draws a
    // static info window, `term` a terminal window that echoes routed keys.
    ("/bin/wdemo", "wdemo"),
    // `/bin/ttyprobe` is the PTY round-trip probe (M2): opens /dev/ptyp0 +
    // /dev/ttyp0 and pushes bytes both ways through the line discipline.
    ("/bin/ttyprobe", "ttyprobe"),
    // `/bin/ttytimeout` is the MIN/TIME probe: a raw console read with VMIN=0
    // and VTIME=2 must return zero bytes once the deadline passes, which is the
    // only end-to-end exercise of the tty's read timer.
    ("/bin/ttytimeout", "ttytimeout"),
    // `/bin/udstest` is the UNIX-domain socket smoke test (Phase 0): a
    // socketpair round-trip plus bind/listen/connect/accept through /dev/uds.
    ("/bin/udstest", "udstest"),
    // `/bin/memfdtest` is the anonymous-shared-memory smoke test (Phase 0): a
    // memfd mapped shared twice and across a fork, with read/write agreeing.
    ("/bin/memfdtest", "memfdtest"),
    // `/bin/seltest` is the readiness smoke test (Phase 0): select(2) and
    // poll(2) on pipes, each with a real timeout.
    ("/bin/seltest", "seltest"),
    // `/bin/eventfdtest` is the eventfd smoke test (Phase 0): counter semantics
    // and a cross-process wake of a blocked poll.
    ("/bin/eventfdtest", "eventfdtest"),
    // `/bin/timerfdtest` is the timerfd smoke test (Phase 0): one-shot,
    // periodic, absolute and disarmed timers, each observed through poll.
    ("/bin/timerfdtest", "timerfdtest"),
    // `/bin/epolltest` is the epoll smoke test (Phase 0): a persistent interest
    // set, level-triggered readiness, and a blocked epoll_wait woken by a child
    // process.
    ("/bin/epolltest", "epolltest"),
    // `/bin/ptytest` polls a pty master and must be woken by the slave's write:
    // the terminal path's readiness, which the tty server reports.
    ("/bin/ptytest", "ptytest"),
    // `/bin/waylandtest` is the Wayland Phase 1a smoke test: the protocol
    // handshake (registry + sync) over `/dev/uds`.
    ("/bin/waylandtest", "waylandtest"),
    // `/bin/diag` is the diagnostic multicall: every Wayland and DRM probe in
    // `crates/userland`, dispatched on its first argument (`diag wlpanel`,
    // `diag drmprime`). They are gates' clients, not applications, and as separate
    // ELFs each carried its own static copy of the same crate code: the thirteen
    // `wl_*` and six `drm_*` probes together were about 1 MiB of every image.
    ("/bin/diag", "diag"),
    // `/bin/rc` runs `/etc/rc` and then becomes the shell: what init execs.
    ("/bin/rc", "rc"),
    // `/bin/session` is the session manager: the list that runs once the shell's
    // prompt is out.
    ("/bin/session", "session"),
    // `/bin/wterm` is the terminal window client (M3): a pty with /bin/sh
    // on the slave, its output rendered (VT subset) into a wserver window.
    ("/bin/wterm", "wterm"),
    // `/sbin/wserver` is the window server (K5): boot proc 18, the in-house
    // compositor on /dev/fb.
    ("/sbin/wserver", "wserver"),
    // `/sbin/uds` is the UNIX-domain socket server (`.notes/wayland.md` Phase 0):
    // boot proc 19, the /dev/uds character driver.
    ("/sbin/uds", "uds"),
    ("/bin/kill", "kill"),
    ("/bin/sigtest", "sigtest"),
    ("/sbin/mknod", "mknod"),
    ("/sbin/reboot", "reboot"),
    ("/sbin/fsck", "fsck"),
    ("/sbin/pm", "pm"),
    ("/sbin/vfs", "vfs"),
    ("/sbin/vm", "vm"),
    ("/sbin/rs", "rs"),
    ("/sbin/ds", "ds"),
    ("/sbin/sched", "sched"),
    ("/sbin/tty", "tty"),
    ("/sbin/mfs", "mfs"),
    ("/sbin/pfs", "pfs"),
    ("/sbin/ramdisk", "ramdisk"),
    ("/sbin/virtio_blk", "virtio_blk"),
    ("/sbin/virtio_net", "virtio_net"),
    ("/sbin/net", "net"),
    ("/sbin/devman", "devman"),
    // The procfs server (`.notes/procfs.md`): boot proc 21, mounted at `/proc`.
    ("/sbin/procfs", "procfs"),
    // The memory driver (`memory` in C's driver set): boot proc 3, major 1, and what
    // makes `/dev/null` and `/dev/zero` real. Listed right after `procfs` so the two
    // VTreeFS/standalone servers stay together in the image order.
    ("/sbin/memory", "memory"),
    ("/sbin/fb", "fb"),
    ("/sbin/input", "input"),
    // `/sbin/wlserver` is the Wayland server (.notes/wayland.md Phase 1): boot proc 20,
    // the in-house compositor that speaks the wire protocol over `/run/wayland-0`
    // and presents `wl_shm` buffers to `/dev/fb`.
    ("/sbin/wlserver", "wlserver"),
    // `/bin/readlinktest` reads the target of the symlink the image ships, and the refusals a
    // read has to give. A symlink is the shape `/sys` is made of, and reading one is what moves a
    // filesystem server's bytes into a user process.
    ("/bin/readlinktest", "readlinktest"),
    // `/bin/symlinktest` creates a link MFS writes, reads the target back out of it, and asks for
    // the refusals a creation has to give. The image's `/link` is made by the image builder, so
    // this is the only program in the image that runs `fs_slink`.
    ("/bin/symlinktest", "symlinktest"),
    // `/bin/linktest` links a file it made and renames the link, then reports what the two calls
    // said *and* what they left behind — the measurement `KNOWN_ISSUES.md` item 37 is waiting on,
    // and the one program in the image that reaches `fs_link`/`fs_rename`.
    ("/bin/linktest", "linktest"),
    // `/bin/procfsprobe` reads `/proc/hz` and `/proc/uptime` through the mount VFS makes for the
    // procfs server, and asks for a path under `/proc` that is not there. `just test-procfs
    // <arch>` drives it; it is the only client that crosses into a user-mounted VTreeFS.
    ("/bin/procfsprobe", "procfsprobe"),
    // `/bin/filereadprobe` hashes the bytes one read of a chosen size returns: offset, length and
    // chunk size all come from argv, so a defect in the read path can be measured without a
    // tool's own buffering in the way (`KNOWN_ISSUES.md` item 60). Driven by
    // `just test-fileread <arch>`.
    ("/bin/filereadprobe", "filereadprobe"),
    // `/bin/forktest` fills two separately aligned 4 KiB writable pages, forks, and checks both
    // directions of the copy: the child's write must not reach the parent, and the parent's
    // post-fork write must not reach a child that only reads that page. The second direction is
    // what catches a fork sharing frames instead of copying them, and it is the check
    // `KNOWN_ISSUES.md`'s per-arch fork entries point at. `just test-fork <arch>` drives it,
    // once per arch, because each arch's `vm_paging_fork` builds the COW mapping itself.
    ("/bin/forktest", "forktest"),
    // `/bin/smptest` forks two CPU-bound children that increment one counter in a MAP_SHARED page
    // and checks it reached exactly twice the per-child count. `cargo xtask gate smp-exec` boots
    // it with `-smp 2`, so the scheduler can place one child on an AP and the AP's user-entry
    // path runs.
    ("/bin/smptest", "smptest"),
    // `/bin/winprobe` measures whether a user VA no region covers is reachable - the property
    // `KNOWN_ISSUES.md` item 16 records as unaudited, because aarch64's fresh exec root fills
    // the window with EL0-RW blocks aliasing the kernel's allocator. `just test-winprobe
    // <arch>` drives it and the summary line's `reachable=0` is the invariant.
    ("/bin/winprobe", "winprobe"),
    // `/bin/waittest` checks that a child's wait status comes back decoded: a child that exits 42
    // reports `si_code == CLD_EXITED` and `si_status == 42`, `P_ALL` says which child it took,
    // and the states PM cannot report (`WSTOPPED`, `WNOWAIT`, no option at all) are refused.
    // `just test-waitid <arch>` drives it.
    ("/bin/waittest", "waittest"),
    // `/bin/smpipc` runs sixteen cycles of four VFS-bound workers. `cargo xtask gate smp-ipc`
    // boots it with `-smp 2` so a worker on the AP sends to VFS while the BSP idles in VFS's
    // blocked receive, the window where a cross-CPU resume lost the sender endpoint
    // (KNOWN_ISSUES item 97b). Appended last so it takes the highest inode and every pinned
    // inode number above stays put.
    ("/bin/smpipc", "smpipc"),
];

/// What the initramfs carries: the processes the boot loader starts, by path.
///
/// The archive is not a filesystem. `kernel_boot` looks a path up in it to load that process
/// and nothing else ever reads it, so an entry here that no boot process names is weight in
/// every kernel image and in nothing else. That is why this is a short list and not
/// [`BOOT_BINS`]: the rest of the userland, the device nodes and `/etc` are on the root
/// filesystem, which VFS mounts before `init` runs.
///
/// It has to agree with `kernel_boot`'s `BOOT_PROCS_ALL` (`crates/kernel-boot/src/lib.rs`).
/// A path the loader wants and this list lacks aborts the boot, naming the path.
pub const INITRAMFS_BINS: &[&str] = &[
    "/sbin/ds",
    "/sbin/rs",
    "/sbin/pm",
    "/sbin/sched",
    "/sbin/vfs",
    "/sbin/vm",
    "/sbin/ramdisk",
    "/sbin/virtio_blk",
    "/sbin/virtio_net",
    "/sbin/net",
    "/sbin/mfs",
    "/sbin/pfs",
    "/sbin/devman",
    "/sbin/procfs",
    "/sbin/memory",
    "/sbin/tty",
    "/sbin/fb",
    "/sbin/input",
    "/sbin/wserver",
    "/sbin/uds",
    "/sbin/wlserver",
    "/sbin/init",
];

/// Programs and data a **wasm32** image carries: destination path → file name in the target's
/// release directory.
///
/// The other archs' image holds ELF executables, one per `BOOT_BINS` entry, and the port execs
/// one by installing its image. Here the image *is* the module store (§7.2's step 4): an exec
/// reads these bytes and the host instantiates them, so what goes in at `/bin/sh` is the wasm
/// module the module build produced — already Asyncify'd, because the harness's dispatch loop
/// reads Asyncify's state after every entry and a module that was not instrumented cannot be
/// driven at all.
///
/// The one module under several paths: `/bin/sh` is what `init` execs, `/bin/echo` is what the
/// shell runs as an external command (5b — `fork` and `exec` on one line), `/bin/cat` is how a file
/// written by the shell is read back (the userspace smoke scenario's last step,
/// `tools/smoke/scenario.tsv`), and `/bin/forktest` is 5a's probe. All of them are the same file,
/// because the path chooses the module and `argv[0]` chooses the program inside it — which is what
/// makes a multi-call program affordable in an image whose modules are megabytes wide, and which is
/// why the module's dispatch arms name the paths as well as the bare names.
///
/// `/bin/ping` is the same arrangement and the first entry here that is a *client of a device*
/// rather than a program working on its own stdio (M6): it opens `/dev/ip`, and what answers is the
/// net server and the host's link behind it.
pub const WASM_MODULES: &[(&str, &str)] = &[
    ("/bin/sh", "program.async.wasm"),
    ("/bin/echo", "program.async.wasm"),
    ("/bin/cat", "program.async.wasm"),
    ("/bin/forktest", "program.async.wasm"),
    ("/bin/ping", "program.async.wasm"),
    // Doom, the browser demo's game: a module of its own rather than an arm of the multicall
    // program — it is several times the program's size and nothing else needs it — plus the
    // shareware IWAD it opens in the directory its Unix build searches. `cargo xtask build
    // doom-wasm` stages both in the release directory.
    ("/bin/doom", "doom.async.wasm"),
    ("/usr/share/games/doom/doom1.wad", "doom1.wad"),
];

/// `/etc/rc`: what runs before the shell exists.
///
/// The only entry is the session manager, for two reasons measured on this port.
/// A program started from here writes into a console whose prompt has not been
/// printed yet, and one started while the shell prints it appends its first line
/// to the prompt (`# wlpanel: ready`), which is not a prompt. And two `exec`s in
/// flight at once wedge one of them, so the list deliberately asks for exactly one
/// program, which then does the rest after the prompt is out.
pub const RC: &[u8] = b"# /etc/rc: what runs before the shell exists.
#
# One command per line, split on spaces; `#` starts a comment. There is no shell
# syntax: /bin/rc names each program directly, because this file is read before
# a shell exists.
#
# The session manager waits for the shell's prompt and then starts /etc/session.
/bin/session
";

/// `/etc/session`: what the session manager starts once the prompt is out.
pub const SESSION: &[u8] = b"# /etc/session: what the session manager starts.
#
# One command per line, split on spaces; `#` starts a comment. The manager waits
# for the shell's prompt and ends that line before it starts anything, so these
# programs' first output lands on a line of its own.
#
# The panel is a strip anchored to the output's top-right, so the origin stays
# free for the windows drawn there.
/bin/diag wlpanel
";

/// Root-filesystem data files baked into the minixfs image: destination
/// path, content, mode, uid, gid (binaries come from [`BOOT_BINS`]).
///
/// The test user's password field is the `$5$` demo scheme
/// (`sha256(salt || password)` hex, see `minix-std/src/passwd.rs`):
/// `sha256("minix" || "test123")`.
pub const BOOT_FILES: &[(&str, &[u8], u16, u16, u16)] = &[
    ("/etc/rc", RC, 0o644, 0, 0),
    ("/etc/session", SESSION, 0o644, 0, 0),
    // The machine name. `gethostname`, `sethostname` and `uname` all read this
    // file (C's `_PATH_HOSTNAME_FILE`), so `hostname` and `uname -n` agree. It
    // ships with the same name PM reports as its nodename.
    ("/etc/hostname.file", b"minix", 0o644, 0, 0),
    (
        "/etc/passwd",
        b"root::0:0:root:/:/bin/sh\n\
test:$5$minix$ccc32ce88881621a7b1b6bc05c4880ad85c63114ccda648b1f23b5afe4a21ab5:1000:1000:test user:/:/bin/sh\n",
        0o644,
        0,
        0,
    ),
    // Root-owned 0600 file for the permission-enforcement probe: the
    // `test` user must be denied, root must be allowed.
    ("/etc/secret", b"top secret\n", 0o600, 0, 0),
    // The group half of the `grp.h` lookups (`getgrgid`/`getgrnam`), which
    // `chmod --reference` and the `id`/`chown` family use. Same ids as
    // `/etc/passwd` above, so a lookup by name and by id agree. `wheel` names
    // `test` as a member so `groups test` exercises `getgrouplist`'s member
    // scan as well as the primary group.
    (
        "/etc/group",
        b"root:x:0:\ntest:x:1000:\nwheel:x:10:test\n",
        0o644,
        0,
        0,
    ),
];

/// Device nodes to create in the initramfs: (path, mode, major, minor).
pub const DEVICES: &[(&str, u32, u32, u32)] = &[
    ("/dev/tty00", 0o020777, 3, 0), // char device, major=3 (pseudo-tty), minor=0
    ("/dev/tty01", 0o020777, 3, 1), // char device, major=3, minor=1
    ("/dev/null", 0o020666, 1, 3),  // char device, major=1 (mem), minor=3
    ("/dev/console", 0o020600, 5, 0), // char device, major=5 (console), minor=0
    ("/dev/ip", 0o020600, 14, 0),   // char device, major=14 (net), minor=0
    ("/dev/udp", 0o020600, 14, 1),  // char device, major=14 (net), minor=1 — UDP socket
    ("/dev/tcp", 0o020600, 14, 2),  // char device, major=14 (net), minor=2 — TCP socket
    ("/dev/fb", 0o020666, 19, 0),   // char device, major=19 (fb), minor=0
    ("/dev/kbd", 0o020600, 20, 0),  // char device, major=20 (input), minor=0
    // PTY devices (major 9, the tty server): slave /dev/ttyp0-3,
    // master /dev/ptyp0-3.
    ("/dev/ttyp0", 0o020666, 9, 128),
    ("/dev/ttyp1", 0o020666, 9, 129),
    ("/dev/ttyp2", 0o020666, 9, 130),
    ("/dev/ttyp3", 0o020666, 9, 131),
    ("/dev/ptyp0", 0o020666, 9, 192),
    ("/dev/ptyp1", 0o020666, 9, 193),
    ("/dev/ptyp2", 0o020666, 9, 194),
    ("/dev/ptyp3", 0o020666, 9, 195),
    // Last, so no existing device is renumbered by its arrival.
    ("/dev/uds", 0o020600, 18, 0), // char device, major=18 (uds), minor=0
    // The DRM render node (`.notes/wayland.md` §6.10, stage 3b) — the first device in a
    // *directory*, and last for the same reason. Render nodes take minor 128 and up by
    // DRM's convention, so a client looking for one finds this where it expects it.
    ("/dev/dri/renderD128", 0o020666, 145, 128), // char device, major=145 (drm), minor=128
    // Last for the same reason as /dev/uds: the layout tests pin the inode numbers of the
    // nodes above it.
    ("/dev/zero", 0o020666, 1, 5), // char device, major=1 (mem), minor=5
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_bins_have_valid_paths() {
        for &(dest, bin) in BOOT_BINS {
            assert!(dest.starts_with('/'), "{dest} must be absolute");
            assert!(!bin.is_empty(), "binary name for {dest} must not be empty");
        }
    }

    #[test]
    fn boot_bins_are_unique() {
        let mut paths: Vec<&str> = BOOT_BINS.iter().map(|(d, _)| *d).collect();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(paths.len(), BOOT_BINS.len(), "duplicate destination paths");
    }
}
