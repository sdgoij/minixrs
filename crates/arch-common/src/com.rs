//! Message constant definitions from `minix/com.h`
//!
//! This is the single most important header in the Minix kernel —
//! it defines all process endpoints, subsystem message bases, system
//! call numbers, and IPC message field names. ABI-critical: every
//! constant must match the C `#define` value exactly.
use crate::types::Endpoint;

pub const ASYNCM: Endpoint = -5;
pub const IDLE: Endpoint = -4;
pub const CLOCK: Endpoint = -3;
pub const SYSTEM: Endpoint = -2;
pub const KERNEL: Endpoint = -1;
pub const HARDWARE: Endpoint = KERNEL;

pub const MAX_NR_TASKS: u32 = 1023;
pub const NR_TASKS: u32 = 5;

/// The scheduling queue a boot process starts on, shared by the kernel's boot
/// code and PM.
///
/// C 3.3.0 starts a boot process at `SRV_Q` and hands init to SCHED at
/// `USER_Q`, and defines `SRV_Q == USER_Q`, so taking init over does not change
/// its queue. This port's `USER_Q` (the SCHED server's default user queue) is a
/// different number, so taking init over at that queue would promote it above
/// the servers. A promoted init or child preempts a server, and the preemption
/// path dequeues the server, draining the run queue. PM therefore starts init
/// at this same value: the arch's existing boot priority.
#[cfg(target_arch = "x86_64")]
pub const USER_PRIORITY: u32 = 7;
#[cfg(target_arch = "aarch64")]
pub const USER_PRIORITY: u32 = 5;
#[cfg(target_arch = "riscv64")]
pub const USER_PRIORITY: u32 = 5;
#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
)))]
pub const USER_PRIORITY: u32 = 7;

pub const PM_PROC_NR: Endpoint = 0;
pub const VFS_PROC_NR: Endpoint = 1;
pub const RS_PROC_NR: Endpoint = 2;
pub const MEM_PROC_NR: Endpoint = 3;
pub const SCHED_PROC_NR: Endpoint = 4;
pub const TTY_PROC_NR: Endpoint = 5;
pub const DS_PROC_NR: Endpoint = 6;
pub const MFS_PROC_NR: Endpoint = 7;
pub const VM_PROC_NR: Endpoint = 8;
pub const PFS_PROC_NR: Endpoint = 9;
pub const RAMDISK_PROC_NR: Endpoint = 11;
pub const VIRTIO_BLK_PROC_NR: Endpoint = 12;
pub const VIRTIO_NET_PROC_NR: Endpoint = 13;
pub const NET_PROC_NR: Endpoint = 14;
pub const DEVMAN_PROC_NR: Endpoint = 15;
pub const FB_PROC_NR: Endpoint = 16;
pub const INPUT_PROC_NR: Endpoint = 17;
pub const WS_PROC_NR: Endpoint = 18;
pub const UDS_PROC_NR: Endpoint = 19;
pub const WLS_PROC_NR: Endpoint = 20;
/// ProcFS server. A user slot, not a special proc: `LAST_SPECIAL_PROC_NR` is 10 (init), and the
/// drivers above are user processes too.
pub const PROC_FS_PROC_NR: Endpoint = 21;

/// Character-device major for the framebuffer driver (/dev/fb).
pub const FB_MAJOR: u32 = 19;
/// Character-device major for the PS/2 input driver (/dev/kbd).
pub const INPUT_MAJOR: u32 = 20;
/// Character-device major for the DRM render node (/dev/dri/renderD128).
///
/// A major of its own rather than a second minor under `FB_MAJOR`, because VFS routes a
/// `CDEV_*` request by major and the request carries only the minor: the node is a
/// different *interface*, and it is currently mapped to the fb server only because that
/// process is the one holding the `virtio-gpu` device. Moving it to a server of its own
/// is then a change to one `map_driver` call, which matters because it will have to move
/// when the blocking operations arrive — a GL submit must not block the display's loop.
///
/// 145 is not a free choice: libdrm validates a node by comparing its major against its
/// own `DRM_MAJOR`, and it has no minix branch, so it is built as its OpenBSD/DragonFly
/// branch (`.notes/wayland.md` §5 row 24). That branch's `DRM_MAJOR` is 145, and
/// `drmNodeIsDRM` refuses any other, so the render node must carry it to be found.
pub const DRM_MAJOR: u32 = 145;
/// Character-device major for the net server's /dev/ip (dmap key).
pub const NET_MAJOR: u32 = 14;
/// Character-device major for the UNIX-domain socket server's /dev/uds.
pub const UDS_MAJOR: u32 = 18;
/// The device number every memfd object is keyed on (`vfs::memfd`).
///
/// A memfd is anonymous memory with a file descriptor, not a file, so it has no
/// filesystem device. It still needs a *stable identity*: VM's page cache and
/// `VR_SHARED` file regions key shared frames by `(dev, ino)`, and per-object
/// uniqueness comes from the inode number (a never-reused id). This value is
/// only ever used as that key — no driver is registered for the major, and no
/// path lookup can reach it.
pub const MEMFD_MAJOR: u32 = 21;
pub const MEMFD_DEV: u32 = MEMFD_MAJOR << 16;
/// The device number every eventfd object is keyed on (`vfs::eventfd`).
///
/// An eventfd is an anonymous 64-bit counter with a descriptor, not a file, so it
/// has no filesystem device. Like `MEMFD_DEV` this is only ever a VFS-internal
/// identity tag — no driver is registered for the major and no path lookup can
/// reach it — but it must differ from `MEMFD_DEV` so VFS can tell the two kinds
/// of anonymous object apart.
pub const EVENTFD_MAJOR: u32 = 22;
pub const EVENTFD_DEV: u32 = EVENTFD_MAJOR << 16;
/// The device number every timerfd object is keyed on (`vfs::timerfd`).
///
/// Same shape as `EVENTFD_DEV` — a VFS-internal identity tag, no driver, no
/// path — but distinct so VFS can tell a timerfd from an eventfd.
pub const TIMERFD_MAJOR: u32 = 23;
pub const TIMERFD_DEV: u32 = TIMERFD_MAJOR << 16;
/// The device number every epoll instance is keyed on (`vfs::epoll`).
///
/// Same shape as `EVENTFD_DEV`/`TIMERFD_DEV` — a VFS-internal identity tag, no
/// driver, no path — but distinct, so VFS can tell an epoll instance apart from
/// the readiness objects whose interests it holds.
pub const EPOLL_MAJOR: u32 = 24;
pub const EPOLL_DEV: u32 = EPOLL_MAJOR << 16;
/// The device number every dma-buf descriptor is keyed on (`vfs::dmabuf`).
///
/// A dma-buf descriptor names a render node's memory object, so — unlike a memfd —
/// it has a *source device*: the object lives on the node the exporter held open. This
/// value is only the descriptor object's own identity tag (no driver is registered for
/// the major and no path lookup reaches it), which is what lets VFS, not a filesystem,
/// answer the descriptor.
pub const DMABUF_MAJOR: u32 = 25;
pub const DMABUF_DEV: u32 = DMABUF_MAJOR << 16;

pub const LAST_SPECIAL_PROC_NR: Endpoint = 10;
pub const INIT_PROC_NR: Endpoint = LAST_SPECIAL_PROC_NR;
pub const NR_BOOT_MODULES: Endpoint = INIT_PROC_NR + 1;

pub const ROOT_SYS_PROC_NR: Endpoint = RS_PROC_NR;
pub const ROOT_USR_PROC_NR: Endpoint = INIT_PROC_NR;

pub const NOTIFY_MESSAGE: u32 = 0x1000;

/// Check if an IPC status indicates a notification.
pub fn is_ipc_notify(ipc_status: i32) -> bool {
    crate::ipcconst::ipc_status_call(ipc_status) == crate::ipcconst::NOTIFY
}

/// Old-style notification check.
pub fn is_notify(a: i32) -> bool {
    ((a - NOTIFY_MESSAGE as i32) as u32) < 0x100
}

/// Check if IPC status is asynchronous (notify or senda).
pub fn is_ipc_asynch(ipc_status: i32) -> bool {
    is_ipc_notify(ipc_status)
        || crate::ipcconst::ipc_status_call(ipc_status) == crate::ipcconst::SENDA
}

pub const BUSC_RQ_BASE: u32 = 0x300;
pub const BUSC_RS_BASE: u32 = 0x380;

pub const BUSC_PCI_INIT: u32 = BUSC_RQ_BASE;
pub const BUSC_PCI_FIRST_DEV: u32 = BUSC_RQ_BASE + 1;
pub const BUSC_PCI_NEXT_DEV: u32 = BUSC_RQ_BASE + 2;
pub const BUSC_PCI_FIND_DEV: u32 = BUSC_RQ_BASE + 3;
pub const BUSC_PCI_IDS: u32 = BUSC_RQ_BASE + 4;
pub const BUSC_PCI_RESERVE: u32 = BUSC_RQ_BASE + 7;
pub const BUSC_PCI_ATTR_R8: u32 = BUSC_RQ_BASE + 8;
pub const BUSC_PCI_ATTR_R16: u32 = BUSC_RQ_BASE + 9;
pub const BUSC_PCI_ATTR_R32: u32 = BUSC_RQ_BASE + 10;
pub const BUSC_PCI_ATTR_W8: u32 = BUSC_RQ_BASE + 11;
pub const BUSC_PCI_ATTR_W16: u32 = BUSC_RQ_BASE + 12;
pub const BUSC_PCI_ATTR_W32: u32 = BUSC_RQ_BASE + 13;
pub const BUSC_PCI_RESCAN: u32 = BUSC_RQ_BASE + 14;
pub const BUSC_PCI_DEV_NAME_S: u32 = BUSC_RQ_BASE + 15;
pub const BUSC_PCI_SLOT_NAME_S: u32 = BUSC_RQ_BASE + 16;
pub const BUSC_PCI_SET_ACL: u32 = BUSC_RQ_BASE + 17;
pub const BUSC_PCI_DEL_ACL: u32 = BUSC_RQ_BASE + 18;
pub const BUSC_PCI_GET_BAR: u32 = BUSC_RQ_BASE + 19;
pub const IOMMU_MAP: u32 = BUSC_RQ_BASE + 32;

pub const BUSC_I2C_RESERVE: u32 = BUSC_RQ_BASE + 64;
pub const BUSC_I2C_EXEC: u32 = BUSC_RQ_BASE + 65;

pub const DL_RQ_BASE: u32 = 0x200;
pub const DL_RS_BASE: u32 = 0x280;

pub fn is_dl_rq(typ: u32) -> bool {
    (typ & !0x7f) == DL_RQ_BASE
}
pub fn is_dl_rs(typ: u32) -> bool {
    (typ & !0x7f) == DL_RS_BASE
}

pub const DL_CONF: u32 = DL_RQ_BASE;
pub const DL_GETSTAT_S: u32 = DL_RQ_BASE + 1;
pub const DL_WRITEV_S: u32 = DL_RQ_BASE + 2;
pub const DL_READV_S: u32 = DL_RQ_BASE + 3;

pub const DL_CONF_REPLY: u32 = DL_RS_BASE;
pub const DL_STAT_REPLY: u32 = DL_RS_BASE + 1;
pub const DL_TASK_REPLY: u32 = DL_RS_BASE + 2;

pub const DL_NOFLAGS: u32 = 0x00;
pub const DL_PACK_SEND: u32 = 0x01;
pub const DL_PACK_RECV: u32 = 0x02;

pub const DL_NOMODE: u32 = 0x0;
pub const DL_PROMISC_REQ: u32 = 0x1;
pub const DL_MULTI_REQ: u32 = 0x2;
pub const DL_BROAD_REQ: u32 = 0x4;

pub const KERNEL_CALL: u32 = 0x600;

/// System call number constants.
pub mod sys {
    use super::KERNEL_CALL;

    pub const FORK: u32 = KERNEL_CALL;
    pub const EXEC: u32 = KERNEL_CALL + 1;
    pub const CLEAR: u32 = KERNEL_CALL + 2;
    pub const SCHEDULE: u32 = KERNEL_CALL + 3;
    pub const PRIVCTL: u32 = KERNEL_CALL + 4;
    pub const TRACE: u32 = KERNEL_CALL + 5;
    pub const KILL: u32 = KERNEL_CALL + 6;
    pub const GETKSIG: u32 = KERNEL_CALL + 7;
    pub const ENDKSIG: u32 = KERNEL_CALL + 8;
    pub const SIGSEND: u32 = KERNEL_CALL + 9;
    pub const SIGRETURN: u32 = KERNEL_CALL + 10;
    pub const MEMSET: u32 = KERNEL_CALL + 13;
    pub const UMAP: u32 = KERNEL_CALL + 14;
    pub const VIRCOPY: u32 = KERNEL_CALL + 15;
    pub const PHYSCOPY: u32 = KERNEL_CALL + 16;
    pub const UMAP_REMOTE: u32 = KERNEL_CALL + 17;
    pub const VUMAP: u32 = KERNEL_CALL + 18;
    pub const IRQCTL: u32 = KERNEL_CALL + 19;
    pub const INT86: u32 = KERNEL_CALL + 20;
    pub const DEVIO: u32 = KERNEL_CALL + 21;
    pub const SDEVIO: u32 = KERNEL_CALL + 22;
    pub const VDEVIO: u32 = KERNEL_CALL + 23;
    pub const SETALARM: u32 = KERNEL_CALL + 24;
    pub const TIMES: u32 = KERNEL_CALL + 25;
    pub const GETINFO: u32 = KERNEL_CALL + 26;
    pub const ABORT: u32 = KERNEL_CALL + 27;
    pub const IOPENABLE: u32 = KERNEL_CALL + 28;
    pub const SAFECOPYFROM: u32 = KERNEL_CALL + 31;
    pub const SAFECOPYTO: u32 = KERNEL_CALL + 32;
    pub const VSAFECOPY: u32 = KERNEL_CALL + 33;
    pub const SETGRANT: u32 = KERNEL_CALL + 34;
    pub const READBIOS: u32 = KERNEL_CALL + 35;
    pub const SPROF: u32 = KERNEL_CALL + 36;
    pub const CPROF: u32 = KERNEL_CALL + 37;
    pub const PROFBUF: u32 = KERNEL_CALL + 38;
    pub const STIME: u32 = KERNEL_CALL + 39;
    pub const SETTIME: u32 = KERNEL_CALL + 40;
    pub const VMCTL: u32 = KERNEL_CALL + 43;
    pub const DIAGCTL: u32 = KERNEL_CALL + 44;
    pub const VTIMER: u32 = KERNEL_CALL + 45;
    pub const RUNCTL: u32 = KERNEL_CALL + 46;
    pub const GETMCONTEXT: u32 = KERNEL_CALL + 50;
    pub const SETMCONTEXT: u32 = KERNEL_CALL + 51;
    pub const UPDATE: u32 = KERNEL_CALL + 52;
    pub const EXIT: u32 = KERNEL_CALL + 53;
    pub const SCHEDCTL: u32 = KERNEL_CALL + 54;
    pub const STATECTL: u32 = KERNEL_CALL + 55;
    pub const SAFEMEMSET: u32 = KERNEL_CALL + 56;
    pub const PADCONF: u32 = KERNEL_CALL + 57;
    pub const EXEC_INITRAMFS: u32 = KERNEL_CALL + 61;
    /// Load an executable image into a target process from caller-supplied
    /// ELF bytes and an exec stack frame (the PM→VFS exec chain).
    pub const EXEC_LOAD: u32 = KERNEL_CALL + 63;
}

/// Virtual address where the boot filesystem image is mapped in the ramdisk
/// driver server's address space. The kernel boot code maps the minixfs image
/// here before the ramdisk server starts; filesystem servers reach the image
/// by BDEV requests to that server.
///
/// Must not conflict with code (0x1000000) or stack (0x0FE00000) on x86_64,
/// or with the 0x80000000+ region on RISC-V.
#[cfg(not(target_arch = "wasm32"))]
pub const RAMDISK_IMAGE_VA: u64 = 0x100000000;

/// The wasm window sits above every user-VA window rather than at the 64-bit
/// arches' high half, because those addresses do not exist here: a wasm instance's
/// linear memory holds the process and nothing else, so there is no high half to
/// put a device window in. It has to be clear of the process's own VA range *and*
/// of the module's static image, which the linker grows upward from 1 MiB
/// (`.notes/arch_wasm32.md` §5.4) — hence 48 MiB, the top of the process windows
/// (heap 32..44, mmap 44..46, stack 46..48), with room under it for the image to grow.
/// Only the RAM disk server reads here, which is what makes one flat 16 MiB image safe.
#[cfg(target_arch = "wasm32")]
pub const RAMDISK_IMAGE_VA: u64 = 0x0300_0000;

/// Size of the boot filesystem image the build produces by default:
/// `boot_image::minixfs::DEFAULT_BLOCKS` (4096) x `BLOCK_SIZE` (4096).
///
/// This is a *default*, not the truth — `MINIXFS_BLOCKS` overrides the block count
/// at build time, and this constant cannot see that. Prefer [`ramdisk_image_size`],
/// which asks the image. It said `2048 * 4096` until the wasm work, which is half
/// of the image actually built, and a device that is too small does not fail
/// loudly: `ramdisk_read` treats a read past the end as end-of-file, so the tail of
/// any file that lives past the mark reads as zeros.
pub const RAMDISK_IMAGE_SIZE: usize = 4096 * 4096;

/// Size in bytes of the MinixFS image at `base`.
///
/// Read from the image's own superblock rather than from a compiled-in constant:
/// `s_nzones` — a little-endian `u32` at superblock offset 4, the superblock itself
/// being at image offset 1024 — *is* the image's length in 4096-byte blocks, so the
/// device and the filesystem on it cannot disagree and no build-time override can
/// make them.
///
/// Returns 0 when the magic is not Minix V3, so a caller can tell "there is no
/// image here" from "an image of length zero" rather than silently getting a
/// device spanning nothing.
///
/// # Safety
///
/// `base` must point at a readable image of at least 1054 bytes.
pub unsafe fn ramdisk_image_size(base: u64) -> u64 {
    const SUPERBLOCK_OFF: usize = 1024;
    // `s_nzones` and `s_magic` from `boot_image::minixfs`'s superblock layout.
    const S_NZONES_OFF: usize = SUPERBLOCK_OFF + 4;
    const S_MAGIC_OFF: usize = SUPERBLOCK_OFF + 28;
    const SUPER_MAGIC_V3: u16 = 0x4d5a;
    const BLOCK_SIZE: u64 = 4096;

    unsafe {
        let p = base as *const u8;
        let magic = u16::from_le_bytes([*p.add(S_MAGIC_OFF), *p.add(S_MAGIC_OFF + 1)]);
        if magic != SUPER_MAGIC_V3 {
            return 0;
        }
        let nzones = u32::from_le_bytes([
            *p.add(S_NZONES_OFF),
            *p.add(S_NZONES_OFF + 1),
            *p.add(S_NZONES_OFF + 2),
            *p.add(S_NZONES_OFF + 3),
        ]);
        nzones as u64 * BLOCK_SIZE
    }
}

pub const NR_SYS_CALLS: u32 = 64;

/// Basic kernel calls allowed to every system process.
pub const SYS_BASIC_CALLS: [u32; 12] = [
    sys::EXIT,
    sys::SAFECOPYFROM,
    sys::SAFECOPYTO,
    sys::VSAFECOPY,
    sys::GETINFO,
    sys::TIMES,
    sys::SETALARM,
    sys::SETGRANT,
    sys::PROFBUF,
    sys::DIAGCTL,
    sys::STATECTL,
    sys::SAFEMEMSET,
];

pub const DIO_INPUT: u32 = 0x001;
pub const DIO_OUTPUT: u32 = 0x002;
pub const DIO_DIRMASK: u32 = 0x00f;
pub const DIO_BYTE: u32 = 0x010;
pub const DIO_WORD: u32 = 0x020;
pub const DIO_LONG: u32 = 0x030;
pub const DIO_TYPEMASK: u32 = 0x0f0;
pub const DIO_SAFE: u32 = 0x100;
pub const DIO_SAFEMASK: u32 = 0xf00;

pub const DIO_INPUT_BYTE: u32 = DIO_INPUT | DIO_BYTE;
pub const DIO_INPUT_WORD: u32 = DIO_INPUT | DIO_WORD;
pub const DIO_INPUT_LONG: u32 = DIO_INPUT | DIO_LONG;
pub const DIO_OUTPUT_BYTE: u32 = DIO_OUTPUT | DIO_BYTE;
pub const DIO_OUTPUT_WORD: u32 = DIO_OUTPUT | DIO_WORD;
pub const DIO_OUTPUT_LONG: u32 = DIO_OUTPUT | DIO_LONG;
pub const DIO_SAFE_INPUT_BYTE: u32 = DIO_INPUT | DIO_BYTE | DIO_SAFE;
pub const DIO_SAFE_INPUT_WORD: u32 = DIO_INPUT | DIO_WORD | DIO_SAFE;
pub const DIO_SAFE_INPUT_LONG: u32 = DIO_INPUT | DIO_LONG | DIO_SAFE;
pub const DIO_SAFE_OUTPUT_BYTE: u32 = DIO_OUTPUT | DIO_BYTE | DIO_SAFE;
pub const DIO_SAFE_OUTPUT_WORD: u32 = DIO_OUTPUT | DIO_WORD | DIO_SAFE;
pub const DIO_SAFE_OUTPUT_LONG: u32 = DIO_OUTPUT | DIO_LONG | DIO_SAFE;

pub const IRQ_SETPOLICY: u32 = 1;
pub const IRQ_RMPOLICY: u32 = 2;
pub const IRQ_ENABLE: u32 = 3;
pub const IRQ_DISABLE: u32 = 4;
pub const IRQ_REENABLE: u32 = 0x001;
pub const IRQ_BYTE: u32 = 0x100;
pub const IRQ_WORD: u32 = 0x200;
pub const IRQ_LONG: u32 = 0x400;

pub const GET_KINFO: u32 = 0;
pub const GET_IMAGE: u32 = 1;
pub const GET_PROCTAB: u32 = 2;
pub const GET_RANDOMNESS: u32 = 3;
pub const GET_MONPARAMS: u32 = 4;
pub const GET_KENV: u32 = 5;
pub const GET_IRQHOOKS: u32 = 6;
pub const GET_PRIVTAB: u32 = 8;
pub const GET_KADDRESSES: u32 = 9;
pub const GET_SCHEDINFO: u32 = 10;
pub const GET_PROC: u32 = 11;
pub const GET_MACHINE: u32 = 12;
pub const GET_LOCKTIMING: u32 = 13;
pub const GET_BIOSBUFFER: u32 = 14;
pub const GET_LOADINFO: u32 = 15;
pub const GET_IRQACTIDS: u32 = 16;
pub const GET_PRIV: u32 = 17;
pub const GET_HZ: u32 = 18;
pub const GET_WHOAMI: u32 = 19;
pub const GET_RANDOMNESS_BIN: u32 = 20;
pub const GET_IDLETSC: u32 = 21;
pub const GET_CPUINFO: u32 = 23;
pub const GET_REGS: u32 = 24;
pub const GET_PHYS_DELTA: u32 = 22;
pub const GET_RUSAGE: u32 = 25;

pub const SYS_PRIV_ALLOW: u32 = 1;
pub const SYS_PRIV_DISALLOW: u32 = 2;
pub const SYS_PRIV_SET_SYS: u32 = 3;
pub const SYS_PRIV_SET_USER: u32 = 4;
pub const SYS_PRIV_ADD_IO: u32 = 5;
pub const SYS_PRIV_ADD_MEM: u32 = 6;
pub const SYS_PRIV_ADD_IRQ: u32 = 7;
pub const SYS_PRIV_QUERY_MEM: u32 = 8;
pub const SYS_PRIV_UPDATE_SYS: u32 = 9;
pub const SYS_PRIV_YIELD: u32 = 10;

pub const PMEF_AUXVECTORS: u32 = 20;
pub const PFF_VMINHIBIT: u32 = 0x01;

pub const VMCTL_CLEAR_PAGEFAULT: u32 = 12;
pub const VMCTL_GET_PDBR: u32 = 13;
pub const VMCTL_MEMREQ_GET: u32 = 14;
pub const VMCTL_MEMREQ_REPLY: u32 = 15;
pub const VMCTL_NOPAGEZERO: u32 = 18;
pub const VMCTL_I386_KERNELLIMIT: u32 = 19;
pub const VMCTL_I386_INVLPG: u32 = 25;
pub const VMCTL_FLUSHTLB: u32 = 26;
pub const VMCTL_KERN_PHYSMAP: u32 = 27;
pub const VMCTL_KERN_MAP_REPLY: u32 = 28;
pub const VMCTL_SETADDRSPACE: u32 = 29;
pub const VMCTL_VMINHIBIT_SET: u32 = 30;
pub const VMCTL_VMINHIBIT_CLEAR: u32 = 31;
pub const VMCTL_CLEARMAPCACHE: u32 = 32;
pub const VMCTL_BOOTINHIBIT_CLEAR: u32 = 33;

pub const VMMF_UNCACHED: u32 = 1 << 0;
pub const VMMF_USER: u32 = 1 << 1;
pub const VMMF_WRITE: u32 = 1 << 2;
pub const VMMF_GLO: u32 = 1 << 3;

pub const DIAGCTL_CODE_DIAG: u32 = 1;
pub const DIAGCTL_CODE_STACKTRACE: u32 = 2;
pub const DIAGCTL_CODE_REGISTER: u32 = 3;
pub const DIAGCTL_CODE_UNREGISTER: u32 = 4;
pub const DIAG_BUFSIZE: u32 = 80 * 25;

pub const VT_VIRTUAL: u32 = 1;
pub const VT_PROF: u32 = 2;

pub const RC_STOP: u32 = 0;
pub const RC_RESUME: u32 = 1;
pub const RC_DELAY: u32 = 1;

pub const SYS_STATE_CLEAR_IPC_REFS: u32 = 1;

pub const SCHEDCTL_FLAG_KERNEL: u32 = 1;

pub const RS_RQ_BASE: u32 = 0x700;

pub const RS_UP: u32 = RS_RQ_BASE;
pub const RS_DOWN: u32 = RS_RQ_BASE + 1;
pub const RS_REFRESH: u32 = RS_RQ_BASE + 2;
pub const RS_RESTART: u32 = RS_RQ_BASE + 3;
pub const RS_SHUTDOWN: u32 = RS_RQ_BASE + 4;
pub const RS_UPDATE: u32 = RS_RQ_BASE + 5;
pub const RS_CLONE: u32 = RS_RQ_BASE + 6;
pub const RS_EDIT: u32 = RS_RQ_BASE + 7;
pub const RS_LOOKUP: u32 = RS_RQ_BASE + 8;
pub const RS_GETSYSINFO: u32 = RS_RQ_BASE + 9;
pub const RS_INIT: u32 = RS_RQ_BASE + 20;
pub const RS_LU_PREPARE: u32 = RS_RQ_BASE + 21;

pub const DS_RQ_BASE: u32 = 0x800;

pub const DS_PUBLISH: u32 = DS_RQ_BASE;
pub const DS_RETRIEVE: u32 = DS_RQ_BASE + 1;
pub const DS_SUBSCRIBE: u32 = DS_RQ_BASE + 2;
pub const DS_CHECK: u32 = DS_RQ_BASE + 3;
pub const DS_DELETE: u32 = DS_RQ_BASE + 4;
pub const DS_SNAPSHOT: u32 = DS_RQ_BASE + 5;
pub const DS_RETRIEVE_LABEL: u32 = DS_RQ_BASE + 6;
pub const DS_GETSYSINFO: u32 = DS_RQ_BASE + 7;

pub const VFS_PM_RQ_BASE: u32 = 0x900;
pub const VFS_PM_RS_BASE: u32 = 0x980;

pub fn is_vfs_pm_rq(typ: u32) -> bool {
    (typ & !0x7f) == VFS_PM_RQ_BASE
}
pub fn is_vfs_pm_rs(typ: u32) -> bool {
    (typ & !0x7f) == VFS_PM_RS_BASE
}

// Requests
pub const VFS_PM_INIT: u32 = VFS_PM_RQ_BASE;
pub const VFS_PM_SETUID: u32 = VFS_PM_RQ_BASE + 1;
pub const VFS_PM_SETGID: u32 = VFS_PM_RQ_BASE + 2;
pub const VFS_PM_SETSID: u32 = VFS_PM_RQ_BASE + 3;
pub const VFS_PM_EXIT: u32 = VFS_PM_RQ_BASE + 4;
pub const VFS_PM_DUMPCORE: u32 = VFS_PM_RQ_BASE + 5;
pub const VFS_PM_EXEC: u32 = VFS_PM_RQ_BASE + 6;
pub const VFS_PM_FORK: u32 = VFS_PM_RQ_BASE + 7;
pub const VFS_PM_SRV_FORK: u32 = VFS_PM_RQ_BASE + 8;
pub const VFS_PM_UNPAUSE: u32 = VFS_PM_RQ_BASE + 9;
pub const VFS_PM_REBOOT: u32 = VFS_PM_RQ_BASE + 10;
pub const VFS_PM_SETGROUPS: u32 = VFS_PM_RQ_BASE + 11;

// Replies
pub const VFS_PM_SETUID_REPLY: u32 = VFS_PM_RS_BASE + 1;
pub const VFS_PM_SETGID_REPLY: u32 = VFS_PM_RS_BASE + 2;
pub const VFS_PM_SETSID_REPLY: u32 = VFS_PM_RS_BASE + 3;
pub const VFS_PM_EXIT_REPLY: u32 = VFS_PM_RS_BASE + 4;
pub const VFS_PM_CORE_REPLY: u32 = VFS_PM_RS_BASE + 5;
pub const VFS_PM_EXEC_REPLY: u32 = VFS_PM_RS_BASE + 6;
pub const VFS_PM_FORK_REPLY: u32 = VFS_PM_RS_BASE + 7;
pub const VFS_PM_SRV_FORK_REPLY: u32 = VFS_PM_RS_BASE + 8;
pub const VFS_PM_UNPAUSE_REPLY: u32 = VFS_PM_RS_BASE + 9;
pub const VFS_PM_REBOOT_REPLY: u32 = VFS_PM_RS_BASE + 10;
pub const VFS_PM_SETGROUPS_REPLY: u32 = VFS_PM_RS_BASE + 11;

// Message field names (these map to m7 variants in the Message union)
pub mod vfs_pm {
    pub const ENDPT: i32 = 0; // m7_i1

    pub const SLOT: i32 = 1; // m7_i2
    pub const PID: i32 = 2; // m7_i3

    pub const EID: i32 = 1; // m7_i2 (alias in SETUID/SETGID context)
    pub const RID: i32 = 2; // m7_i3

    pub const PATH: i32 = 0; // m7_p1
    pub const PATH_LEN: i32 = 1; // m7_i2
    pub const FRAME: i32 = 1; // m7_p2
    pub const FRAME_LEN: i32 = 2; // m7_i3
    pub const PS_STR: i32 = 4; // m7_i5

    pub const STATUS: i32 = 1; // m7_i2
    pub const PC: i32 = 0; // m7_p1
    pub const NEWSP: i32 = 1; // m7_p2
    pub const NEWPS_STR: i32 = 4; // m7_i5

    pub const PENDPT: i32 = 1; // m7_i2
    pub const CPID: i32 = 2; // m7_i3
    pub const REUID: i32 = 3; // m7_i4
    pub const REGID: i32 = 4; // m7_i5

    pub const TERM_SIG: i32 = 1; // m7_i2
}

pub const COMMON_RQ_BASE: u32 = 0xE00;

pub const SIGS_SIGNAL_RECEIVED: u32 = COMMON_RQ_BASE;
pub const COMMON_REQ_GCOV_DATA: u32 = COMMON_RQ_BASE + 1;
pub const COMMON_REQ_FI_CTL: u32 = COMMON_RQ_BASE + 2;

pub const VM_RQ_BASE: u32 = 0xC00;

pub const VM_EXIT: u32 = VM_RQ_BASE;
pub const VM_FORK: u32 = VM_RQ_BASE + 1;
pub const VM_BRK: u32 = VM_RQ_BASE + 2;
pub const VM_EXEC_NEWMEM: u32 = VM_RQ_BASE + 3;
pub const VM_WILLEXIT: u32 = VM_RQ_BASE + 5;
pub const VM_MMAP: u32 = VM_RQ_BASE + 10;
pub const VM_ADDDMA: u32 = VM_RQ_BASE + 12;
pub const VM_DELDMA: u32 = VM_RQ_BASE + 13;
pub const VM_GETDMA: u32 = VM_RQ_BASE + 14;
pub const VM_MAP_PHYS: u32 = VM_RQ_BASE + 15;
pub const VM_UNMAP_PHYS: u32 = VM_RQ_BASE + 16;
pub const VM_MUNMAP: u32 = VM_RQ_BASE + 17;
pub const VM_MAPCACHEPAGE: u32 = VM_RQ_BASE + 26;
pub const VM_SETCACHEPAGE: u32 = VM_RQ_BASE + 27;
pub const VM_CLEARCACHE: u32 = VM_RQ_BASE + 28;
pub const VM_VFS_REPLY: u32 = VM_RQ_BASE + 30;
pub const VM_REMAP: u32 = VM_RQ_BASE + 33;
pub const VM_SHM_UNMAP: u32 = VM_RQ_BASE + 34;
pub const VM_GETPHYS: u32 = VM_RQ_BASE + 35;
pub const VM_GETREF: u32 = VM_RQ_BASE + 36;
pub const VM_RS_SET_PRIV: u32 = VM_RQ_BASE + 37;
pub const VM_QUERY_EXIT: u32 = VM_RQ_BASE + 38;
pub const VM_NOTIFY_SIG: u32 = VM_RQ_BASE + 39;
pub const VM_INFO: u32 = VM_RQ_BASE + 40;
pub const VM_RS_UPDATE: u32 = VM_RQ_BASE + 41;
pub const VM_RS_MEMCTL: u32 = VM_RQ_BASE + 42;
pub const VM_WATCH_EXIT: u32 = VM_RQ_BASE + 43;
pub const VM_REMAP_RO: u32 = VM_RQ_BASE + 44;
pub const VM_PROCCTL: u32 = VM_RQ_BASE + 45;
pub const VM_VFS_MMAP: u32 = VM_RQ_BASE + 46;
pub const VM_GETRUSAGE: u32 = VM_RQ_BASE + 47;
/// `mprotect` — change the protection of an existing mapping. Not a reference
/// call: MINIX lists `mprotect` in `lib/libc/sys/MISSING_SYSCALLS`.
pub const VM_MPROTECT: u32 = VM_RQ_BASE + 48;
pub const NR_VM_CALLS: u32 = 49;
pub const VM_PAGEFAULT: u32 = VM_RQ_BASE + 0xff;

// VM_INFO subcodes
pub const VMIW_STATS: u32 = 1;
pub const VMIW_USAGE: u32 = 2;
pub const VMIW_REGION: u32 = 3;

// VM_RS_MEMCTL subcodes
pub const VM_RS_MEM_PIN: u32 = 0;
pub const VM_RS_MEM_MAKE_VM: u32 = 1;

// VM_PROCCTL subcodes
pub const VMPPARAM_CLEAR: u32 = 1;
pub const VMPPARAM_HANDLEMEM: u32 = 2;

// VM->VFS request codes
pub const VMVFSREQ_FDLOOKUP: u32 = 101;
pub const VMVFSREQ_FDCLOSE: u32 = 102;
pub const VMVFSREQ_FDIO: u32 = 103;
/// Write a `MAP_SHARED` file page back to its file (a port extension: C has no
/// writeback at all). The source is a buffer in VM's own address space.
pub const VMVFSREQ_FDWRITE: u32 = 104;

// Basic VM calls allowed to every process
pub const VM_BASIC_CALLS: [u32; 7] = [
    VM_BRK,
    VM_MMAP,
    VM_MUNMAP,
    VM_MAP_PHYS,
    VM_UNMAP_PHYS,
    VM_INFO,
    VM_GETRUSAGE,
];

pub const IPC_BASE: u32 = 0xD00;

pub const IPC_SHMGET: u32 = IPC_BASE + 1;
pub const IPC_SHMAT: u32 = IPC_BASE + 2;
pub const IPC_SHMDT: u32 = IPC_BASE + 3;
pub const IPC_SHMCTL: u32 = IPC_BASE + 4;
pub const IPC_SEMGET: u32 = IPC_BASE + 5;
pub const IPC_SEMCTL: u32 = IPC_BASE + 6;
pub const IPC_SEMOP: u32 = IPC_BASE + 7;

pub const SCHEDULING_BASE: u32 = 0xF00;

pub const SCHEDULING_NO_QUANTUM: u32 = SCHEDULING_BASE + 1;
pub const SCHEDULING_START: u32 = SCHEDULING_BASE + 2;
pub const SCHEDULING_STOP: u32 = SCHEDULING_BASE + 3;
pub const SCHEDULING_SET_NICE: u32 = SCHEDULING_BASE + 4;
pub const SCHEDULING_INHERIT: u32 = SCHEDULING_BASE + 5;
/// Diagnostic placement query (this port only): a process asks SCHED which CPU
/// `pick_cpu` recorded for it. The reply carries the CPU in `m1i1`. It is not
/// part of the MINIX 3.3.0 ABI; it lets `diag placehint` show a child placed by
/// SCHED's hint, independent of the kernel's pull-steal.
pub const SCHEDULING_QUERY: u32 = SCHEDULING_BASE + 7;

pub const USB_BASE: u32 = 0x1100;

pub const USB_RQ_INIT: u32 = USB_BASE;
pub const USB_RQ_DEINIT: u32 = USB_BASE + 1;
pub const USB_RQ_SEND_URB: u32 = USB_BASE + 2;
pub const USB_RQ_CANCEL_URB: u32 = USB_BASE + 3;
pub const USB_RQ_SEND_INFO: u32 = USB_BASE + 4;
pub const USB_REPLY: u32 = USB_BASE + 5;

pub const USB_COMPLETE_URB: u32 = USB_BASE + 6;
pub const USB_ANNOUCE_DEV: u32 = USB_BASE + 7;
pub const USB_WITHDRAW_DEV: u32 = USB_BASE + 8;

pub const DEVMAN_BASE: u32 = 0x1200;

pub const DEVMAN_ADD_DEV: u32 = DEVMAN_BASE;
pub const DEVMAN_DEL_DEV: u32 = DEVMAN_BASE + 1;
pub const DEVMAN_ADD_BUS: u32 = DEVMAN_BASE + 2;
pub const DEVMAN_DEL_BUS: u32 = DEVMAN_BASE + 3;
pub const DEVMAN_ADD_DEVFILE: u32 = DEVMAN_BASE + 4;
pub const DEVMAN_DEL_DEVFILE: u32 = DEVMAN_BASE + 5;
pub const DEVMAN_REQUEST: u32 = DEVMAN_BASE + 6;
pub const DEVMAN_REPLY: u32 = DEVMAN_BASE + 7;
pub const DEVMAN_BIND: u32 = DEVMAN_BASE + 8;
pub const DEVMAN_UNBIND: u32 = DEVMAN_BASE + 9;

pub const TTY_RQ_BASE: u32 = 0x1300;

pub const TTY_FKEY_CONTROL: u32 = TTY_RQ_BASE + 1;
pub const FKEY_MAP: u32 = 10;
pub const FKEY_UNMAP: u32 = 11;
pub const FKEY_EVENTS: u32 = 12;

pub const TTY_INPUT_UP: u32 = TTY_RQ_BASE + 2;
pub const TTY_INPUT_EVENT: u32 = TTY_RQ_BASE + 3;

pub const INPUT_RQ_BASE: u32 = 0x1500;
pub const INPUT_RS_BASE: u32 = 0x1580;

pub const INPUT_CONF: u32 = INPUT_RQ_BASE;
pub const INPUT_SETLEDS: u32 = INPUT_RQ_BASE + 1;
pub const INPUT_EVENT: u32 = INPUT_RS_BASE;

pub const VFS_TRANSACTION_BASE: u32 = 0xB00;

pub const VFS_TRANSID: u32 = VFS_TRANSACTION_BASE + 1;

pub fn is_vfs_fs_transid(typ: u32) -> bool {
    (typ & !0xff) == VFS_TRANSACTION_BASE
}

pub const CDEV_RQ_BASE: u32 = 0x400;
pub const CDEV_RS_BASE: u32 = 0x480;

pub fn is_cdev_rq(typ: u32) -> bool {
    (typ & !0x7f) == CDEV_RQ_BASE
}
pub fn is_cdev_rs(typ: u32) -> bool {
    (typ & !0x7f) == CDEV_RS_BASE
}

pub const CDEV_OPEN: u32 = CDEV_RQ_BASE;
pub const CDEV_CLOSE: u32 = CDEV_RQ_BASE + 1;
pub const CDEV_READ: u32 = CDEV_RQ_BASE + 2;
pub const CDEV_WRITE: u32 = CDEV_RQ_BASE + 3;
pub const CDEV_IOCTL: u32 = CDEV_RQ_BASE + 4;
pub const CDEV_CANCEL: u32 = CDEV_RQ_BASE + 5;
pub const CDEV_SELECT: u32 = CDEV_RQ_BASE + 6;
pub const CDEV_MAP: u32 = CDEV_RQ_BASE + 7;

pub const CDEV_REPLY: u32 = CDEV_RS_BASE;
pub const CDEV_SEL1_REPLY: u32 = CDEV_RS_BASE + 1;
pub const CDEV_SEL2_REPLY: u32 = CDEV_RS_BASE + 2;

pub const CDEV_R_BIT: u32 = 0x01;
pub const CDEV_W_BIT: u32 = 0x02;
pub const CDEV_NOCTTY: u32 = 0x04;

/// Datagram I/O flag for CDEV_READ/CDEV_WRITE: the whole buffer is one
/// unit (a packet) and travels by vircopy (user VA in `m2_l1`, byte count
/// in `m2_l2`) instead of the inline chunk loop. Used by socket devices
/// (e.g. /dev/udp) whose messages must not be split across requests.
pub const CDEV_DGRAM: u32 = 0x08;

/// CDEV_OPEN reply bit: the device is a datagram (socket) channel, so VFS
/// must use the datagram read/write path for this filp. Set alongside
/// [`CDEV_CLONED`] by socket drivers.
pub const CDEV_DGRAM_OPEN: u32 = 0x10000000;

pub const CDEV_NOFLAGS: u32 = 0x00;
pub const CDEV_NONBLOCK: u32 = 0x01;

pub const CDEV_OP_RD: u32 = 0x01;
pub const CDEV_OP_WR: u32 = 0x02;
pub const CDEV_OP_ERR: u32 = 0x04;
pub const CDEV_NOTIFY: u32 = 0x08;

/// Direct request to the input server: register the sender as the
/// consumer to be notified (SENDNB of `NOTIFY_MESSAGE`) when keyboard
/// events are queued. Used by the window server (K5) so its receive loop
/// wakes on key events without polling.
pub const INPUT_REG_CONSUMER: u32 = 0x0B00;

pub const CDEV_CLONED: u32 = 0x20000000;
pub const CDEV_CTTY: u32 = 0x40000000;

pub const BDEV_RQ_BASE: u32 = 0x500;
pub const BDEV_RS_BASE: u32 = 0x580;

pub fn is_bdev_rq(typ: u32) -> bool {
    (typ & !0x7f) == BDEV_RQ_BASE
}
pub fn is_bdev_rs(typ: u32) -> bool {
    (typ & !0x7f) == BDEV_RS_BASE
}

pub const BDEV_OPEN: u32 = BDEV_RQ_BASE;
pub const BDEV_CLOSE: u32 = BDEV_RQ_BASE + 1;
pub const BDEV_READ: u32 = BDEV_RQ_BASE + 2;
pub const BDEV_WRITE: u32 = BDEV_RQ_BASE + 3;
pub const BDEV_GATHER: u32 = BDEV_RQ_BASE + 4;
pub const BDEV_SCATTER: u32 = BDEV_RQ_BASE + 5;
pub const BDEV_IOCTL: u32 = BDEV_RQ_BASE + 6;

pub const BDEV_REPLY: u32 = BDEV_RS_BASE;

pub const BDEV_R_BIT: u32 = 0x01;
pub const BDEV_W_BIT: u32 = 0x02;

pub const BDEV_NOFLAGS: u32 = 0x00;
pub const BDEV_FORCEWRITE: u32 = 0x01;
pub const BDEV_NOPAGE: u32 = 0x02;

pub const RTCDEV_RQ_BASE: u32 = 0x1400;
pub const RTCDEV_RS_BASE: u32 = 0x1480;

pub fn is_rtcdev_rq(typ: u32) -> bool {
    (typ & !0x7f) == RTCDEV_RQ_BASE
}
pub fn is_rtcdev_rs(typ: u32) -> bool {
    (typ & !0x7f) == RTCDEV_RS_BASE
}

pub const RTCDEV_GET_TIME: u32 = RTCDEV_RQ_BASE;
pub const RTCDEV_SET_TIME: u32 = RTCDEV_RQ_BASE + 1;
pub const RTCDEV_PWR_OFF: u32 = RTCDEV_RQ_BASE + 2;
pub const RTCDEV_GET_TIME_G: u32 = RTCDEV_RQ_BASE + 3;
pub const RTCDEV_SET_TIME_G: u32 = RTCDEV_RQ_BASE + 4;

pub const RTCDEV_REPLY: u32 = RTCDEV_RS_BASE;

pub const RTCDEV_NOFLAGS: u32 = 0x00;
pub const RTCDEV_Y2KBUG: u32 = 0x01;
pub const RTCDEV_CMOSREG: u32 = 0x02;

/// Status to suspend caller, reply later.
pub const SUSPEND: i32 = -998;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_endpoints() {
        assert_eq!(ASYNCM, -5);
        assert_eq!(IDLE, -4);
        assert_eq!(CLOCK, -3);
        assert_eq!(SYSTEM, -2);
        assert_eq!(KERNEL, -1);
        assert_eq!(HARDWARE, -1);
        assert_eq!(PM_PROC_NR, 0);
        assert_eq!(VFS_PROC_NR, 1);
        assert_eq!(VM_PROC_NR, 8);
        assert_eq!(INIT_PROC_NR, 10);
        assert_eq!(NR_BOOT_MODULES, 11);
    }

    #[test]
    fn test_notification() {
        assert_eq!(NOTIFY_MESSAGE, 0x1000);
    }

    #[test]
    fn test_bus_pci_constants() {
        assert_eq!(BUSC_RQ_BASE, 0x300);
        assert_eq!(BUSC_PCI_INIT, 0x300);
        assert_eq!(BUSC_PCI_FIRST_DEV, 0x301);
        assert_eq!(BUSC_PCI_GET_BAR, 0x313);
        assert_eq!(IOMMU_MAP, 0x320);
        assert_eq!(BUSC_I2C_RESERVE, 0x340);
    }

    #[test]
    fn test_dl_constants() {
        assert_eq!(DL_RQ_BASE, 0x200);
        assert_eq!(DL_CONF, 0x200);
        assert_eq!(DL_READV_S, 0x203);
        assert_eq!(DL_CONF_REPLY, 0x280);
    }

    #[test]
    fn test_syscall_numbers() {
        assert_eq!(KERNEL_CALL, 0x600);
        assert_eq!(sys::FORK, 0x600);
        assert_eq!(sys::EXEC, 0x601);
        assert_eq!(sys::KILL, 0x606);
        assert_eq!(sys::GETINFO, 0x61A);
        assert_eq!(sys::EXIT, 0x635);
        assert_eq!(sys::SAFEMEMSET, 0x638);
        assert_eq!(NR_SYS_CALLS, 64);
    }

    #[test]
    fn test_dio_constants() {
        assert_eq!(DIO_INPUT, 0x001);
        assert_eq!(DIO_OUTPUT, 0x002);
        assert_eq!(DIO_BYTE, 0x010);
        assert_eq!(DIO_WORD, 0x020);
        assert_eq!(DIO_LONG, 0x030);
        assert_eq!(DIO_SAFE, 0x100);
        assert_eq!(DIO_INPUT_BYTE, 0x011);
        assert_eq!(DIO_SAFE_OUTPUT_LONG, 0x132);
    }

    #[test]
    fn test_getinfo_subcodes() {
        assert_eq!(GET_KINFO, 0);
        assert_eq!(GET_IMAGE, 1);
        assert_eq!(GET_MACHINE, 12);
        assert_eq!(GET_RUSAGE, 25);
    }

    #[test]
    fn test_privctl() {
        assert_eq!(SYS_PRIV_ALLOW, 1);
        assert_eq!(SYS_PRIV_SET_SYS, 3);
        assert_eq!(SYS_PRIV_YIELD, 10);
    }

    #[test]
    fn test_vmctl() {
        assert_eq!(VMCTL_CLEAR_PAGEFAULT, 12);
        assert_eq!(VMCTL_GET_PDBR, 13);
        assert_eq!(VMCTL_BOOTINHIBIT_CLEAR, 33);
        assert_eq!(VMMF_UNCACHED, 1);
        assert_eq!(VMMF_GLO, 8);
    }

    #[test]
    fn test_rs_messages() {
        assert_eq!(RS_RQ_BASE, 0x700);
        assert_eq!(RS_UP, 0x700);
        assert_eq!(RS_INIT, 0x714);
        assert_eq!(RS_LU_PREPARE, 0x715);
    }

    #[test]
    fn test_ds_messages() {
        assert_eq!(DS_RQ_BASE, 0x800);
        assert_eq!(DS_PUBLISH, 0x800);
        assert_eq!(DS_GETSYSINFO, 0x807);
    }

    #[test]
    fn test_vfs_pm_messages() {
        assert_eq!(VFS_PM_RQ_BASE, 0x900);
        assert_eq!(VFS_PM_EXEC, 0x906);
        assert_eq!(VFS_PM_EXEC_REPLY, 0x986);
    }

    #[test]
    fn test_vm_messages() {
        assert_eq!(VM_RQ_BASE, 0xC00);
        assert_eq!(VM_EXIT, 0xC00);
        assert_eq!(VM_FORK, 0xC01);
        assert_eq!(VM_MMAP, 0xC0A);
        assert_eq!(VM_MPROTECT, 0xC30);
        assert_eq!(VM_PAGEFAULT, 0xCFF);
        assert_eq!(NR_VM_CALLS, 49);

        assert_eq!(VMIW_STATS, 1);
        assert_eq!(VMIW_REGION, 3);
        assert_eq!(VMVFSREQ_FDLOOKUP, 101);
        assert_eq!(VMVFSREQ_FDIO, 103);
        assert_eq!(VMVFSREQ_FDWRITE, 104);
    }

    #[test]
    fn test_ipc_messages() {
        assert_eq!(IPC_BASE, 0xD00);
        assert_eq!(IPC_SHMGET, 0xD01);
        assert_eq!(IPC_SEMOP, 0xD07);
    }

    #[test]
    fn test_scheduling_messages() {
        assert_eq!(SCHEDULING_BASE, 0xF00);
        assert_eq!(SCHEDULING_NO_QUANTUM, 0xF01);
        assert_eq!(SCHEDULING_INHERIT, 0xF05);
        assert_eq!(SCHEDULING_QUERY, 0xF07);
    }

    #[test]
    fn test_usb_messages() {
        assert_eq!(USB_BASE, 0x1100);
        assert_eq!(USB_RQ_INIT, 0x1100);
        assert_eq!(USB_WITHDRAW_DEV, 0x1108);
    }

    #[test]
    fn test_devman_messages() {
        assert_eq!(DEVMAN_BASE, 0x1200);
        assert_eq!(DEVMAN_UNBIND, 0x1209);
    }

    #[test]
    fn test_tty_messages() {
        assert_eq!(TTY_RQ_BASE, 0x1300);
        assert_eq!(TTY_FKEY_CONTROL, 0x1301);
        assert_eq!(TTY_INPUT_EVENT, 0x1303);
    }

    #[test]
    fn test_input_messages() {
        assert_eq!(INPUT_RQ_BASE, 0x1500);
        assert_eq!(INPUT_CONF, 0x1500);
        assert_eq!(INPUT_EVENT, 0x1580);
    }

    #[test]
    fn test_cdev_messages() {
        assert_eq!(CDEV_RQ_BASE, 0x400);
        assert_eq!(CDEV_OPEN, 0x400);
        assert_eq!(CDEV_SELECT, 0x406);
        assert_eq!(CDEV_MAP, 0x407);
        assert_eq!(CDEV_SEL2_REPLY, 0x482);
        assert_eq!(INPUT_REG_CONSUMER, 0x0B00);
    }

    #[test]
    fn test_bdev_messages() {
        assert_eq!(BDEV_RQ_BASE, 0x500);
        assert_eq!(BDEV_OPEN, 0x500);
        assert_eq!(BDEV_IOCTL, 0x506);
    }

    #[test]
    fn test_rtcdev_messages() {
        assert_eq!(RTCDEV_RQ_BASE, 0x1400);
        assert_eq!(RTCDEV_GET_TIME, 0x1400);
        assert_eq!(RTCDEV_SET_TIME_G, 0x1404);
    }

    #[test]
    fn test_suspend() {
        assert_eq!(SUSPEND, -998);
    }

    #[test]
    fn test_is_vfs_fs_transid() {
        assert!(is_vfs_fs_transid(VFS_TRANSACTION_BASE));
        assert!(is_vfs_fs_transid(VFS_TRANSACTION_BASE + 0xFF));
        assert!(!is_vfs_fs_transid(VFS_TRANSACTION_BASE - 1));
        assert!(!is_vfs_fs_transid(VFS_TRANSACTION_BASE + 0x100));
    }

    #[test]
    fn test_is_cdev_rq() {
        assert!(is_cdev_rq(CDEV_RQ_BASE));
        assert!(is_cdev_rq(CDEV_RQ_BASE + 0x7F));
        assert!(!is_cdev_rq(CDEV_RQ_BASE - 1));
        assert!(!is_cdev_rq(CDEV_RS_BASE)); // RS is different base
    }

    #[test]
    fn test_is_cdev_rs() {
        assert!(is_cdev_rs(CDEV_RS_BASE));
        assert!(!is_cdev_rs(CDEV_RQ_BASE));
    }

    #[test]
    fn test_is_bdev_rq() {
        assert!(is_bdev_rq(BDEV_RQ_BASE));
        assert!(!is_bdev_rq(BDEV_RS_BASE));
    }

    #[test]
    fn test_is_bdev_rs() {
        assert!(is_bdev_rs(BDEV_RS_BASE));
        assert!(!is_bdev_rs(BDEV_RQ_BASE));
    }

    #[test]
    fn test_is_rtcdev_rq() {
        assert!(is_rtcdev_rq(RTCDEV_RQ_BASE));
        assert!(!is_rtcdev_rq(RTCDEV_RS_BASE));
    }

    #[test]
    fn test_is_rtcdev_rs() {
        assert!(is_rtcdev_rs(RTCDEV_RS_BASE));
        assert!(!is_rtcdev_rs(RTCDEV_RQ_BASE));
    }
}
