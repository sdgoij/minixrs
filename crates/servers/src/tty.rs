//! MINIX TTY server — terminal I/O multiplexer.
//!
//! Ported from `.refs/minix-3.3.0/minix/drivers/tty/tty/tty.c`
//!
//! The TTY server sits at the intersection of:
//! - Character driver framework (`do_*` functions)
//! - Line discipline (`in_process`, `out_process`, `handle_events`, `sigchar`)
//! - PTY driver (`crates/drivers/src/tty/pty.rs`)
//! - RS-232 driver (`crates/drivers/src/tty/rs232.rs`)
//!
//! **This is a types-and-infrastructure port.**  The chardriver framework,
//! grant-based I/O, SEF, and the server main loop are not yet available, so
//! all external calls are stubbed with "TODO: Phase 13" comments.

#![allow(dead_code, unused_unsafe)]

use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};

use arch_common::com::{
    CDEV_CANCEL, CDEV_CLOSE, CDEV_IOCTL, CDEV_OPEN, CDEV_READ, CDEV_SELECT, CDEV_WRITE,
    TTY_FKEY_CONTROL, TTY_INPUT_EVENT, TTY_INPUT_UP, is_cdev_rq,
};
use arch_common::endpoint::ANY;

// Imports from drivers (PTY driver — pty lines and the PtyHost trait)

use drivers::tty::pty::{PtyHost, TTY_OUT_BYTES, minor_to_pty, pty_by_index, pty_init};

// Constants — device configuration

/// Number of console lines.
pub const NR_CONS: usize = 4;

/// Number of RS-232 serial lines.
pub const NR_RS_LINES: usize = 4;

/// Number of PTY pairs (mirrors pty.rs).
pub const NR_PTYS: usize = 4;

/// First minor for console devices.
pub const CONS_MINOR: u32 = 0;

/// Console geometry in cells, which is what `TIOCGWINSZ` answers on a console
/// line so a full-screen program can learn its page length.
///
/// 80 columns is not the desktop's width but the shell's assumption: its line
/// editor blanks a row with `SCR_COLS - 1` spaces (`userland::shell`), so a
/// narrower model would wrap where the editor believes it will not. 24 rows is
/// the cell grid the console's screen model composes (`console.rs`).
pub const CONSOLE_ROWS: u16 = 24;
pub const CONSOLE_COLS: u16 = 80;

/// Minor for the log device.
pub const LOG_MINOR: u32 = 15;

/// First minor for RS-232 serial devices.
pub const RS232_MINOR: u32 = 16;

/// First minor for PTY master devices (mirrors pty.rs).
pub const PTYPX_MINOR: u32 = 192;

/// First minor for PTY slave devices (mirrors pty.rs).
pub const TTYPX_MINOR: u32 = 128;

/// Video minor (handled separately).
pub const VIDEO_MINOR: u32 = 125;

/// Console= boot param length.
const CONS_ARG: usize = 30;

/// TTY input queue size (16-bit entries).
pub const TTY_IN_BYTES: usize = 256;

/// Tab stop distance.
const TAB_SIZE: usize = 8;

/// Mask to compute tab stop position.
const TAB_MASK: usize = 7;

/// Escape character.
const ESC: u8 = b'\x1b';

// Termios constants (CC_* indexes)

/// Number of control characters.
pub const NCCS: usize = 20;

pub const VEOF: usize = 0; // ICANON
pub const VEOL: usize = 1; // ICANON
pub const VEOL2: usize = 2; // ICANON
pub const VERASE: usize = 3; // ICANON
pub const VWERASE: usize = 4; // ICANON
pub const VKILL: usize = 5; // ICANON
pub const VREPRINT: usize = 6; // ICANON
const _SPARE1: usize = 7;
pub const VINTR: usize = 8; // ISIG
pub const VQUIT: usize = 9; // ISIG
pub const VSUSP: usize = 10; // ISIG
pub const VDSUSP: usize = 11; // ISIG
pub const VSTART: usize = 12; // IXON, IXOFF
pub const VSTOP: usize = 13; // IXON, IXOFF
pub const VLNEXT: usize = 14; // IEXTEN
pub const VDISCARD: usize = 15; // IEXTEN
pub const VMIN: usize = 16; // !ICANON
pub const VTIME: usize = 17; // !ICANON
pub const VSTATUS: usize = 18; // ICANON
const _SPARE2: usize = 19;

/// _POSIX_VDISABLE value (0xFF).
pub const POSIX_VDISABLE: u8 = 0xFF;

// Input flags (c_iflag)

pub const IGNBRK: u32 = 0x00000001;
pub const BRKINT: u32 = 0x00000002;
pub const IGNPAR: u32 = 0x00000004;
pub const PARMRK: u32 = 0x00000008;
pub const INPCK: u32 = 0x00000010;
pub const ISTRIP: u32 = 0x00000020;
pub const INLCR: u32 = 0x00000040;
pub const IGNCR: u32 = 0x00000080;
pub const ICRNL: u32 = 0x00000100;
pub const IXON: u32 = 0x00000200;
pub const IXOFF: u32 = 0x00000400;
pub const IXANY: u32 = 0x00000800;
pub const IMAXBEL: u32 = 0x00002000;

// Output flags (c_oflag)

pub const OPOST: u32 = 0x00000001;
pub const ONLCR: u32 = 0x00000002;
pub const OXTABS: u32 = 0x00000004;
pub const ONOEOT: u32 = 0x00000008;
pub const OCRNL: u32 = 0x00000010;
pub const ONOCR: u32 = 0x00000020;
pub const ONLRET: u32 = 0x00000040;

// Control flags (c_cflag)

pub const CIGNORE: u32 = 0x00000001;
pub const CSIZE: u32 = 0x00000300;
pub const CS5: u32 = 0x00000000;
pub const CS6: u32 = 0x00000100;
pub const CS7: u32 = 0x00000200;
pub const CS8: u32 = 0x00000300;
pub const CSTOPB: u32 = 0x00000400;
pub const CREAD: u32 = 0x00000800;
pub const PARENB: u32 = 0x00001000;
pub const PARODD: u32 = 0x00002000;
pub const HUPCL: u32 = 0x00004000;
pub const CLOCAL: u32 = 0x00008000;
pub const CRTSCTS: u32 = 0x00010000;
pub const CDTRCTS: u32 = 0x00020000;
pub const MDMBUF: u32 = 0x00100000;

// Local flags (c_lflag)

pub const ECHOKE: u32 = 0x00000001;
pub const ECHOE: u32 = 0x00000002;
pub const ECHOK: u32 = 0x00000004;
pub const ECHO: u32 = 0x00000008;
pub const ECHONL: u32 = 0x00000010;
pub const ECHOPRT: u32 = 0x00000020;
pub const ECHOCTL: u32 = 0x00000040;
pub const ISIG: u32 = 0x00000080;
pub const ICANON: u32 = 0x00000100;
pub const ALTWERASE: u32 = 0x00000200;
pub const IEXTEN: u32 = 0x00000400;
pub const EXTPROC: u32 = 0x00000800;
pub const TOSTOP: u32 = 0x00400000;
pub const FLUSHO: u32 = 0x00800000;
pub const NOKERNINFO: u32 = 0x02000000;
pub const PENDIN: u32 = 0x20000000;
pub const NOFLSH: u32 = 0x80000000;

// Speed constants

pub const B0: u32 = 0;
pub const B50: u32 = 50;
pub const B75: u32 = 75;
pub const B110: u32 = 110;
pub const B134: u32 = 134;
pub const B150: u32 = 150;
pub const B200: u32 = 200;
pub const B300: u32 = 300;
pub const B600: u32 = 600;
pub const B1200: u32 = 1200;
pub const B1800: u32 = 1800;
pub const B2400: u32 = 2400;
pub const B4800: u32 = 4800;
pub const B9600: u32 = 9600;
pub const B19200: u32 = 19200;
pub const B38400: u32 = 38400;
pub const B7200: u32 = 7200;
pub const B115200: u32 = 115200;

// Default character values

/// CTRL(x) macro: (x & 0x1F)
const fn ctrl(x: u8) -> u8 {
    x & 0x1F
}

const CEOF: u8 = ctrl(b'd');
const CEOL: u8 = 0xFF; // same as _POSIX_VDISABLE
const CERASE: u8 = ctrl(b'h');
const CINTR: u8 = ctrl(b'c');
const CSTATUS: u8 = ctrl(b't');
const CKILL: u8 = ctrl(b'u');
const CMIN: u8 = 1;
const CQUIT: u8 = 0x1C; // FS, ^\
const CSUSP: u8 = ctrl(b'z');
const CTIME: u8 = 0;
const CDSUSP: u8 = ctrl(b'y');
const CSTART: u8 = ctrl(b'q');
const CSTOP: u8 = ctrl(b's');
const CLNEXT: u8 = ctrl(b'v');
const CDISCARD: u8 = ctrl(b'o');
const CWERASE: u8 = ctrl(b'w');
const CREPRINT: u8 = ctrl(b'r');

const TTYDEF_IFLAG: u32 = BRKINT | ICRNL | IMAXBEL | IXON | IXANY;
const TTYDEF_OFLAG: u32 = OPOST | ONLCR | OXTABS;
const TTYDEF_LFLAG: u32 = ECHO | ICANON | ISIG | IEXTEN | ECHOE | ECHOKE | ECHOCTL;
const TTYDEF_CFLAG: u32 = CREAD | CS8 | HUPCL;
const TTYDEF_SPEED: u32 = B115200;

// Signal numbers (local definitions, minimal set)

pub const SIGINT: u8 = 2;
pub const SIGQUIT: u8 = 3;
pub const SIGKILL: u8 = 9;
pub const SIGHUP: u8 = 1;
pub const SIGWINCH: u8 = 28;
pub const SIGINFO: u8 = 29;

// IOCTL codes — real NetBSD/MINIX `_IO[RW]` encodings (`sys/sys/ttycom.h`),
// so `net::ioc_size`/`ioc_is_out` decode them and a future userland
// `tcgetattr`/`tcsetattr` matches. `_IOR('t', N, struct)` = device writes
// the struct to the caller (0x4000_0000); `_IOW('t', N, struct)` = device
// reads it (0x8000_0000); `_IO('t', N)` = no arg (size 0 → no grant).

pub const TIOCGETA: u32 = net::ioc_encode(0x4000_0000, b't', 19, core::mem::size_of::<Termios>());
pub const TIOCSETA: u32 = net::ioc_encode(0x8000_0000, b't', 20, core::mem::size_of::<Termios>());
pub const TIOCSETAW: u32 = net::ioc_encode(0x8000_0000, b't', 21, core::mem::size_of::<Termios>());
pub const TIOCSETAF: u32 = net::ioc_encode(0x8000_0000, b't', 22, core::mem::size_of::<Termios>());
pub const TIOCDRAIN: u32 = net::ioc_encode(0, b't', 94, 0);
pub const TIOCFLUSH: u32 = net::ioc_encode(0x8000_0000, b't', 16, core::mem::size_of::<i32>());
pub const TIOCSTART: u32 = net::ioc_encode(0, b't', 110, 0);
pub const TIOCSTOP: u32 = net::ioc_encode(0, b't', 111, 0);
pub const TIOCSBRK: u32 = net::ioc_encode(0, b't', 123, 0);
pub const TIOCCBRK: u32 = net::ioc_encode(0, b't', 122, 0);
pub const TIOCGWINSZ: u32 =
    net::ioc_encode(0x4000_0000, b't', 104, core::mem::size_of::<WinSize>());
pub const TIOCSWINSZ: u32 =
    net::ioc_encode(0x8000_0000, b't', 103, core::mem::size_of::<WinSize>());
pub const TIOCGETD: u32 = net::ioc_encode(0x4000_0000, b't', 26, core::mem::size_of::<i32>());
pub const TIOCSETD: u32 = net::ioc_encode(0x8000_0000, b't', 27, core::mem::size_of::<i32>());
pub const TIOCGLINED: u32 = net::ioc_encode(0x4000_0000, b't', 66, TTLINEDNAMELEN);
pub const TIOCGQSIZE: u32 = net::ioc_encode(0x4000_0000, b't', 129, core::mem::size_of::<i32>());
pub const TIOCSCTTY: u32 = net::ioc_encode(0, b't', 97, 0);
pub const TIOCGPGRP: u32 = net::ioc_encode(0x4000_0000, b't', 119, core::mem::size_of::<i32>());
pub const TIOCSPGRP: u32 = net::ioc_encode(0x8000_0000, b't', 118, core::mem::size_of::<i32>());
/// The port's own, not a NetBSD request: how many times another writer has taken the console
/// line from the process that opened it (`Tty::tty_line_taken`). The shell's line editor reads
/// it to know when its prompt has been pushed up and has to be reprinted.
pub const TIOCGTAKEN: u32 = net::ioc_encode(0x4000_0000, b'T', 1, core::mem::size_of::<u32>());
pub const KIOCBELL: u32 = 19;
pub const KIOCSMAP: u32 = 20;
pub const TIOCSFON: u32 = 21;

// Character driver constants

/// No endpoint / no caller.
pub const NONE: u32 = u32::MAX;

/// Do not reply yet (suspend caller).
pub const EDONTREPLY: i32 = -201;

/// Data that fits in a deferred `CDEV_REPLY` after status (payload 0) and the
/// caller endpoint (payload 4): the 48-byte payload leaves 40.
const CDEV_REPLY_DATA_MAX: usize = 40;

/// Non-blocking flag.
pub const CDEV_NONBLOCK: i32 = 0x01;
pub const CDEV_NOCTTY: i32 = 0x02;
pub const CDEV_R_BIT: i32 = 0x04;

/// Select operations.
pub const CDEV_OP_RD: u32 = 0x01;
pub const CDEV_OP_WR: u32 = 0x02;
pub const CDEV_OP_ERR: u32 = 0x04;
pub const CDEV_NOTIFY: u32 = 0x08;

/// Returned when a tty is made the controlling tty.
pub const CDEV_CTTY: i32 = 2;

/// Error codes.
pub const OK: i32 = 0;
pub const ENXIO: i32 = -6;
pub const EIO: i32 = -5;
pub const EINVAL: i32 = -22;
pub const EAGAIN: i32 = -11;
pub const EACCES: i32 = -13;
pub const EINTR: i32 = -4;
pub const ENOTTY: i32 = -25;
pub const EBADF: i32 = -9;
pub const BUSY: i32 = -16;
/// C `errno.h`: `_SIGN 78`, not Linux's 38.
pub const ENOSYS: i32 = -78;

/// FREAD / FWRITE for TIOCFLUSH.
pub const FREAD: i32 = 0x01;
pub const FWRITE: i32 = 0x02;

/// Line discipline name.
const TTYDISC: i32 = 0;
const TTLINEDNAMELEN: usize = 8;
const LINED_NAME: [u8; TTLINEDNAMELEN] = *b"termios\0";

// Input queue flags (stored in upper bits of u16 entries)

/// Low 8 bits are the character itself.
const IN_CHAR: u16 = 0x00FF;
/// Length of char if it has been echoed.
const IN_LEN: u16 = 0x0F00;
/// Shift count for length.
const IN_LSHIFT: usize = 8;
/// Char is a line break (^D, LF).
const IN_EOT: u16 = 0x1000;
/// Char is EOF (^D), do not return to user.
const IN_EOF: u16 = 0x2000;
/// Escaped by LNEXT (^V), no interpretation.
const IN_ESC: u16 = 0x4000;

/// Previous character is not LNEXT (^V).
const NOT_ESCAPED: u8 = 0;
/// Previous character was LNEXT (^V).
const ESCAPED: u8 = 1;

/// No STOP (^S) has been typed to stop output.
const RUNNING: u8 = 0;
/// STOP (^S) has been typed to stop output.
const STOPPED: u8 = 1;

// Device function types

/// Device function returning int (e.g., devread, devwrite).  `try_only` indicates
/// a non-blocking probe.
type DevFun = fn(tp: &mut Tty, try_only: i32) -> i32;

/// Device function taking a character (e.g., echo).
type DevFunArg = fn(tp: &mut Tty, c: i32);

// winsize struct

/// Window size (lines and columns).
#[derive(Clone, Copy)]
#[repr(C)]
pub struct WinSize {
    /// Number of rows.
    pub ws_row: u16,
    /// Number of columns.
    pub ws_col: u16,
    /// Horizontal pixel size (unused).
    pub ws_xpixel: u16,
    /// Vertical pixel size (unused).
    pub ws_ypixel: u16,
}

impl WinSize {
    const fn zeroed() -> Self {
        Self {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }

    /// The size a console line reports until someone sets one.
    ///
    /// The cell grid the wserver console composes is the port's definition of
    /// its console geometry (`CONSOLE_ROWS` and `CONSOLE_COLS`), and the
    /// shell's line editor already blanks a row with `COLS - 1` spaces because
    /// it assumes those columns. Answering that geometry is what lets a
    /// full-screen program ask `TIOCGWINSZ` for a page length: the reference's
    /// `winsize_defaults` stays zeroed, which leaves the program to guess at a
    /// size the machine does know. `.notes/tty.md` records the deviation.
    const fn console() -> Self {
        Self {
            ws_row: CONSOLE_ROWS,
            ws_col: CONSOLE_COLS,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

// termios struct

/// Terminal I/O attributes (POSIX termios).
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Termios {
    /// Input flags.
    pub c_iflag: u32,
    /// Output flags.
    pub c_oflag: u32,
    /// Control flags.
    pub c_cflag: u32,
    /// Local flags.
    pub c_lflag: u32,
    /// Control characters.
    pub c_cc: [u8; NCCS],
    /// Input speed.
    pub c_ispeed: i32,
    /// Output speed.
    pub c_ospeed: i32,
}

impl Termios {
    const fn defaults() -> Self {
        Self {
            c_iflag: TTYDEF_IFLAG,
            c_oflag: TTYDEF_OFLAG,
            c_cflag: TTYDEF_CFLAG,
            c_lflag: TTYDEF_LFLAG,
            c_ispeed: TTYDEF_SPEED as i32,
            c_ospeed: TTYDEF_SPEED as i32,
            c_cc: [
                CEOF,           // VEOF = 0
                CEOL,           // VEOL = 1
                CEOL,           // VEOL2 = 2
                CERASE,         // VERASE = 3
                CWERASE,        // VWERASE = 4
                CKILL,          // VKILL = 5
                CREPRINT,       // VREPRINT = 6
                POSIX_VDISABLE, // spare = 7
                CINTR,          // VINTR = 8
                CQUIT,          // VQUIT = 9
                CSUSP,          // VSUSP = 10
                CDSUSP,         // VDSUSP = 11
                CSTART,         // VSTART = 12
                CSTOP,          // VSTOP = 13
                CLNEXT,         // VLNEXT = 14
                CDISCARD,       // VDISCARD = 15
                CMIN,           // VMIN = 16
                CTIME,          // VTIME = 17
                CSTATUS,        // VSTATUS = 18
                POSIX_VDISABLE, // spare = 19
            ],
        }
    }
}

// TTY per-line structure

/// Per-terminal state structure.
///
/// Mirrors the C `tty_t` struct from `tty.h`.
#[repr(C)]
pub struct Tty {
    /// Set when TTY should inspect this line (events pending).
    pub tty_events: i32,

    /// Index into TTY table.
    pub tty_index: i32,

    /// Device minor number.
    pub tty_minor: u32,

    /// Pointer to place where next char goes (offset into tty_inbuf).
    pub tty_inhead: usize,
    /// Pointer to next char to be given to program (offset into tty_inbuf).
    pub tty_intail: usize,
    /// Number of chars in the input queue.
    pub tty_incount: i32,
    /// Number of "line breaks" (EOT markers) in input queue.
    pub tty_eotct: i32,
    /// Routine to read from low level buffers.
    pub tty_devread: DevFun,
    /// True when the line is wired (devread etc. configured); gates
    /// `line2tty`. An explicit flag rather than comparing `tty_devread`
    /// against `tty_devnop`: the linker can fold byte-identical no-op
    /// functions (console_read vs tty_devnop), making the pointer
    /// comparison unreliable.
    pub tty_line_active: bool,
    /// Cancel any device input.
    pub tty_icancel_fn: DevFun,
    /// Minimum requested number of chars in input queue.
    pub tty_min: i32,
    /// Absolute monotonic tick at which a MIN/TIME read on this line gives up,
    /// or 0 when no read timer is armed. C keeps the same value in a queued
    /// `minix_timer_t`; this server owns no kernel timer queue, and its console
    /// pump already wakes it every two ticks, so only the deadline is kept and
    /// [`tty_expire_timers`] fires it on that wake.
    pub tty_tmr_exp: u64,

    /// Routine to start actual device output.
    pub tty_devwrite: DevFun,
    /// Routine to echo characters input.
    pub tty_echo_fn: DevFunArg,
    /// Cancel any ongoing device output.
    pub tty_ocancel: DevFun,
    /// Let the device assert a break.
    pub tty_break_on: DevFun,
    /// Let the device de-assert a break.
    pub tty_break_off: DevFun,

    /// Current position on the screen for echoing.
    pub tty_position: i32,
    /// 1 when echoed input messed up, else 0.
    pub tty_reprint: u8,
    /// Endpoint that opened the console line now on screen, and whether that line is still
    /// open (no terminator yet). A line belongs to whoever opened it: a second writer
    /// continuing it is how a program's output ends up inside the shell's prompt.
    pub tty_line_writer: u32,
    pub tty_line_open: bool,
    /// How many times another writer has taken the line away from its owner, so the line
    /// editor can reprint its prompt (`TIOCGTAKEN`). It holds the text typed so far; the tty
    /// does not.
    pub tty_line_taken: u32,
    /// 1 when LNEXT (^V) just seen, else 0.
    pub tty_escaped: u8,
    /// 1 when STOP (^S) just seen (stops output).
    pub tty_inhibited: u8,
    /// Endpoint of controlling process (pgrp leader).
    pub tty_pgrp: u32,
    /// Count of number of opens of this TTY.
    pub tty_openct: u8,

    /// Process that made the read call, or NONE.
    pub tty_incaller: u32,
    /// ID of suspended read request.
    pub tty_inid: u32,
    /// Endpoint to answer a suspended read at (the message sender, VFS), or
    /// NONE. `tty_incaller` is the *user* process (what `sigchar` targets); the
    /// reply goes here.
    pub tty_inreply: u32,
    /// A read is suspended and its completion (`in_transfer`) must send the
    /// reply. C's `do_read` always returns `EDONTREPLY`; the port flags the
    /// suspension so the pty path, which replies synchronously, is untouched.
    pub tty_insuspended: bool,
    /// Grant where read data is to go.
    pub tty_ingrant: u32,
    /// How many chars are still needed.
    pub tty_inleft: usize,
    /// Number of chars input so far.
    pub tty_incum: usize,
    /// Set when sigchar released the pending read; do_read replies EINTR.
    pub tty_read_intr: bool,

    /// Process that made the write call, or NONE. This is the writer's own endpoint, not
    /// VFS's: it is what tells one writer from another on a shared console.
    pub tty_outcaller: u32,
    /// ID of suspended write request.
    pub tty_outid: u32,
    /// Number of chars yet to be output.
    pub tty_outleft: usize,
    /// Number of chars output so far.
    pub tty_outcum: usize,

    /// Endpoint to answer a suspended write at (the message sender, VFS), or
    /// NONE. `tty_outid` is the caller the reply names, which is how VFS matches
    /// it (`cdev_io_reply`).
    pub tty_outreply: u32,
    /// Bytes to report when a suspended write completes (its request size; the
    /// devwrite hooks zero `tty_outcum` on completion).
    pub tty_outreply_n: usize,
    /// A write is suspended and its completion (`handle_events`) must reply.
    pub tty_outsuspended: bool,

    /// Process that made the ioctl call, or NONE.
    pub tty_iocaller: u32,
    /// ID of suspended ioctl request.
    pub tty_ioid: u32,
    /// Ioctl request code.
    pub tty_ioreq: u32,
    /// Grant for ioctl buffer.
    pub tty_iogrant: u32,

    /// Which operations are interesting.
    pub tty_select_ops: u32,
    /// Which process wants notification.
    pub tty_select_proc: u32,
    /// Minor used to start select query (for translated minors).
    pub tty_select_minor: u32,

    /// Set line speed, etc. at the device level.
    pub tty_ioctl: DevFun,
    /// Tell the device that the tty is opened.
    pub tty_open: DevFun,
    /// Tell the device that the tty is closed.
    pub tty_close: DevFun,
    /// Pointer to per-device private data.
    pub tty_priv: *mut u8,

    /// Terminal attributes.
    pub tty_termios: Termios,
    /// Window size.
    pub tty_winsize: WinSize,

    /// Input buffer (16-bit entries for flags + char data).
    pub tty_inbuf: [u16; TTY_IN_BYTES],

    /// Accumulated read data for reply (non-grant path).
    pub tty_inbuf_user: [u8; 256],

    /// Inline write data from caller (non-grant path).
    pub tty_writedata: [u8; 64],
    /// Current read position in tty_writedata.
    pub tty_writeidx: usize,
    /// Total bytes in tty_writedata.
    pub tty_writecount: usize,
}

impl Tty {
    /// Create a zeroed Tty with defaults.
    const fn zeroed() -> Self {
        Self {
            tty_events: 0,
            tty_index: 0,
            tty_minor: 0,
            tty_inhead: 0,
            tty_intail: 0,
            tty_incount: 0,
            tty_eotct: 0,
            tty_devread: tty_devnop,
            tty_line_active: false,
            tty_icancel_fn: tty_devnop,
            tty_min: 1,
            tty_tmr_exp: 0,
            tty_devwrite: tty_devnop,
            tty_echo_fn: tty_echo_dummy,
            tty_ocancel: tty_devnop,
            tty_break_on: tty_devnop,
            tty_break_off: tty_devnop,
            tty_position: 0,
            tty_reprint: 0,
            tty_line_writer: NONE,
            tty_line_open: false,
            tty_line_taken: 0,
            tty_escaped: 0,
            tty_inhibited: 0,
            tty_pgrp: 0,
            tty_openct: 0,
            tty_incaller: NONE,
            tty_inid: 0,
            tty_inreply: NONE,
            tty_insuspended: false,
            tty_ingrant: 0,
            tty_inleft: 0,
            tty_incum: 0,
            tty_read_intr: false,
            tty_outcaller: NONE,
            tty_outid: 0,
            tty_outleft: 0,
            tty_outcum: 0,
            tty_outreply: NONE,
            tty_outreply_n: 0,
            tty_outsuspended: false,
            tty_iocaller: NONE,
            tty_ioid: 0,
            tty_ioreq: 0,
            tty_iogrant: 0,
            tty_select_ops: 0,
            tty_select_proc: 0,
            tty_select_minor: 0,
            tty_ioctl: tty_devnop,
            tty_open: tty_devnop,
            tty_close: tty_devnop,
            tty_priv: ptr::null_mut(),
            tty_termios: Termios::defaults(),
            tty_winsize: WinSize::zeroed(),
            tty_inbuf: [0u16; TTY_IN_BYTES],
            tty_inbuf_user: [0u8; 256],
            tty_writedata: [0u8; 64],
            tty_writeidx: 0,
            tty_writecount: 0,
        }
    }
}

// Static TTY table

/// The global TTY table — one entry per terminal line.
///
/// Safety: All access to the TTY table must be externally synchronized.
/// The TTY server is single-threaded in MINIX; `UnsafeCell` provides
/// interior mutability for the static.
struct TtyTableRaw(UnsafeCell<[Tty; NR_CONS + NR_RS_LINES + NR_PTYS]>);
unsafe impl Sync for TtyTableRaw {}

impl TtyTableRaw {
    const fn new() -> Self {
        Self(UnsafeCell::new(
            [const { Tty::zeroed() }; NR_CONS + NR_RS_LINES + NR_PTYS],
        ))
    }

    /// Get a raw pointer to the table.
    fn as_ptr(&self) -> *mut Tty {
        self.0.get() as *mut Tty
    }
}

static TTY_TABLE: TtyTableRaw = TtyTableRaw::new();

/// The currently active console line (minor number).
static CONSOLE_LINE: AtomicU32 = AtomicU32::new(CONS_MINOR);

/// System clock frequency (Hz).
static SYSTEM_HZ: AtomicU32 = AtomicU32::new(0);

/// Currently visible console index.
static CCURRENT: AtomicU32 = AtomicU32::new(0);

// Helper functions

/// Return a pointer to a TTY entry by its index in the table.
#[inline]
fn tty_addr(idx: usize) -> *mut Tty {
    unsafe { TTY_TABLE.as_ptr().add(idx) }
}

/// Returns `true` if the TTY line is wired (active).
#[inline]
fn tty_active(tp: &Tty) -> bool {
    tp.tty_line_active
}

/// Returns `true` if the TTY is a console line.
fn isconsole(tp: &Tty) -> bool {
    (tp.tty_minor as usize) < NR_CONS
}

// Buffer helper functions

/// Compute the length (number of elements) of a slice-like buffer.
fn buflen<T>(_buf: &[T]) -> usize {
    _buf.len()
}

/// Return a pointer past the end of a fixed-size array.
fn bufend<T>(buf: &[T]) -> usize {
    buf.len()
}

// Default device functions (no-ops)

/// No-op device function.
fn tty_devnop(_tp: &mut Tty, _try_only: i32) -> i32 {
    0
}

/// Dummy echo function (no-op).
fn tty_echo_dummy(_tp: &mut Tty, _c: i32) {}

// line2tty — minor number to TTY line mapping

/// Convert a minor device number to a `&mut Tty`.
///
/// Console minors 0..NR_CONS-1 map directly.  The log minor (15) redirects to
/// the console line.  RS-232 minors start at RS232_MINOR (16).  Returns `None`
/// for inactive lines (no devread function) or the video minor.
pub fn line2tty(minor: u32) -> Option<&'static mut Tty> {
    let mut line = minor;

    // /dev/log goes to /dev/console, and both may be redirected.
    if line == CONS_MINOR || line == LOG_MINOR {
        line = CONSOLE_LINE.load(Ordering::Relaxed);
    }

    if line == VIDEO_MINOR {
        return None;
    }

    let tp: *mut Tty;
    if (line.wrapping_sub(CONS_MINOR)) < NR_CONS as u32 {
        tp = tty_addr(line.wrapping_sub(CONS_MINOR) as usize);
    } else if (line.wrapping_sub(RS232_MINOR)) < NR_RS_LINES as u32 {
        tp = tty_addr(line.wrapping_sub(RS232_MINOR) as usize + NR_CONS);
    } else if (line.wrapping_sub(TTYPX_MINOR)) < NR_PTYS as u32 {
        // PTY slave lines live after the console and RS-232 lines.
        tp = tty_addr(line.wrapping_sub(TTYPX_MINOR) as usize + NR_CONS + NR_RS_LINES);
    } else {
        tp = ptr::null_mut();
    }

    if tp.is_null() {
        return None;
    }

    // Safety: We have exclusive access in the single-threaded TTY server.
    let tp_ref = unsafe { &mut *tp };
    if !tty_active(tp_ref) {
        return None;
    }

    Some(tp_ref)
}

// in_process — input processing pipeline

/// Process input characters through the line discipline.
///
/// Characters are processed according to the termios settings:
/// - ISTRIP: strip to 7 bits
/// - IEXTEN: LNEXT (^V) escape, REPRINT (^R)
/// - IGNCR/ICRNL/INLCR: CR/LF mapping
/// - ICANON: VERASE, VKILL, VEOF, VEOL
/// - IXON: VSTOP/VSTART flow control
/// - ISIG: VINTR/VQUIT signal generation
/// - Echo (via tty_echo_fn)
///
/// Returns the number of characters processed.
pub fn in_process(tp: &mut Tty, buf: &[u8]) -> usize {
    let mut timeset = false;
    let mut processed = 0usize;

    for &raw_ch in buf {
        let mut ch = raw_ch as i32;

        // Strip to seven bits?
        if tp.tty_termios.c_iflag & ISTRIP != 0 {
            ch &= 0x7F;
        }

        // Input extensions?
        if tp.tty_termios.c_lflag & IEXTEN != 0 {
            // Previous character was a character escape?
            if tp.tty_escaped != 0 {
                tp.tty_escaped = NOT_ESCAPED;
                ch |= IN_ESC as i32;
            }

            // LNEXT (^V) to escape the next character?
            if ch as u8 == tp.tty_termios.c_cc[VLNEXT] {
                tp.tty_escaped = ESCAPED;
                rawecho(tp, b'^' as i32);
                rawecho(tp, b'\x08' as i32);
                processed += 1;
                continue; // do not store the escape
            }

            // REPRINT (^R) to reprint echoed characters?
            if ch as u8 == tp.tty_termios.c_cc[VREPRINT] {
                reprint(tp);
                processed += 1;
                continue;
            }
        }

        // _POSIX_VDISABLE is a normal character value, so escape it.
        if ch as u8 == POSIX_VDISABLE {
            ch |= IN_ESC as i32;
        }

        // Map CR to LF, ignore CR, or map LF to CR.
        if ch == b'\r' as i32 {
            if tp.tty_termios.c_iflag & IGNCR != 0 {
                processed += 1;
                continue;
            }
            if tp.tty_termios.c_iflag & ICRNL != 0 {
                ch = b'\n' as i32;
            }
        } else if ch == b'\n' as i32 && tp.tty_termios.c_iflag & INLCR != 0 {
            ch = b'\r' as i32;
        }

        // Canonical mode?
        if tp.tty_termios.c_lflag & ICANON != 0 {
            // Erase processing (rub out of last character). Accept both
            // BS (0x08) and DEL (0x7F) as erase when VERASE is one of
            // them — real terminals disagree on which the Backspace key
            // sends, and a mismatched byte would be stored as a literal
            // character and echoed as "^?" (observed: backspace flooding
            // the line with ^? on a DEL-sending terminal).
            let erase = tp.tty_termios.c_cc[VERASE];
            let is_erase = ch as u8 == erase
                || ((ch as u8 == b'\x08' || ch as u8 == b'\x7f')
                    && (erase == b'\x08' || erase == b'\x7f'));
            if is_erase {
                back_over(tp);
                if tp.tty_termios.c_lflag & ECHOE == 0 {
                    tty_echo(tp, ch);
                }
                processed += 1;
                continue;
            }

            // Kill processing (remove current line).
            if ch as u8 == tp.tty_termios.c_cc[VKILL] {
                while back_over(tp) > 0 {}
                if tp.tty_termios.c_lflag & ECHOE == 0 {
                    tty_echo(tp, ch);
                    if tp.tty_termios.c_lflag & ECHOK != 0 {
                        rawecho(tp, b'\n' as i32);
                    }
                }
                processed += 1;
                continue;
            }

            // EOF (^D) means end-of-file, an invisible "line break".
            if ch as u8 == tp.tty_termios.c_cc[VEOF] {
                ch |= (IN_EOT | IN_EOF) as i32;
            }

            // The line may be returned to the user after an LF.
            if ch == b'\n' as i32 {
                ch |= IN_EOT as i32;
            }

            // Same thing with EOL, whatever it may be.
            if ch as u8 == tp.tty_termios.c_cc[VEOL] {
                ch |= IN_EOT as i32;
            }
        }

        // Start/stop input control?
        if tp.tty_termios.c_iflag & IXON != 0 {
            // Output stops on STOP (^S).
            if ch as u8 == tp.tty_termios.c_cc[VSTOP] {
                tp.tty_inhibited = STOPPED;
                tp.tty_events = 1;
                processed += 1;
                continue;
            }

            // Output restarts on START (^Q) or any character if IXANY.
            if tp.tty_inhibited != 0
                && (ch as u8 == tp.tty_termios.c_cc[VSTART] || tp.tty_termios.c_iflag & IXANY != 0)
            {
                tp.tty_inhibited = RUNNING;
                tp.tty_events = 1;
                if ch as u8 == tp.tty_termios.c_cc[VSTART] {
                    processed += 1;
                    continue;
                }
            }
        }

        if tp.tty_termios.c_lflag & ISIG != 0 {
            // Check for INTR, QUIT and STATUS characters.
            let mut sig: i32 = -1;
            if ch as u8 == tp.tty_termios.c_cc[VINTR] {
                sig = SIGINT as i32;
            } else if ch as u8 == tp.tty_termios.c_cc[VQUIT] {
                sig = SIGQUIT as i32;
            } else if ch as u8 == tp.tty_termios.c_cc[VSTATUS] {
                sig = SIGINFO as i32;
            }

            if sig >= 0 {
                sigchar(tp, sig as u8, true);
                tty_echo(tp, ch);
                processed += 1;
                continue;
            }
        }

        // Is there space in the input buffer?
        if tp.tty_incount as usize == tp.tty_inbuf.len() {
            // No space; discard in canonical mode, keep in raw mode.
            if tp.tty_termios.c_lflag & ICANON != 0 {
                processed += 1;
                continue;
            }
            // Raw mode: stop storing but still treat partial processing as
            // a consumer of this byte.
            break;
        }

        if tp.tty_termios.c_lflag & ICANON == 0 {
            // In raw mode all characters are "line breaks".
            ch |= IN_EOT as i32;

            // Start an inter-byte timer?
            if !timeset && tp.tty_termios.c_cc[VMIN] > 0 && tp.tty_termios.c_cc[VTIME] > 0 {
                settimer(tp, true);
                timeset = true;
            }
        }

        // Perform the intricate function of echoing.
        if tp.tty_termios.c_lflag & (ECHO | ECHONL) != 0 {
            ch = tty_echo(tp, ch);
        }

        // Save the character in the input queue.
        let ch_u16 = ch as u16;
        tp.tty_inbuf[tp.tty_inhead] = ch_u16;
        let qlen = tp.tty_inbuf.len();
        tp.tty_inhead = if tp.tty_inhead + 1 >= qlen {
            0
        } else {
            tp.tty_inhead + 1
        };
        tp.tty_incount += 1;
        if ch_u16 & IN_EOT != 0 {
            tp.tty_eotct += 1;
        }

        // Try to finish input if the queue threatens to overflow.
        if tp.tty_incount as usize == tp.tty_inbuf.len() {
            in_transfer(tp);
        }

        processed += 1;
    }

    processed
}

// tty_echo — echo a character with processing

/// Echo a character if echoing is on.
///
/// Returns the character with the echoed length added to its attributes.
fn tty_echo(tp: &mut Tty, mut ch: i32) -> i32 {
    ch &= !(IN_LEN as i32);

    if tp.tty_termios.c_lflag & ECHO == 0 {
        // Only echo NL in canonical mode with ECHONL.
        if ch == (b'\n' as i32 | IN_EOT as i32)
            && tp.tty_termios.c_lflag & (ICANON | ECHONL) == (ICANON | ECHONL)
        {
            (tp.tty_echo_fn)(tp, b'\n' as i32);
        }
        return ch;
    }

    // "Reprint" tells if the echo output has been messed up by other output.
    let rp = if tp.tty_incount == 0 {
        false
    } else {
        tp.tty_reprint != 0
    };

    let mut len: i32;
    let char_part = (ch as u16 & IN_CHAR) as u8;

    if char_part < b' ' {
        match ch as u16 & (IN_ESC | IN_EOF | IN_EOT | IN_CHAR) {
            v if v == b'\t' as u16 => {
                len = 0;
                loop {
                    (tp.tty_echo_fn)(tp, b' ' as i32);
                    len += 1;
                    if len >= TAB_SIZE as i32 || (tp.tty_position as usize & TAB_MASK) == 0 {
                        break;
                    }
                }
            }
            v if v == (b'\r' as u16 | IN_EOT) || v == (b'\n' as u16 | IN_EOT) => {
                (tp.tty_echo_fn)(tp, ch & IN_CHAR as i32);
                len = 0;
            }
            _ => {
                (tp.tty_echo_fn)(tp, b'^' as i32);
                (tp.tty_echo_fn)(tp, (b'@' + char_part) as i32);
                len = 2;
            }
        }
    } else if char_part == 0x7F {
        // DEL prints as "^?".
        (tp.tty_echo_fn)(tp, b'^' as i32);
        (tp.tty_echo_fn)(tp, b'?' as i32);
        len = 2;
    } else {
        (tp.tty_echo_fn)(tp, char_part as i32);
        len = 1;
    }

    if ch as u16 & IN_EOF != 0 {
        let mut remaining = len;
        while remaining > 0 {
            (tp.tty_echo_fn)(tp, b'\x08' as i32);
            remaining -= 1;
        }
    }

    tp.tty_reprint = rp as u8;
    ch | (len << IN_LSHIFT)
}

// rawecho — echo without interpretation

/// Echo without interpretation if ECHO is set.
fn rawecho(tp: &mut Tty, ch: i32) {
    let rp = tp.tty_reprint;
    if tp.tty_termios.c_lflag & ECHO != 0 {
        (tp.tty_echo_fn)(tp, ch);
    }
    tp.tty_reprint = rp;
}

// back_over — backspace and erase previous character

/// Backspace to previous character on screen and erase it.
///
/// Returns 1 if a character was erased, 0 if the queue was empty.
fn back_over(tp: &mut Tty) -> i32 {
    if tp.tty_incount == 0 {
        return 0; // queue empty
    }

    // Find the previous head position.
    let qlen = tp.tty_inbuf.len();
    let head = if tp.tty_inhead == 0 {
        qlen - 1
    } else {
        tp.tty_inhead - 1
    };

    if tp.tty_inbuf[head] & IN_EOT != 0 {
        return 0; // can't erase "line breaks"
    }

    if tp.tty_reprint != 0 {
        reprint(tp); // reprint if messed up
    }

    tp.tty_inhead = head;
    tp.tty_incount -= 1;

    if tp.tty_termios.c_lflag & ECHOE != 0 {
        let len = (tp.tty_inbuf[head] & IN_LEN) >> IN_LSHIFT;
        let mut remaining = len as i32;
        while remaining > 0 {
            rawecho(tp, b'\x08' as i32);
            rawecho(tp, b' ' as i32);
            rawecho(tp, b'\x08' as i32);
            remaining -= 1;
        }
    }

    1 // one character erased
}

// reprint — restore echoed characters on screen

/// Restore what has been echoed to screen if the user input has been
/// messed up by output, or if REPRINT (^R) is typed.
fn reprint(tp: &mut Tty) {
    tp.tty_reprint = 0;

    // Find the last line break in the input.
    let mut head = tp.tty_inhead;
    let mut count = tp.tty_incount;

    while count > 0 {
        let idx = if head == 0 {
            tp.tty_inbuf.len() - 1
        } else {
            head - 1
        };
        if tp.tty_inbuf[idx] & IN_EOT != 0 {
            break;
        }
        head = idx;
        count -= 1;
    }

    if count == tp.tty_incount {
        return; // no reason to reprint
    }

    // Show REPRINT (^R) and move to a new line.
    tty_echo(tp, tp.tty_termios.c_cc[VREPRINT] as i32 | IN_ESC as i32);
    rawecho(tp, b'\r' as i32);
    rawecho(tp, b'\n' as i32);

    // Reprint from the last break onwards.
    let qlen = tp.tty_inbuf.len();
    while count < tp.tty_incount {
        let val = tty_echo(tp, tp.tty_inbuf[head] as i32);
        tp.tty_inbuf[head] = val as u16;
        head += 1;
        if head >= qlen {
            head = 0;
        }
        count += 1;
    }
}

// out_process — output processing

/// Perform output processing on a circular buffer.
///
/// `icount` is the number of bytes to process on input, updated to the number
/// of bytes actually consumed on output.  `ocount` is the space available on
/// input and the space used on output.
///
/// Buffer parameters: `bstart` is the start of the circular buffer, `bpos` is
/// the current position, `bend` is one past the end.  The buffer is modified
/// in-place (tab expansion, CR+LF insertion).
pub fn out_process(
    tp: &mut Tty,
    buf: &mut [u8],
    offset: &mut usize,
    icount: &mut usize,
    ocount: &mut usize,
) {
    let mut ict = *icount;
    let mut oct = *ocount;
    let mut pos = tp.tty_position as usize;
    let buf_len = buf.len();
    let mut off = *offset;

    while ict > 0 {
        let ch = buf[off % buf_len];

        match ch {
            0x07 => {
                // BEL — no position change
            }
            0x08 => {
                // Backspace
                pos = pos.saturating_sub(1);
            }
            b'\r' => {
                pos = 0;
            }
            b'\n' => {
                if tp.tty_termios.c_oflag & (OPOST | ONLCR) == (OPOST | ONLCR) {
                    // Map LF to CR+LF if there is space.
                    if oct >= 2 {
                        let cr_idx = off % buf_len;
                        buf[cr_idx] = b'\r';
                        off += 1;
                        let lf_idx = off % buf_len;
                        buf[lf_idx] = b'\n';
                        pos = 0;
                        ict -= 1;
                        oct -= 2;
                    }
                    tp.tty_position = (pos & TAB_MASK) as i32;
                    *offset = off;
                    *icount -= ict;
                    *ocount -= oct;
                    return;
                }
            }
            b'\t' => {
                // Best guess for the tab length.
                let tablen = TAB_SIZE - (pos & TAB_MASK);

                if tp.tty_termios.c_oflag & (OPOST | OXTABS) == (OPOST | OXTABS) {
                    // Tabs must be expanded.
                    if oct >= tablen {
                        pos += tablen;
                        ict -= 1;
                        oct -= tablen;
                        let mut remaining_tab = tablen;
                        while remaining_tab > 0 {
                            let idx = off % buf_len;
                            buf[idx] = b' ';
                            off += 1;
                            remaining_tab -= 1;
                        }
                    }
                    tp.tty_position = (pos & TAB_MASK) as i32;
                    *offset = off;
                    *icount -= ict;
                    *ocount -= oct;
                    return;
                }
                // Tabs are output directly.
                pos += tablen;
            }
            _ => {
                // Assume any other character prints as one character.
                pos += 1;
            }
        }

        off += 1;
        ict -= 1;
        oct -= 1;
    }

    tp.tty_position = (pos & TAB_MASK) as i32;
    *offset = off;
    *icount -= ict;
    *ocount -= oct;
}

// sigchar — signal delivery to process group

/// Build a SYS_KILL kernel-call message: target endpoint at payload offset
/// 16 (SIGCALLS_ENDPT_OFF) and signal at offset 20 (SIGCALLS_SIG_OFF) — the
/// offsets the kernel's `do_kill_handler` reads.
fn sigcalls_msg(target: i32, sig: u8) -> [u8; 64] {
    let mut msg = [0u8; 64];
    msg[16..20].copy_from_slice(&target.to_ne_bytes());
    msg[20..24].copy_from_slice(&(sig as i32).to_ne_bytes());
    msg
}

/// Send a signal to a process via SYS_KILL (kernel call 6).
///
/// Host tests cannot execute the syscall, so this is compiled out there;
/// the message layout is covered by `test_sigcalls_msg_layout`.
#[cfg(not(test))]
fn send_kill(target: i32, sig: u8) {
    let mut msg = sigcalls_msg(target, sig);
    minix_rt::kernel_call(6, &mut msg);
}

/// Send a signal to the reader of this TTY.
///
/// `sig` is the signal number (SIGINT, SIGQUIT, SIGHUP, etc.).
/// `may_flush` controls whether input/output is flushed.
///
/// v1 targets `tty_incaller` (the process blocked in CDEV_READ on the
/// console) — with no job control that IS the foreground job, and the shell
/// at the prompt. `tty_pgrp` (the CDEV_CTTY session leader) is not used:
/// without setpgid it is the shell, which ignores SIGINT, so targeting it
/// swallows every ^C (observed: sigtest hung in its read with the shell
/// ignoring the signal). PM's process_ksig delivers INT/QUIT/WINCH/INFO to
/// the reported endpoint only. When the signal can kill the reader, the
/// pending read is released so VFS's worker is not left suspended on a
/// reply that never comes; `do_read` turns this into an EINTR completion.
pub fn sigchar(tp: &mut Tty, sig: u8, may_flush: bool) {
    let target = tp.tty_incaller;
    if target != NONE {
        #[cfg(not(test))]
        send_kill(target as i32, sig);
    }

    if tp.tty_inleft != 0 && (sig == SIGINT || sig == SIGQUIT || sig == SIGHUP) {
        tp.tty_inleft = 0;
        tp.tty_incum = 0;
        tp.tty_incaller = NONE;
        tp.tty_read_intr = true;
    }

    if may_flush && tp.tty_termios.c_lflag & NOFLSH == 0 {
        // Kill earlier input.
        tp.tty_incount = 0;
        tp.tty_eotct = 0;
        tp.tty_intail = tp.tty_inhead;

        // Kill all output.
        (tp.tty_ocancel)(tp, 0);

        tp.tty_inhibited = RUNNING;
        tp.tty_events = 1;
    }
}

// in_transfer — transfer from input queue to reader

/// Transfer bytes from the input queue to a process reading from a terminal.
///
/// Copies characters from the circular input queue into a temporary buffer and
/// (in the real implementation) uses `sys_safecopyto` to deliver them to the
/// reader's grant.  Here we only advance the queue state.
pub fn in_transfer(tp: &mut Tty) {
    // Force read to succeed if the line is hung up.
    if tp.tty_termios.c_ospeed as u32 == B0 {
        tp.tty_min = 0;
    }

    // Anything to do?
    if tp.tty_inleft == 0 || tp.tty_eotct < tp.tty_min {
        return;
    }

    // Temp buffer for batching transfers.
    let mut buf = [0u8; 64];
    let mut bp = 0usize;

    while tp.tty_inleft > 0 && tp.tty_eotct > 0 {
        let ch = tp.tty_inbuf[tp.tty_intail];

        if ch & IN_EOF == 0 {
            // One character to be delivered to the user.
            buf[bp] = (ch & IN_CHAR) as u8;
            tp.tty_inleft -= 1;
            bp += 1;
            if bp >= buf.len() {
                // Temp buffer full, copy to tty_inbuf_user.
                let start = tp.tty_incum;
                let end = start + buf.len();
                tp.tty_inbuf_user[start..end].copy_from_slice(&buf);
                tp.tty_incum = end;
                bp = 0;
            }
        }

        // Remove the character from the input queue.
        let qlen = tp.tty_inbuf.len();
        tp.tty_intail = if tp.tty_intail + 1 >= qlen {
            0
        } else {
            tp.tty_intail + 1
        };
        tp.tty_incount -= 1;

        if ch & IN_EOT != 0 {
            tp.tty_eotct -= 1;
            // Don't read past a line break in canonical mode.
            if tp.tty_termios.c_lflag & ICANON != 0 {
                tp.tty_inleft = 0;
            }
        }
    }

    if bp > 0 {
        // Leftover characters in the buffer.
        let start = tp.tty_incum;
        let end = start + bp;
        tp.tty_inbuf_user[start..end].copy_from_slice(&buf[..bp]);
        tp.tty_incum = end;
    }

    // The read is satisfied (possibly with 0 bytes, EOF). A *suspended* console
    // read sends its own reply from here (C `in_transfer` calls
    // `chardriver_reply_task`); the pty path replies synchronously from its
    // caller and leaves `tty_insuspended` clear.
    if tp.tty_inleft == 0 && tp.tty_insuspended {
        let n = tp.tty_incum.min(CDEV_REPLY_DATA_MAX);
        let reply_ep = tp.tty_inreply;
        let id = tp.tty_incaller;
        tp.tty_insuspended = false;
        tp.tty_incaller = NONE;
        tp.tty_inreply = NONE;
        tp.tty_inleft = 0;
        tp.tty_incum = 0;
        chardriver_reply_task_data(reply_ep as i32, id, n as i32, &tp.tty_inbuf_user[..n]);
    } else if tp.tty_inleft == 0 {
        // Keep incum and incaller for the reply path (pty / synchronous read).
        tp.tty_inleft = 0;
    }
}

// handle_events — event loop for a TTY line

/// Handle any events pending on a TTY line.
///
/// Calls device read/write handlers, processes ioctls, and transfers data
/// to waiting readers.
pub fn handle_events(tp: &mut Tty) {
    loop {
        tp.tty_events = 0;

        // Read input and perform input processing.
        (tp.tty_devread)(tp, 0);

        // Perform output processing and write output.
        (tp.tty_devwrite)(tp, 0);

        // Ioctl waiting for some event?
        if tp.tty_ioreq != 0 {
            dev_ioctl(tp);
        }

        if tp.tty_events == 0 {
            break;
        }
    }

    // Transfer characters from the input queue to a waiting process.
    in_transfer(tp);

    // C `tty.c` `handle_events` replies here once enough bytes are queued, and
    // `in_transfer` only answers a read whose byte count has been reached. The
    // difference is a read with a zero `tty_min`: a fired MIN/TIME timer (or a
    // hung-up line) forces it to succeed with what it has, zero bytes included.
    // Without this, a timed-out read stayed suspended forever because nothing
    // ever completed it.
    if read_ready_to_reply(tp) {
        let n = tp.tty_incum.min(CDEV_REPLY_DATA_MAX);
        let reply_ep = tp.tty_inreply;
        let id = tp.tty_incaller;
        tp.tty_inleft = 0;
        tp.tty_incum = 0;
        tp.tty_incaller = NONE;
        tp.tty_inreply = NONE;
        tp.tty_insuspended = false;
        chardriver_reply_task_data(reply_ep as i32, id, n as i32, &tp.tty_inbuf_user[..n]);
    }

    // The opposite of the read completion: a suspended write (output that could
    // not drain at once) answers here once the output has gone out. The devwrite
    // hooks zero `tty_outcum`, so the count is the request size kept aside.
    if tp.tty_outleft == 0 && tp.tty_outsuspended {
        let n = tp.tty_outreply_n;
        let reply_ep = tp.tty_outreply;
        let id = tp.tty_outid;
        tp.tty_outsuspended = false;
        tp.tty_outreply = NONE;
        tp.tty_outreply_n = 0;
        tp.tty_outcaller = NONE;
        chardriver_reply_task_data(reply_ep as i32, id, n as i32, &[]);
    }

    if tp.tty_select_ops != 0 {
        select_retry(tp);
    }
}

/// Whether a held read may be answered now: C `tty.c` `handle_events` replies
/// when the queued bytes have reached `tty_min`. A zero `tty_min` (a fired
/// MIN/TIME timer, or a line whose output speed is `B0`) makes that true
/// immediately, which is how a timed-out read returns zero bytes.
fn read_ready_to_reply(tp: &Tty) -> bool {
    tp.tty_inleft > 0 && tp.tty_min >= 0 && tp.tty_incum >= tp.tty_min as usize
}

// dev_ioctl — execute deferred ioctl

/// Execute an ioctl that was deferred pending output drain.
fn dev_ioctl(tp: &mut Tty) {
    if tp.tty_outleft > 0 {
        return; // output not finished
    }

    if tp.tty_ioreq != TIOCDRAIN {
        if tp.tty_ioreq == TIOCSETAF {
            tty_icancel(tp);
        }
        // TIOCSETAW/TIOCSETAF: pull the new termios from the caller's
        // buffer through the grant (the granter is VFS, whose table holds
        // the magic grant over the user's buffer).
        let mut new_termios = tp.tty_termios;
        let copy_r = sys_safecopyfrom(
            tp.tty_iocaller as i32,
            tp.tty_iogrant,
            0,
            as_bytes_mut(&mut new_termios),
        );
        if copy_r == OK {
            tp.tty_termios = new_termios;
            setattr(tp);
        }
    }

    tp.tty_ioreq = 0;
    // Reply to the suspended ioctl caller (TIOCDRAIN completion).
    chardriver_reply_task(tp.tty_iocaller as i32, tp.tty_ioid, OK);
    tp.tty_iocaller = NONE;
}

// setattr — apply new terminal attributes

/// Apply new line attributes (raw/canonical, line speed, etc.).
fn setattr(tp: &mut Tty) {
    if tp.tty_termios.c_lflag & ICANON == 0 {
        // Raw mode: put a "line break" on all characters in the input queue.
        tp.tty_eotct = tp.tty_incount;
        let qlen = tp.tty_inbuf.len();
        let mut idx = tp.tty_intail;
        let mut count = tp.tty_incount;
        while count > 0 {
            tp.tty_inbuf[idx] |= IN_EOT;
            idx = if idx + 1 >= qlen { 0 } else { idx + 1 };
            count -= 1;
        }
    }

    // Inspect MIN and TIME.
    settimer(tp, false);
    if tp.tty_termios.c_lflag & ICANON != 0 {
        // No MIN & TIME in canonical mode.
        tp.tty_min = 1;
    } else {
        // In raw mode MIN is the number of chars wanted, and TIME how long
        // to wait for them.
        tp.tty_min = tp.tty_termios.c_cc[VMIN] as i32;
        if tp.tty_min == 0 && tp.tty_termios.c_cc[VTIME] > 0 {
            tp.tty_min = 1;
        }
    }

    if tp.tty_termios.c_iflag & IXON == 0 {
        // No start/stop output control, so don't leave output inhibited.
        tp.tty_inhibited = RUNNING;
        tp.tty_events = 1;
    }

    // Setting the output speed to zero hangs up the phone.
    if tp.tty_termios.c_ospeed as u32 == B0 {
        sigchar(tp, SIGHUP, true);
    }

    // Set new line speed, character size, etc. at the device level.
    (tp.tty_ioctl)(tp, 0);
}

// tty_icancel — discard all pending input

/// Discard all pending input, both in the TTY buffer and in the device.
fn tty_icancel(tp: &mut Tty) {
    tp.tty_incount = 0;
    tp.tty_eotct = 0;
    tp.tty_intail = tp.tty_inhead;
    (tp.tty_icancel_fn)(tp, 0);
}

// select_try / select_retry

/// Test which select operations would not block.
fn select_try(tp: &mut Tty, ops: u32) -> u32 {
    let mut ready_ops = 0u32;

    // Special case: if line is hung up, no operations will block.
    if tp.tty_termios.c_ospeed as u32 == B0 {
        ready_ops |= ops;
    }

    if ops & CDEV_OP_RD != 0 {
        // Will I/O not block on read?
        if tp.tty_inleft > 0 {
            ready_ops |= CDEV_OP_RD; // EIO - no blocking
        } else if tp.tty_incount > 0 {
            // Is a regular read possible?
            if tp.tty_termios.c_lflag & ICANON == 0 || tp.tty_eotct > 0 {
                ready_ops |= CDEV_OP_RD;
            }
        }
    }

    if ops & CDEV_OP_WR != 0 && (tp.tty_outleft > 0 || (tp.tty_devwrite)(tp, 1) != 0) {
        ready_ops |= CDEV_OP_WR;
    }

    ready_ops
}

/// Retry select notification.
fn select_retry(tp: &mut Tty) -> i32 {
    if tp.tty_select_ops != 0 {
        let ops = select_try(tp, tp.tty_select_ops);
        if ops != 0 {
            tty_notify_select(tp.tty_select_proc);
            tp.tty_select_ops &= !ops;
        }
    }
    OK
}

// Timer functions

/// The line's read timer expired: C's `tty_timed_out`, which forces the pending
/// read to succeed with what it has (zero bytes when nothing arrived).
fn tty_timed_out(tp: &mut Tty) {
    tp.tty_min = 0;
    tp.tty_events = 1;
}

/// Ticks a `vtime`-decisecond read timer lasts at `hz` ticks per second, or 0
/// when `VTIME` is zero (no timer). C `tty.c` computes `VTIME * (system_hz/10)`;
/// the port's rate is 100 (`kernel-boot` sets it at startup), so a decisecond is
/// exactly ten ticks.
fn read_timer_ticks(vtime: u8, hz: u32) -> u64 {
    if vtime == 0 {
        return 0;
    }
    ((vtime as u64) * (hz as u64 / 10)).max(1)
}

/// Set or cancel the inter-byte / read timer for a TTY line.
fn settimer(tp: &mut Tty, enable: bool) {
    if !enable {
        tp.tty_tmr_exp = 0;
        return;
    }
    let ticks = read_timer_ticks(
        tp.tty_termios.c_cc[VTIME],
        SYSTEM_HZ.load(Ordering::Relaxed),
    );
    tp.tty_tmr_exp = if ticks == 0 {
        0
    } else {
        crate::alarm::now() + ticks
    };
}

/// Fire the line's read timer if `now` has reached its deadline. Returns whether
/// it fired. The deadline always clears, but it only touches a read that is still
/// pending: a deadline can outlive its read (C arms it before the non-blocking
/// check, and `tty_icancel` does not cancel it), and clearing `tty_min` then would
/// make the next raw read return immediately.
fn expire_timer_at(tp: &mut Tty, now: u64) -> bool {
    if tp.tty_tmr_exp == 0 || now < tp.tty_tmr_exp {
        return false;
    }
    tp.tty_tmr_exp = 0;
    if tp.tty_inleft > 0 {
        tty_timed_out(tp);
    }
    true
}

/// Fire every read timer whose deadline has passed, C's `expire_timers(timestamp)`
/// with the timestamp supplied.
fn expire_timers_at(now: u64) {
    for i in 0..NR_CONS + NR_RS_LINES + NR_PTYS {
        let tp = unsafe { &mut *TTY_TABLE.as_ptr().add(i) };
        expire_timer_at(tp, now);
    }
}

/// Run the expired read timers off the kernel clock.
///
/// The console pump (`arm_console_pump`) wakes this server every two ticks, so a
/// deadline needs no alarm of its own: it is a number checked on each wake, and a
/// timed-out read returns up to one pump period late. Reading the clock is a
/// kernel call, so it is skipped entirely while no line has a timer armed.
fn tty_expire_timers() {
    let armed = (0..NR_CONS + NR_RS_LINES + NR_PTYS)
        .any(|i| unsafe { (*TTY_TABLE.as_ptr().add(i)).tty_tmr_exp != 0 });
    if armed {
        expire_timers_at(crate::alarm::now());
    }
}

// tty_init — TTY table initialization

/// Initialize the TTY structure and call device initialization routines.
///
/// Must be called once at startup before any TTY operations are performed.
pub fn tty_init(system_hz_val: u32) {
    SYSTEM_HZ.store(system_hz_val, Ordering::Relaxed);

    // Safety: We have exclusive access during initialization.
    let table: &mut [Tty; NR_CONS + NR_RS_LINES + NR_PTYS] = unsafe {
        &mut *TTY_TABLE
            .as_ptr()
            .cast::<[Tty; NR_CONS + NR_RS_LINES + NR_PTYS]>()
    };

    for (s, tp) in table.iter_mut().enumerate() {
        tp.tty_index = s as i32;
        tp.tty_intail = 0;
        tp.tty_inhead = 0;
        tp.tty_min = 1;
        tp.tty_incaller = NONE;
        tp.tty_outcaller = NONE;
        tp.tty_iocaller = NONE;
        tp.tty_termios = Termios::defaults();
        tp.tty_winsize = WinSize::zeroed();

        // Set up default device function pointers.
        tp.tty_icancel_fn = tty_devnop;
        tp.tty_ocancel = tty_devnop;
        tp.tty_ioctl = tty_devnop;
        tp.tty_close = tty_devnop;
        tp.tty_open = tty_devnop;
        tp.tty_line_active = false;

        if s < NR_CONS {
            // Console lines. Input is pulled by do_read via the tty's own
            // read(0) (kernel ser_input ring, burst-safe); the devread hook
            // stays non-blocking (a no-op for v1 — there is no non-blocking
            // fd-0 read for a user process yet, so select on the console is
            // deferred). Wiring the hooks activates the line for line2tty.
            tp.tty_minor = CONS_MINOR + s as u32;
            tp.tty_line_active = true;
            tp.tty_devread = console_read;
            tp.tty_devwrite = console_write;
            tp.tty_echo_fn = console_echo;
            tp.tty_winsize = WinSize::console();
        } else if s < NR_CONS + NR_RS_LINES {
            // RS-232 lines: rs_init will be called by the serial driver.
            tp.tty_minor = RS232_MINOR + s as u32 - NR_CONS as u32;
        } else {
            // PTY slave lines. Input arrives from the master writer
            // (CDEV_WRITE on the pty master) straight through in_process;
            // the devread hook stays a no-op. Output drains into the pty
            // output buffer, which the master reader consumes.
            let idx = s - NR_CONS - NR_RS_LINES;
            tp.tty_minor = TTYPX_MINOR + idx as u32;
            tp.tty_line_active = true;
            tp.tty_devread = pty_slave_read;
            tp.tty_devwrite = pty_slave_write;
            tp.tty_echo_fn = pty_slave_echo;
            tp.tty_icancel_fn = pty_slave_icancel;
            tp.tty_ocancel = pty_slave_ocancel;
            tp.tty_open = pty_slave_open;
            tp.tty_close = pty_slave_close;
            // Safety: exclusive access during init.
            unsafe {
                pty_init(idx);
            }
        }
    }
}

/// Whether this line may take bytes from the kernel serial ring.
///
/// The ring is one stream for the whole machine, and the notification pump runs `handle_events` on
/// every line, so every console line drains it unless one is told not to. The lines that are not the
/// active console keep the default termios, which has `ICANON` and `ECHO` set: a line that takes a
/// burst out of the ring prints what it took and the line the shell is reading never sees those
/// bytes. Measured on x86 with a 240-byte line typed in one write: the console showed the
/// argument's tail (echoed by another console line's discipline), a line break, then the command
/// prefix and the argument's head (echoed by the shell's editor), and the shell never ran it.
fn takes_serial_input(tp: &Tty) -> bool {
    (tp.tty_minor as usize) < NR_CONS && tp.tty_minor == get_console_line()
}

/// Console devread hook — non-blocking input drain.
///
/// Pull the kernel serial ring (`read(0)`, non-blocking: `EAGAIN` means empty)
/// through the line discipline and into this line's input buffer.
///
/// `do_read` blocks on this same ring, but a `select`/`poll` on the console only
/// looks at this line's buffer — so without this pump a selector never observes a
/// typed byte and `readline`'s poll spins forever. This is the console's "input
/// arrived" hook, the counterpart of the pty master's `select_wake`. Wired (rather
/// than `tty_devnop`) so the console line is active for `line2tty`/CDEV requests.
fn console_read(tp: &mut Tty, _try_only: i32) -> i32 {
    #[cfg(target_os = "minix")]
    {
        if !takes_serial_input(tp) {
            return 0;
        }
        loop {
            let mut byte = [0u8; 1];
            let r = minix_rt::read(0, &mut byte);
            if r <= 0 {
                // EAGAIN (ring empty) or an error: nothing more to pull.
                break;
            }
            in_process(tp, &byte);
        }
        in_transfer(tp);
    }
    #[cfg(not(target_os = "minix"))]
    {
        let _ = tp;
    }
    0
}

/// Console devwrite hook — flush inline write data to the serial console, and (on the arch whose
/// display is the host's) to the console's own screen.
///
/// The bytes go through the tty's own `write(1)` (the kernel's direct
/// serial path), which maps LF to CRLF, so the tty's ONLCR handling is not
/// applied again. Keeping the UART write in the kernel preserves the
/// single-writer burst ordering.
///
/// The screen is fed from the same bytes, in the same order, so what the display shows and what
/// the host's terminal pane shows are the same stream: the screen is the console's *own* record of
/// it (M5b, `console.rs`), not a second source of truth.
///
/// A write from a process that is not the one that opened the line on screen starts on a line of
/// its own. The shell's prompt has no terminator (`# `, cursor after it, the editor echoing what
/// is typed), so a program printing while it is up would otherwise continue that line: the
/// console reads `wlpanel: ready pid=# 23`, and `# ` is no longer a prompt to anything watching.
/// The shell's own writes, the prompt and the echo of what is typed, come from one endpoint, so
/// they are untouched; everything else is pushed to the next line.
fn console_write(tp: &mut Tty, _try_only: i32) -> i32 {
    if tp.tty_writecount == 0 {
        return 0;
    }
    let n = tp.tty_writecount;
    if tp.tty_termios.c_oflag & (OPOST | ONLCR) == OPOST | ONLCR {
        // The kernel inserts a CR per LF; track the column so echo tab
        // expansion stays aligned.
        tp.tty_position += tp.tty_writedata[..n]
            .iter()
            .filter(|&&c| c == b'\n')
            .count() as i32;
    }
    let writer = tp.tty_outcaller;
    if starts_its_own_line(tp.tty_line_open, tp.tty_line_writer, writer) {
        console_emit(tp, b"\n");
        tp.tty_position = 0;
        // The line editor watches this: what it was editing is now above the cursor, so it
        // reprints the prompt and the text typed so far.
        tp.tty_line_taken = tp.tty_line_taken.wrapping_add(1);
    }
    console_emit(tp, &tp.tty_writedata[..n]);
    tp.tty_line_open = !tp.tty_writedata[..n].ends_with(b"\n");
    tp.tty_line_writer = writer;
    tp.tty_writeidx = 0;
    tp.tty_writecount = 0;
    tp.tty_outleft = 0;
    tp.tty_outcum = 0;
    tp.tty_outcaller = NONE;
    1
}

/// Whether a write by `writer` has to start a line of its own: the line on screen is still open
/// and somebody else opened it.
fn starts_its_own_line(open: bool, owner: u32, writer: u32) -> bool {
    open && owner != writer
}

/// Put `bytes` on the console, and on the console's screen where the arch has one.
fn console_emit(tp: &Tty, bytes: &[u8]) {
    unsafe { minix_rt::write(1, bytes.as_ptr(), bytes.len()) };
    show_on_screen(tp, bytes);
}

/// Console echo hook — write a single echoed byte to the serial console, and to the screen.
///
/// Uses the tty's own `write(1)` (kernel direct serial path) so echoed
/// bytes interleave correctly with other console output and the kernel's
/// LF→CRLF mapping applies to echoed newlines.
fn console_echo(tp: &mut Tty, c: i32) {
    let byte = (c & 0xFF) as u8;
    console_emit(tp, &[byte]);
    // The echo continues the line the line discipline's writer opened, so only the
    // terminator matters: an echoed newline closes it.
    tp.tty_line_open = byte != b'\n';
}

/// Feed the console's screen the bytes this line just put on the console.
///
/// Three things make this the *active* console's screen and nobody else's: the line has to be a
/// console line at all (a pty slave's output is another window's business), it has to be the one
/// `CONSOLE_LINE` names (`/dev/log` and `/dev/console` resolve to that line, so this is the stream
/// the shell's stdio is on), and it has to be a platform where the console has a screen — the wasm
/// port, where `wserver` composes one and the host's display shows it. On the hardware arches the
/// console's cells are the VGA plane's, and the driver's own `write` puts them there.
#[cfg(target_arch = "wasm32")]
fn show_on_screen(tp: &Tty, bytes: &[u8]) {
    if (tp.tty_minor as usize) >= NR_CONS || tp.tty_minor != get_console_line() {
        return;
    }
    crate::console::output(bytes);
}

#[cfg(not(target_arch = "wasm32"))]
fn show_on_screen(_tp: &Tty, _bytes: &[u8]) {}

// PTY lines — slave hooks and master CDEV handlers
//
// The slave is a normal tty line whose input arrives from the master
// writer and whose output drains into the pty output buffer. The master
// is a separate device (no tty line) whose reads drain that buffer and
// whose writes feed the slave's line discipline.
//
// The port's CDEV protocol is synchronous with a single VFS worker, so
// pty I/O never suspends (EDONTREPLY) — a deferred request would freeze
// VFS (the pty's input arrives via a CDEV_WRITE message VFS itself must
// process). Instead:
// - master reads are non-blocking (EAGAIN when empty); the reader polls;
// - master writes are all-or-nothing per CDEV_WRITE (VFS advances by the
//   full inline chunk regardless of the reply); EAGAIN when the slave
//   input queue cannot take the whole chunk;
// - slave reads return EAGAIN when no complete line is queued; the
//   reader (the shell) retries in user mode (the riscv/aarch64 console
//   pattern) — the scheduler preempts the spin;
// - slave writes return EAGAIN when the pty output buffer is full (the
//   master reader drains it; a 2048-byte buffer rarely fills in
//   interactive use).

/// `PtyHost` for the tty server: wires the pty driver's callbacks to the
/// slave line's line discipline. Output processing is a pass-through — the
/// window-terminal consumer (wterm) parses `\n`/`\t`/`\r` itself, so the
/// console's ONLCR/OXTABS work stays console-only.
impl PtyHost for Tty {
    fn in_process(&mut self, data: &[u8]) -> usize {
        in_process(self, data)
    }

    fn out_process(&mut self, _buf: &[u8], _len: &mut usize, _ocount: &mut usize) {}

    fn sigchar(&mut self, sig: u8, may_flush: bool) {
        sigchar(self, sig, may_flush);
    }

    fn handle_events(&mut self) {
        handle_events(self);
    }

    fn select_wake(&mut self, proc: u32) {
        tty_notify_select(proc);
    }
}

/// PTY index for a pty slave line (derived from the line's minor).
fn pty_slave_idx(tp: &Tty) -> usize {
    (tp.tty_minor - TTYPX_MINOR) as usize
}

/// True for pty slave minors (a normal tty line draining to a pty).
fn is_pty_slave_line(minor: u32) -> bool {
    matches!(minor_to_pty(minor), Some((_, false)))
}

/// Re-evaluate a pty pair's master select interest and notify its waiter if it
/// is now ready.
///
/// Called only *after* the `CDEV_*` request that changed readiness has had its
/// reply sent. The tty is an asynchronous character driver, so VFS is idle in
/// `RECEIVE` while the request is in flight; a notification raised before the
/// blocking reply would resume VFS, which re-asks readiness with a `SENDREC`
/// back to this server while the server is still blocked sending the reply. The
/// two then cross and the tty/VFS pair wedges (seen as `ptytest`'s poll never
/// returning, with the console write that follows stalling mid-line).
fn pty_select_wake(idx: usize) {
    if let Some(slave_tp) = line2tty(TTYPX_MINOR + idx as u32) {
        let pty = unsafe { pty_by_index(idx) };
        pty.select_retry(slave_tp);
    }
}

/// PTY slave devread — no-op. Input arrives from the master writer
/// straight through in_process; there is no device to poll.
fn pty_slave_read(_tp: &mut Tty, _try_only: i32) -> i32 {
    0
}

/// PTY slave devwrite — drain inline write data into the pty output
/// buffer. All-or-nothing: when the buffer cannot take the whole chunk,
/// leave `tty_outleft` set so do_write reports EAGAIN (the reader drains
/// the buffer and the writer retries).
fn pty_slave_write(tp: &mut Tty, _try_only: i32) -> i32 {
    if tp.tty_writecount == 0 {
        return 0;
    }
    let idx = pty_slave_idx(tp);
    let n = tp.tty_writecount;
    let pty = unsafe { pty_by_index(idx) };
    if TTY_OUT_BYTES - pty.output_count() < n {
        return 0;
    }
    let mut data = [0u8; 8];
    data[..n].copy_from_slice(&tp.tty_writedata[..n]);
    pty.slave_write(false, &data[..n], tp);
    tp.tty_writeidx = 0;
    tp.tty_writecount = 0;
    tp.tty_outleft = 0;
    tp.tty_outcum += n;
    tp.tty_outcaller = NONE;
    1
}

/// PTY slave echo hook — push an echoed byte into the pty output buffer
/// so the master reader (wterm) renders it.
fn pty_slave_echo(tp: &mut Tty, c: i32) {
    let idx = pty_slave_idx(tp);
    let pty = unsafe { pty_by_index(idx) };
    pty.slave_echo((c & 0xFF) as u8, tp);
}

/// PTY slave icancel hook.
fn pty_slave_icancel(tp: &mut Tty, _try_only: i32) -> i32 {
    let pty = unsafe { pty_by_index(pty_slave_idx(tp)) };
    pty.slave_icancel();
    0
}

/// PTY slave ocancel hook.
fn pty_slave_ocancel(tp: &mut Tty, _try_only: i32) -> i32 {
    let pty = unsafe { pty_by_index(pty_slave_idx(tp)) };
    pty.slave_ocancel();
    0
}

/// PTY slave open hook — mark the pty's slave side active.
fn pty_slave_open(tp: &mut Tty, _try_only: i32) -> i32 {
    let pty = unsafe { pty_by_index(pty_slave_idx(tp)) };
    pty.slave_open();
    0
}

/// PTY slave close hook — mark the pty's slave side closed.
fn pty_slave_close(tp: &mut Tty, _try_only: i32) -> i32 {
    let pty = unsafe { pty_by_index(pty_slave_idx(tp)) };
    pty.slave_close();
    // The slave going away makes its master readable (EOF); the server retries
    // the pty select after this close's reply is sent (`pty_select_wake`), so the
    // wake cannot cross that reply.
    0
}

/// PTY slave read — non-blocking: EAGAIN when no complete line is queued
/// (see the section header: the single-worker VFS cannot hold a suspended
/// read while the master write that feeds it waits on VFS). The reader
/// retries in user mode.
fn do_read_pty_slave(minor: u32, user_endpt: i32, size: usize, flags: i32, id: u32) -> i32 {
    let tp = match line2tty(minor) {
        Some(tp) => tp,
        None => return ENXIO,
    };

    if tp.tty_incaller != NONE || tp.tty_inleft > 0 {
        return EIO;
    }
    if size == 0 {
        return EINVAL;
    }

    tp.tty_incaller = user_endpt as u32;
    tp.tty_inid = id;
    tp.tty_inleft = size;
    tp.tty_read_intr = false;

    in_transfer(tp);
    if tp.tty_inleft == 0 {
        // A complete line was queued — reply synchronously.
        return finish_read(tp);
    }

    // No line yet: release the read state and report EAGAIN.
    tp.tty_inleft = 0;
    tp.tty_incum = 0;
    tp.tty_incaller = NONE;
    tp.tty_read_intr = false;
    let _ = flags;
    EAGAIN
}

/// Master write — feed the slave line's input queue. All-or-nothing per
/// inline chunk (VFS advances by the full chunk regardless of the reply):
/// EAGAIN when the queue cannot take the whole chunk.
fn pty_master_write(idx: usize, data: &[u8]) -> i32 {
    let slave_tp = match line2tty(TTYPX_MINOR + idx as u32) {
        Some(tp) => tp,
        None => return ENXIO,
    };
    let free = TTY_IN_BYTES - slave_tp.tty_incount as usize;
    if free < data.len() {
        return EAGAIN;
    }
    in_process(slave_tp, data);
    in_transfer(slave_tp);
    data.len() as i32
}

/// Master read — drain the pty output buffer inline. Non-blocking:
/// EAGAIN when empty (the reader polls), 0 (EOF) when the slave is
/// closed and drained.
fn pty_master_read(idx: usize, out: &mut [u8]) -> i32 {
    let pty = unsafe { pty_by_index(idx) };
    match pty.master_read_inline(out) {
        Ok(Some(n)) => n as i32,
        Ok(None) => EAGAIN,
        Err(_) => EIO,
    }
}

// Character driver interface stubs
//
// These depend on the chardriver framework (Phase 13).
// They are provided as stubs matching the original C signatures.

// Placeholder types for chardriver framework (not yet defined).
type DevMinor = u32;
type Endpoint = i32;
type CpGrantId = u32;
type CDevId = u32;
type Position = u64;

/// do_open — open a TTY line.
///
/// Makes the TTY the caller's controlling TTY unless NOCTTY is set or the
/// device is the log device.
pub fn do_open(minor: DevMinor, access: i32, user_endpt: Endpoint) -> i32 {
    // PTY master: no controlling-tty semantics; just mark the master open.
    if let Some((idx, true)) = minor_to_pty(minor) {
        let pty = unsafe { pty_by_index(idx) };
        return match pty.master_open() {
            Ok(()) => OK,
            Err(drivers::DriverError::Busy) => BUSY,
            Err(drivers::DriverError::NotFound) => ENXIO,
            Err(_) => EIO,
        };
    }

    let tp = match line2tty(minor) {
        Some(tp) => tp,
        None => return ENXIO,
    };

    let is_log = minor == LOG_MINOR;
    if is_log && {
        // Check if console line via line2tty logic
        let line = CONSOLE_LINE.load(Ordering::Relaxed);
        (line as usize) < NR_CONS
    } {
        // The log device is a write-only diagnostics device.
        if access & CDEV_R_BIT != 0 {
            return EACCES;
        }
    } else {
        if access & CDEV_NOCTTY == 0 {
            tp.tty_pgrp = user_endpt as u32;
            tp.tty_openct += 1;
            if tp.tty_openct == 1 {
                // Tell the device that the tty is opened.
                (tp.tty_open)(tp, 0);
            }
            return CDEV_CTTY;
        }
        tp.tty_openct += 1;
        if tp.tty_openct == 1 {
            (tp.tty_open)(tp, 0);
        }
    }

    OK
}

/// do_close — close a TTY line.
pub fn do_close(minor: DevMinor) -> i32 {
    // PTY master close: signal SIGHUP to the slave when it is still open.
    if let Some((idx, true)) = minor_to_pty(minor) {
        let pty = unsafe { pty_by_index(idx) };
        if let Some(slave_tp) = line2tty(TTYPX_MINOR + idx as u32) {
            pty.master_close(slave_tp);
        } else {
            pty.reset();
        }
        return OK;
    }

    let tp = match line2tty(minor) {
        Some(tp) => tp,
        None => return ENXIO,
    };

    let is_log = minor == LOG_MINOR;
    if (is_log && (CONSOLE_LINE.load(Ordering::Relaxed) as usize) < NR_CONS) || tp.tty_openct == 0 {
        return OK;
    }

    tp.tty_openct -= 1;
    if tp.tty_openct == 0 {
        tp.tty_pgrp = 0;
        tty_icancel(tp);
        (tp.tty_ocancel)(tp, 0);
        (tp.tty_close)(tp, 0);
        tp.tty_termios = Termios::defaults();
        tp.tty_winsize = if isconsole(tp) {
            WinSize::console()
        } else {
            WinSize::zeroed()
        };
        setattr(tp);
    }

    OK
}

/// Complete a pending read: return the accumulated byte count, or EINTR if
/// `sigchar` released the read. Clears the read state either way.
fn finish_read(tp: &mut Tty) -> i32 {
    let r = if tp.tty_read_intr {
        tp.tty_read_intr = false;
        EINTR
    } else {
        let r = tp.tty_incum as i32;
        tp.tty_incum = 0;
        r
    };
    tp.tty_incaller = NONE;
    r
}

/// do_read — read from a TTY line.
///
/// Console input comes from the tty's own `read(0)` (the kernel serial
/// ring, burst-safe) rather than the UART directly, so the tty never
/// competes with the kernel's serial ISR. The read blocks until the
/// requested data is available (canonical: a line break; raw: enough
/// bytes); `sigchar` releases it with EINTR when it signals the reader.
pub fn do_read(
    minor: DevMinor,
    _position: Position,
    user_endpt: Endpoint,
    reply_ep: Endpoint,
    size: usize,
    flags: i32,
    id: CDevId,
) -> i32 {
    // PTY slave reads are non-blocking (EAGAIN when no line is queued) —
    // see the pty section header: a suspended read would freeze VFS.
    if let Some((_, false)) = minor_to_pty(minor) {
        // The pty path answers synchronously from its caller; the reply
        // endpoint is not needed here.
        let _ = reply_ep;
        return do_read_pty_slave(minor, user_endpt, size, flags, id);
    }

    let tp = match line2tty(minor) {
        Some(tp) => tp,
        None => return ENXIO,
    };

    // Check if there is already a process hanging in a read.
    if tp.tty_incaller != NONE || tp.tty_inleft > 0 {
        return EIO;
    }
    if size == 0 {
        return EINVAL;
    }

    // tty_incaller is the USER process (what `sigchar` targets); the reply goes
    // to the message sender, VFS, which `in_transfer` answers when the read is
    // satisfied.
    tp.tty_incaller = user_endpt as u32;
    tp.tty_inid = id;
    tp.tty_inreply = reply_ep as u32;
    tp.tty_insuspended = true;
    tp.tty_inleft = size;
    tp.tty_read_intr = false;

    if tp.tty_termios.c_lflag & ICANON == 0 && tp.tty_termios.c_cc[VTIME] > 0 {
        if tp.tty_termios.c_cc[VMIN] == 0 {
            // MIN & TIME specify a read timer.
            settimer(tp, true);
            tp.tty_min = 1;
        } else {
            // MIN & TIME specify an inter-byte timer.
            if tp.tty_eotct == 0 {
                settimer(tp, false);
                tp.tty_min = tp.tty_termios.c_cc[VMIN] as i32;
            }
        }
    }

    // Anything waiting in the input buffer? Clear it out...
    in_transfer(tp);
    // ...then go back for more.
    handle_events(tp);
    if tp.tty_inleft == 0 {
        // `in_transfer` already answered the suspended read.
        return EDONTREPLY;
    }

    // There were no bytes in the input queue available.
    if flags & CDEV_NONBLOCK != 0 {
        tty_icancel(tp);
        let r = if tp.tty_incum > 0 {
            tp.tty_incum as i32
        } else {
            EAGAIN
        };
        tp.tty_inleft = 0;
        tp.tty_incum = 0;
        tp.tty_incaller = NONE;
        tp.tty_inreply = NONE;
        tp.tty_insuspended = false;
        tp.tty_read_intr = false;
        return r;
    }

    // Suspend the caller. The read waits in the line's state and the console's
    // input pump (`handle_events` -> `console_read` -> `in_transfer`) answers it
    // when a byte arrives. C `tty.c` `do_read` returns `EDONTREPLY` here; the
    // port used to busy-spin the whole tty server on this, which starved VFS and
    // froze the console whenever input stopped (the gltriangle wedge).
    //
    // That freeze is the hardware arches', where a boot server is scheduled
    // without preemption and the spin never gives the CPU up. On wasm the spin
    // *does* yield (the host reschedules at a `thread_yield`), and this target
    // has no clock to fire the `SYS_SETALARM` that drives the pump, so a
    // suspended read there would never be woken. Poll the ring on wasm, where it
    // is the only thing that pulls console input.
    #[cfg(target_arch = "wasm32")]
    {
        loop {
            let mut byte = [0u8; 1];
            let r = minix_rt::read(0, &mut byte);
            if r == EAGAIN as i64 {
                // The held read gives up when its MIN/TIME deadline passes; there
                // is no pump alarm on this target to fire it. The clock is a kernel
                // call and this loop is the idle path, so it is read only while a
                // deadline is armed: the wasm harness budgets the syscalls a busy
                // desktop costs, and an unconditional read here paid for one on
                // every empty poll (measured: 300 per pointer record, against 25).
                if tp.tty_tmr_exp != 0 && expire_timer_at(tp, crate::alarm::now()) {
                    handle_events(tp);
                    if tp.tty_inleft == 0 {
                        return EDONTREPLY;
                    }
                }
                // Yield the CPU: marks us PREEMPTED, the syscall-return path
                // re-enqueues at the tail and picks the next runnable server.
                minix_rt::thread_yield();
                continue;
            }
            if r <= 0 {
                // The serial-ring path always delivers a byte; a failure here
                // means the console is gone — release the caller.
                tp.tty_inleft = 0;
                tp.tty_incum = 0;
                tp.tty_incaller = NONE;
                tp.tty_inreply = NONE;
                tp.tty_insuspended = false;
                tp.tty_read_intr = false;
                return EIO;
            }
            in_process(tp, &byte);
            in_transfer(tp);
            if tp.tty_inleft == 0 {
                // `in_transfer` already answered the suspended read.
                return EDONTREPLY;
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        EDONTREPLY
    }
}

/// do_write — write to a TTY line.
///
/// `reply_to` is who to answer (VFS); `user` is the process that wrote, which VFS sends in
/// `m2_i3` and matches the reply by. The tty keeps them apart because they mean different
/// things: the reply goes to VFS, and the console line belongs to the process.
#[allow(clippy::too_many_arguments)]
pub fn do_write(
    minor: DevMinor,
    _position: Position,
    reply_to: Endpoint,
    user: Endpoint,
    size: usize,
    flags: i32,
    id: CDevId,
) -> i32 {
    let tp = match line2tty(minor) {
        Some(tp) => tp,
        None => return ENXIO,
    };

    // Check if there is already a process hanging in a write.
    if tp.tty_outcaller != NONE || tp.tty_outleft > 0 {
        return EIO;
    }
    if size == 0 {
        return EINVAL;
    }

    // Copy message parameters to the tty structure.
    tp.tty_outcaller = user as u32;
    tp.tty_outid = id;
    tp.tty_outreply = reply_to as u32;
    tp.tty_outreply_n = size;
    tp.tty_outsuspended = true;
    tp.tty_outleft = size;

    // Try to write.
    handle_events(tp);
    if tp.tty_outleft == 0 {
        // Completed; `handle_events` sent the reply (already done).
        return EDONTREPLY;
    }

    // None or not all the bytes could be written. For pty slave lines a
    // full output buffer reports EAGAIN (the master reader drains it; a
    // suspended write would freeze VFS's single worker).
    if tp.tty_outleft != 0 && is_pty_slave_line(minor) {
        tp.tty_outleft = 0;
        tp.tty_outcum = 0;
        tp.tty_outcaller = NONE;
        tp.tty_outreply = NONE;
        tp.tty_outreply_n = 0;
        tp.tty_outsuspended = false;
        return EAGAIN;
    }

    if flags & CDEV_NONBLOCK != 0 {
        let r = if tp.tty_outcum > 0 {
            tp.tty_outcum as i32
        } else {
            EAGAIN
        };
        tp.tty_outleft = 0;
        tp.tty_outcum = 0;
        tp.tty_outcaller = NONE;
        tp.tty_outreply = NONE;
        tp.tty_outreply_n = 0;
        tp.tty_outsuspended = false;
        return r;
    }

    if tp.tty_select_ops != 0 {
        select_retry(tp);
    }

    EDONTREPLY // suspend the caller
}

/// do_ioctl — perform an IOCTL on a TTY line.
///
/// `endpt` is the message sender (VFS) whose grant table holds the magic
/// grant over the caller's ioctl arg buffer; `grant` is that grant id
/// (GRANT_INVALID for no-arg ioctls). `user_endpt` is the real caller
/// (needed by TIOCSCTTY). All arg bytes move through `sys_safecopyto/from`
/// so arbitrarily large structs (termios, 44 bytes) round-trip.
pub fn do_ioctl(
    minor: DevMinor,
    request: u32,
    endpt: Endpoint,
    grant: CpGrantId,
    flags: i32,
    user_endpt: Endpoint,
    _id: CDevId,
) -> i32 {
    // PTY master ioctls: only window-size ioctls are meaningful — they
    // apply to the slave line (the master is the controlling side; wterm
    // reports the terminal size this way). Everything else: ENOTTY.
    if let Some((idx, true)) = minor_to_pty(minor) {
        if request != TIOCGWINSZ && request != TIOCSWINSZ {
            return ENOTTY;
        }
        let slave_tp = match line2tty(TTYPX_MINOR + idx as u32) {
            Some(tp) => tp,
            None => return ENXIO,
        };
        match request {
            TIOCGWINSZ => {
                return sys_safecopyto(endpt, grant, 0, as_bytes(&slave_tp.tty_winsize));
            }
            TIOCSWINSZ => {
                let mut new_size = slave_tp.tty_winsize;
                let r = sys_safecopyfrom(endpt, grant, 0, as_bytes_mut(&mut new_size));
                if r == OK {
                    slave_tp.tty_winsize = new_size;
                    sigchar(slave_tp, SIGWINCH, false);
                }
                return r;
            }
            _ => return ENOTTY,
        }
    }

    let tp = match line2tty(minor) {
        Some(tp) => tp,
        None => return ENXIO,
    };

    let mut r = OK;

    match request {
        TIOCGETA => {
            // Copy the current termios attributes to the caller.
            r = sys_safecopyto(endpt, grant, 0, as_bytes(&tp.tty_termios));
        }
        TIOCSETAW | TIOCSETAF | TIOCDRAIN => {
            if tp.tty_outleft > 0 {
                if flags & CDEV_NONBLOCK != 0 {
                    return EAGAIN;
                }
                // Wait for all ongoing output processing to finish; the
                // termios copy happens in dev_ioctl when the drain ends.
                // `tty_iocaller` is the sender to answer (VFS) and `tty_ioid`
                // is the caller it names, which is how VFS matches the reply.
                tp.tty_iocaller = endpt as u32;
                tp.tty_ioid = user_endpt as u32;
                tp.tty_ioreq = request;
                tp.tty_iogrant = grant;
                return EDONTREPLY;
            }
            if request != TIOCDRAIN {
                if request == TIOCSETAF {
                    tty_icancel(tp);
                }
                // TIOCSETAW/TIOCSETAF: pull the new termios through the grant.
                let mut new_termios = tp.tty_termios;
                r = sys_safecopyfrom(endpt, grant, 0, as_bytes_mut(&mut new_termios));
                if r == OK {
                    tp.tty_termios = new_termios;
                    setattr(tp);
                }
            }
        }
        TIOCSETA => {
            // Set the termios attributes.
            let mut new_termios = tp.tty_termios;
            r = sys_safecopyfrom(endpt, grant, 0, as_bytes_mut(&mut new_termios));
            if r == OK {
                tp.tty_termios = new_termios;
                setattr(tp);
            }
        }
        TIOCFLUSH => {
            let mut flush_flags = 0i32;
            r = sys_safecopyfrom(endpt, grant, 0, as_bytes_mut(&mut flush_flags));
            if r == OK {
                if flush_flags & FREAD != 0 {
                    tty_icancel(tp);
                }
                if flush_flags & FWRITE != 0 {
                    (tp.tty_ocancel)(tp, 0);
                }
            }
        }
        TIOCSTART => {
            tp.tty_inhibited = 0;
            tp.tty_events = 1;
        }
        TIOCSTOP => {
            tp.tty_inhibited = 1;
            tp.tty_events = 1;
        }
        TIOCSBRK => {
            if tp.tty_break_on as usize != tty_devnop as *const () as usize {
                (tp.tty_break_on)(tp, 0);
            }
        }
        TIOCCBRK => {
            if tp.tty_break_off as usize != tty_devnop as *const () as usize {
                (tp.tty_break_off)(tp, 0);
            }
        }
        TIOCGWINSZ => {
            // Copy the window size to the caller.
            r = sys_safecopyto(endpt, grant, 0, as_bytes(&tp.tty_winsize));
        }
        TIOCSWINSZ => {
            // Pull the window size from the caller and signal the pgrp.
            let mut new_size = tp.tty_winsize;
            r = sys_safecopyfrom(endpt, grant, 0, as_bytes_mut(&mut new_size));
            if r == OK {
                tp.tty_winsize = new_size;
                sigchar(tp, SIGWINCH, false);
            }
        }
        TIOCGETD => {
            let buf = TTYDISC.to_ne_bytes();
            r = sys_safecopyto(endpt, grant, 0, &buf);
        }
        TIOCSETD => {
            // Only the default discipline is supported.
            r = ENOTTY;
        }
        TIOCGLINED => {
            r = sys_safecopyto(endpt, grant, 0, &LINED_NAME);
        }
        TIOCGQSIZE => {
            let buf = (TTY_IN_BYTES as i32).to_ne_bytes();
            r = sys_safecopyto(endpt, grant, 0, &buf);
        }
        TIOCSCTTY => {
            // Process sets this tty as its controlling tty.
            tp.tty_pgrp = user_endpt as u32;
        }
        TIOCGPGRP | TIOCSPGRP => {}
        TIOCGTAKEN => {
            r = sys_safecopyto(endpt, grant, 0, &tp.tty_line_taken.to_ne_bytes());
        }
        _ => {
            r = ENOTTY;
        }
    }

    r
}

/// do_cancel — cancel a suspended I/O request.
pub fn do_cancel(minor: DevMinor, endpt: Endpoint, id: CDevId) -> i32 {
    // PTY master: cancel a pending master I/O request, if any.
    if let Some((idx, true)) = minor_to_pty(minor) {
        let pty = unsafe { pty_by_index(idx) };
        return match pty.master_cancel(endpt as u32, id) {
            Some(n) => n as i32,
            None => EAGAIN,
        };
    }

    let tp = match line2tty(minor) {
        Some(tp) => tp,
        None => return ENXIO,
    };

    let mut r = EDONTREPLY;

    if tp.tty_inleft != 0 && endpt as u32 == tp.tty_incaller && id == tp.tty_inid {
        // Process was reading when killed. Clean up input.
        tty_icancel(tp);
        r = if tp.tty_incum > 0 {
            tp.tty_incum as i32
        } else {
            EAGAIN
        };
        tp.tty_inleft = 0;
        tp.tty_incum = 0;
        tp.tty_incaller = NONE;
    } else if tp.tty_outleft != 0 && endpt as u32 == tp.tty_outcaller && id == tp.tty_outid {
        // Process was writing when killed. Clean up output.
        r = if tp.tty_outcum > 0 {
            tp.tty_outcum as i32
        } else {
            EAGAIN
        };
        tp.tty_outleft = 0;
        tp.tty_outcum = 0;
        tp.tty_outcaller = NONE;
    } else if tp.tty_ioreq != 0 && endpt as u32 == tp.tty_iocaller && id == tp.tty_ioid {
        // Process was waiting for output to drain.
        r = EINTR;
        tp.tty_ioreq = 0;
        tp.tty_iocaller = NONE;
    }

    if r != EDONTREPLY {
        tp.tty_events = 1;
    }

    r
}

/// do_select — select/poll on a TTY line.
pub fn do_select(minor: DevMinor, mut ops: u32, endpt: Endpoint) -> i32 {
    // PTY master: evaluate select against the output buffer.
    if let Some((idx, true)) = minor_to_pty(minor) {
        let pty = unsafe { pty_by_index(idx) };
        let watch = ops & CDEV_NOTIFY;
        ops &= CDEV_OP_RD | CDEV_OP_WR | CDEV_OP_ERR;
        let ready = pty.select_try(ops);
        let remaining = ops & !ready;
        if remaining != 0 && watch != 0 {
            pty.master_select(remaining, true, endpt as u32);
        }
        return ready as i32;
    }

    let tp = match line2tty(minor) {
        Some(tp) => tp,
        None => return ENXIO,
    };

    // The console's bytes sit in the kernel serial ring until something pumps
    // them; pump here too so a poll observes a typed byte. (A pty slave's input
    // arrives by message instead, and its `pty_slave_read` is a no-op.)
    if isconsole(tp) {
        (tp.tty_devread)(tp, 0);
    }

    let watch = ops & CDEV_NOTIFY;
    ops &= CDEV_OP_RD | CDEV_OP_WR | CDEV_OP_ERR;

    let ready_ops = select_try(tp, ops);

    ops &= !ready_ops;
    if ops != 0 && watch != 0 {
        // Translated minor numbers are a problem with late select replies.
        if tp.tty_select_ops != 0 && tp.tty_select_minor != minor {
            // TODO: Phase 13 — print warning
            return EBADF;
        }
        tp.tty_select_ops |= ops;
        tp.tty_select_proc = endpt as u32;
        tp.tty_select_minor = minor;
    }

    ready_ops as i32
}

// Chardriver primitives (Phase 13 replacements)

/// Build a SYS_SAFECOPYFROM/TO message for the given parameters.
///
/// Both kernel calls share the layout: granter @ 8, grant id @ 12, offset
/// @ 16, address @ 24, byte count @ 32 (matches the kernel's
/// `do_safecopy_to`/`do_safecopy_from`).
fn build_safecopy_msg(granter: i32, grant_id: u32, offset: u64, addr: u64, len: usize) -> [u8; 64] {
    let mut kmsg = [0u8; 64];
    kmsg[8..12].copy_from_slice(&granter.to_ne_bytes());
    kmsg[12..16].copy_from_slice(&(grant_id as i32).to_ne_bytes());
    kmsg[16..24].copy_from_slice(&offset.to_ne_bytes());
    kmsg[24..32].copy_from_slice(&addr.to_ne_bytes());
    kmsg[32..40].copy_from_slice(&(len as u64).to_ne_bytes());
    kmsg
}

/// Copy `dst.len()` bytes from the grant `grant_id` (granted by `granter`)
/// into `dst` via `SYS_SAFECOPYFROM`. Used to read ioctl args from the
/// caller's buffer.
pub fn sys_safecopyfrom(granter: i32, grant_id: u32, offset: u64, dst: &mut [u8]) -> i32 {
    #[cfg(target_os = "minix")]
    {
        let mut kmsg = build_safecopy_msg(
            granter,
            grant_id,
            offset,
            dst.as_mut_ptr() as u64,
            dst.len(),
        );
        minix_rt::kernel_call(31, &mut kmsg) // SYS_SAFECOPYFROM
    }
    // Host: no kernel grant table (SYS_SAFECOPY is a raw syscall). The
    // tty tests observe ioctl arg round-trips through HOST_GRANT_BUF.
    #[cfg(not(target_os = "minix"))]
    {
        let _ = (granter, grant_id);
        host_grant_copy_from(offset, dst)
    }
}

/// Copy `src` into the grant `grant_id` (granted by `granter`) via
/// `SYS_SAFECOPYTO`. Used to write ioctl results to the caller's buffer.
pub fn sys_safecopyto(granter: i32, grant_id: u32, offset: u64, src: &[u8]) -> i32 {
    #[cfg(target_os = "minix")]
    {
        let mut kmsg =
            build_safecopy_msg(granter, grant_id, offset, src.as_ptr() as u64, src.len());
        minix_rt::kernel_call(32, &mut kmsg) // SYS_SAFECOPYTO
    }
    #[cfg(not(target_os = "minix"))]
    {
        let _ = (granter, grant_id);
        host_grant_copy_to(offset, src)
    }
}

/// Host-side stand-in for the kernel grant copy: a scratch buffer the tty
/// tests read/write through `sys_safecopyto/from` (the tty server only
/// runs on the minix target, so production host builds never reach it).
#[cfg(not(target_os = "minix"))]
static HOST_GRANT_BUF: HostGrantBuf = HostGrantBuf(UnsafeCell::new([0u8; 512]));

#[cfg(not(target_os = "minix"))]
struct HostGrantBuf(UnsafeCell<[u8; 512]>);
#[cfg(not(target_os = "minix"))]
unsafe impl Sync for HostGrantBuf {}
#[cfg(not(target_os = "minix"))]
impl HostGrantBuf {
    fn get(&self) -> *mut [u8; 512] {
        self.0.get()
    }
}

/// Host copy of the grant's contents into `dst` (SYS_SAFECOPYFROM stand-in).
#[cfg(not(target_os = "minix"))]
fn host_grant_copy_from(offset: u64, dst: &mut [u8]) -> i32 {
    let buf = unsafe { &mut *HOST_GRANT_BUF.get() };
    let start = offset as usize;
    if start + dst.len() > buf.len() {
        return -14; // EFAULT
    }
    dst.copy_from_slice(&buf[start..start + dst.len()]);
    0
}

/// Host copy of `src` into the grant (SYS_SAFECOPYTO stand-in).
#[cfg(not(target_os = "minix"))]
fn host_grant_copy_to(offset: u64, src: &[u8]) -> i32 {
    let buf = unsafe { &mut *HOST_GRANT_BUF.get() };
    let start = offset as usize;
    if start + src.len() > buf.len() {
        return -14; // EFAULT
    }
    buf[start..start + src.len()].copy_from_slice(src);
    0
}

/// View a value as its raw bytes (for grant copies of ioctl structs).
fn as_bytes<T>(v: &T) -> &[u8] {
    // SAFETY: the slice covers exactly the value's storage.
    unsafe { core::slice::from_raw_parts((v as *const T) as *const u8, core::mem::size_of::<T>()) }
}

/// Mutable byte view of a value (for grant copies into ioctl structs).
fn as_bytes_mut<T>(v: &mut T) -> &mut [u8] {
    // SAFETY: the slice covers exactly the value's storage.
    unsafe { core::slice::from_raw_parts_mut((v as *mut T) as *mut u8, core::mem::size_of::<T>()) }
}

/// Send a task reply to VFS without blocking (C `chardriver_reply_task`'s
/// `asynsend3`).
///
/// The tty is an asynchronous cdev: VFS hands a read/write/ioctl over and keeps
/// running, so it can be inside a `SENDREC` to this server (a poll's
/// `CDEV_SELECT`) when the reply is ready. A blocking `SEND` then crosses that
/// sendrec and wedges both processes. An asynchronous send is queued, and the
/// kernel skips it while the destination is `SENDING`, so it is delivered once
/// VFS is back in its own receive loop, and cannot be mistaken for the select
/// reply, which is sent directly because VFS is waiting for it.
fn async_task_reply(endpt: i32, reply: &mut arch_common::ipc::Message) {
    let r = unsafe {
        minix_rt::asynsend3(
            endpt,
            reply as *const arch_common::ipc::Message as *const u8,
            arch_common::ipc::AMF_NOREPLY,
        )
    };
    if r < 0 {
        // The 2*_NR_PROCS-slot table is full: fall back to a direct send rather
        // than drop the reply and strand the caller.
        let _ = unsafe {
            minix_rt::syscall2(
                minix_rt::SEND_CALL,
                endpt as u64,
                reply as *mut arch_common::ipc::Message as u64,
            )
        };
    }
}

/// `chardriver_reply_task`, carrying a read's bytes inline.
///
/// A suspended read is answered this way: VFS handed the request over without
/// waiting, so it routes the reply through `cdev_reply` and needs the data with
/// it (status @ payload 0, caller endpoint @ payload 4, data @ payload 8).
pub fn chardriver_reply_task_data(endpt: i32, id: u32, status: i32, data: &[u8]) -> i32 {
    let mut reply = arch_common::ipc::Message {
        m_source: 0,
        m_type: arch_common::com::CDEV_REPLY as i32,
        m_payload: unsafe { core::mem::zeroed() },
    };
    unsafe {
        reply.m_payload.m2.m2i1 = status;
        reply.m_payload.m2.m2i2 = id as i32;
    }
    let n = data.len().min(CDEV_REPLY_DATA_MAX);
    unsafe {
        reply.m_payload.raw[8..8 + n].copy_from_slice(&data[..n]);
    }
    async_task_reply(endpt, &mut reply);
    0
}

/// Reply to a suspended read/write/ioctl request (`CDEV_REPLY`).
///
/// Message layout matches the C `m_lchardriver_vfs_reply`: status at
/// payload offset 0, request id at payload offset 4.
pub fn chardriver_reply_task(endpt: i32, id: u32, status: i32) -> i32 {
    let mut reply = arch_common::ipc::Message {
        m_source: 0,
        m_type: arch_common::com::CDEV_REPLY as i32,
        m_payload: unsafe { core::mem::zeroed() },
    };
    unsafe {
        reply.m_payload.m2.m2i1 = status;
        reply.m_payload.m2.m2i2 = id as i32;
    }
    async_task_reply(endpt, &mut reply);
    0
}

/// Tell the process waiting on this line (VFS) to re-ask it, instead of pushing
/// a `CDEV_SEL2_REPLY` at it the way C's `chardriver_reply_select` does.
///
/// VFS's `cdev_reply` still *consumes* such a reply, but a push cannot be relied
/// on: `SENDNB` only lands while VFS is blocked in `RECEIVE`, so a report raised
/// while VFS is busy is refused (`ENOTREADY`) and lost — measured on the socket
/// path in `KNOWN_ISSUES` 36, and the same window exists here. A *notification*
/// is remembered by the kernel for a destination that is not receiving and handed
/// over on its next `RECEIVE`; VFS then re-asks every suspended wait, and the
/// re-ask recomputes readiness through `do_select`, so the notification carries
/// nothing — only `tty_select_proc` has to be right.
fn tty_notify_select(endpt: u32) {
    #[cfg(target_os = "minix")]
    {
        let ep = endpt as i32;
        if ep >= 0 {
            let mut buf = [0u8; 8];
            unsafe {
                minix_rt::syscall2(minix_rt::NOTIFY_CALL, ep as u64, buf.as_mut_ptr() as u64);
            }
        }
    }
    #[cfg(not(target_os = "minix"))]
    {
        let _ = endpt;
    }
}

// Server main loop stub

/// Re-arm the console input-pump timer (`SYS_SETALARM`, kernel call 24).
///
/// The console's bytes wait in the kernel serial ring until something pulls
/// them; a suspended read no longer busy-pulls it (that spin is what wedged
/// VFS), so the server wakes on a short timer, pumps in `handle_events`
/// (`console_read`), and arms the timer again. Same shape as the input server's
/// `SYS_SETALARM` poll.
fn arm_console_pump() {
    #[cfg(target_os = "minix")]
    {
        let mut msg = [0u8; 64];
        msg[8..16].copy_from_slice(&2u64.to_ne_bytes()); // exp_time: 2 ticks
        msg[24..28].copy_from_slice(&0i32.to_ne_bytes()); // relative
        let _ = minix_rt::kernel_call(24, &mut msg);
    }
}

/// Main loop for the TTY server.
///
/// Receives messages, dispatches character driver requests, handles
/// notifications (clock, hardware interrupts), and processes TTY events.
pub fn tty_server_main() {
    tty_init(100);

    // The console's screen (M5b): the cells this line's output lands in, shown by `wserver`.
    // Created before anything else so the first console write has a window to go to — the retry
    // loop below can block for a while, and the console's own boot line should not have to wait for
    // devman. A failure is reported rather than swallowed: the console keeps its cells either way,
    // they are just shown nowhere, and a silently window-less console is the bug this reports.
    #[cfg(target_arch = "wasm32")]
    if crate::console::attach() < 0 {
        let msg = b"tty: no window server, console not shown\n";
        unsafe { minix_rt::write(2, msg.as_ptr(), msg.len()) };
    }

    // Register the console with devman so /devices shows the tty device.
    // devman's device tree is initialized when VFS mounts it, which can
    // land after tty starts (VFS blocks on MFS's readsuper first), so an
    // ADD sent at init races the mount: retry while devman reports the
    // tree not ready (errno 19 = ENODEV, returned as a positive MinixErr).
    // Each attempt blocks until devman replies, letting the scheduler
    // progress VFS's mount between attempts.
    let mut retries = 0usize;
    loop {
        match minix_util::devman::devman_add_device("tty0", 0) {
            Ok(_) => break,
            Err(e) if e.0 == 19 && retries < 100 => retries += 1,
            Err(_) => break,
        }
    }

    arm_console_pump();

    loop {
        let mut msg = arch_common::ipc::Message {
            m_source: 0,
            m_type: 0,
            m_payload: unsafe { core::mem::zeroed() },
        };

        // Receive a message from any sender.
        // syscall2(RECEIVE_CALL=47, src=ANY, msg_ptr) → sender endpoint
        let src = unsafe {
            minix_rt::syscall2(
                minix_rt::RECEIVE_CALL,
                ANY as u64,
                &mut msg as *mut arch_common::ipc::Message as u64,
            )
        };
        if src < 0 {
            continue;
        }
        let src_ep = src as i32;
        let call_type = msg.m_type as u32;

        // Check for kernel notifications (NOTIFY_MESSAGE = 0x1000).
        let is_notify = (msg.m_type as u32).wrapping_sub(arch_common::com::NOTIFY_MESSAGE) < 0x100;
        if is_notify {
            // A read timer whose deadline has passed forces its read to complete.
            // C's main loop runs `expire_timers(timestamp)` on a CLOCK notification
            // before handling events.
            tty_expire_timers();
            // Handle events on all TTY lines (including the pty slaves).
            for i in 0..NR_CONS + NR_RS_LINES + NR_PTYS {
                let tp = unsafe { &mut *TTY_TABLE.as_ptr().add(i) };
                handle_events(tp);
            }
            // handle_events may have answered a request above; only now is it safe
            // to wake a pty master's select waiter.
            for idx in 0..NR_PTYS {
                pty_select_wake(idx);
            }
            arm_console_pump();
            continue;
        }

        // Handle CDEV requests.
        if is_cdev_rq(call_type) {
            // The caller endpoint travels in the request (m2_i3 for read/write,
            // m2_l1 for ioctl) and must be read before `handle_cdev_request`,
            // which overwrites the payload for a read.
            let reply_id = match call_type {
                CDEV_READ | CDEV_WRITE => (unsafe { msg.m_payload.m2.m2i3 }) as u32,
                CDEV_IOCTL => (unsafe { msg.m_payload.m2.m2l1 }) as u32,
                _ => 0,
            };
            // The minor, read before `handle_cdev_request` can overwrite the
            // payload (a master read copies data into it).
            let req_minor = unsafe { msg.m_payload.m2.m2i1 as u32 };
            let result = unsafe { handle_cdev_request(&mut msg, src_ep, call_type) };
            if result != EDONTREPLY {
                match call_type {
                    // The I/O calls answer with `CDEV_REPLY`: VFS handed the
                    // request over without waiting, so the reply must be the
                    // type its main loop routes to `cdev_reply` (a plain reply
                    // would be read as a VFS call of that number).
                    CDEV_READ | CDEV_WRITE | CDEV_IOCTL => {
                        let data: &[u8] = if call_type == CDEV_READ && result > 0 {
                            unsafe { &msg.m_payload.raw[..(result as usize).min(48)] }
                        } else {
                            &[]
                        };
                        chardriver_reply_task_data(src_ep, reply_id, result, data);
                    }
                    _ => {
                        msg.m_type = result;
                        unsafe {
                            // SEND (not SENDREC): the reply is a one-way reply; a
                            // SENDREC here would consume the caller's NEXT request
                            // in its receive phase and discard it, deadlocking the
                            // caller (observed: VFS's CDEV_WRITE vanished).
                            minix_rt::syscall2(
                                minix_rt::SEND_CALL,
                                src_ep as u64,
                                &mut msg as *mut arch_common::ipc::Message as u64,
                            );
                        }
                    }
                }
            }
            // The request's reply is out (inside handle_events for a suspended
            // write, or just above otherwise). A pty master's readiness change can
            // now be reported without crossing that reply.
            if let Some((idx, _)) = minor_to_pty(req_minor) {
                pty_select_wake(idx);
            }
            continue;
        }

        // Handle TTY-specific messages (reply OK).
        if call_type == TTY_FKEY_CONTROL
            || call_type == TTY_INPUT_UP
            || call_type == TTY_INPUT_EVENT
        {
            msg.m_type = OK;
            unsafe {
                minix_rt::syscall2(
                    minix_rt::SEND_CALL,
                    src_ep as u64,
                    &mut msg as *mut arch_common::ipc::Message as u64,
                );
            }
            continue;
        }

        // Unknown message type: reply ENOSYS.
        msg.m_type = ENOSYS;
        unsafe {
            minix_rt::syscall2(
                minix_rt::SEND_CALL,
                src_ep as u64,
                &mut msg as *mut arch_common::ipc::Message as u64,
            );
        }
    }
}

/// Dispatch a CDEV request to the appropriate handler.
///
/// # Safety
///
/// `msg` must point to a valid received message.
unsafe fn handle_cdev_request(
    msg: &mut arch_common::ipc::Message,
    who_e: i32,
    call_type: u32,
) -> i32 {
    // Standard CDEV message layout (MINIX `message` m2 fields):
    //   m2_i1 = minor   (payload offset 0)
    //   m2_i2 = flags   (payload offset 4)
    //   m2_i3 = grant   (payload offset 8)
    //   m2_l1 = position (payload offset 16)
    //   m2_l2 = count    (payload offset 24)
    let minor = unsafe { msg.m_payload.m2.m2i1 as u32 };

    match call_type {
        CDEV_OPEN => {
            let access = unsafe { msg.m_payload.m2.m2i2 };
            // VFS passes the opener's endpoint in m2_i3 (payload offset 8)
            // so tty_pgrp tracks the user process, not VFS itself.
            let user = unsafe { msg.m_payload.m2.m2i3 };
            do_open(minor, access, user)
        }
        CDEV_CLOSE => do_close(minor),
        CDEV_READ => {
            let flags = unsafe { msg.m_payload.m2.m2i2 };
            // m2_i3 carries the USER endpoint (VFS passes it through); the
            // tty needs it to signal the real reader, not the VFS sender.
            let user = unsafe { msg.m_payload.m2.m2i3 };
            let position = unsafe { msg.m_payload.m2.m2l1 as u64 };
            let count = unsafe { msg.m_payload.m2.m2l2 as usize };
            // PTY master: drain the output buffer inline (non-blocking).
            if let Some((idx, true)) = minor_to_pty(minor) {
                let want = count.min(48);
                let mut out = [0u8; 48];
                let r = pty_master_read(idx, &mut out[..want]);
                if r > 0 {
                    unsafe {
                        msg.m_payload.raw[..r as usize].copy_from_slice(&out[..r as usize]);
                    }
                }
                return r;
            }
            let result = do_read(minor, position, user, who_e, count, flags, 0);
            // If read completed with data, copy into reply payload.
            if result > 0 {
                let tp = line2tty(minor).unwrap();
                let reply_len = result as usize;
                unsafe {
                    msg.m_payload.raw[..reply_len].copy_from_slice(&tp.tty_inbuf_user[..reply_len]);
                }
            }
            result
        }
        CDEV_WRITE => {
            let flags = unsafe { msg.m_payload.m2.m2i2 };
            let position = unsafe { msg.m_payload.m2.m2l1 as u64 };
            let count = unsafe { msg.m_payload.m2.m2l2 as usize };
            // Copy inline write data from m2_l3, the last 8 payload bytes
            // (payload offset 32; VFS writes it at absolute byte 40, which
            // is m_payload.raw[32]). Reading raw[40..] here would grab 8
            // bytes past the data.
            let copy_len = count.min(8);
            // PTY master: feed the slave line's input queue directly.
            if let Some((idx, true)) = minor_to_pty(minor) {
                let mut data = [0u8; 8];
                unsafe {
                    data[..copy_len].copy_from_slice(&msg.m_payload.raw[32..32 + copy_len]);
                }
                return pty_master_write(idx, &data[..copy_len]);
            }
            // `m2_i3` carries the *writer's* endpoint, as it does for a read: VFS puts the
            // user process there and matches the reply by it. The chunk itself is inline
            // (m2_l3), so there is no grant on this path at all.
            let user = unsafe { msg.m_payload.m2.m2i3 };
            {
                let tp_mut = line2tty(minor).unwrap();
                unsafe {
                    tp_mut.tty_writedata[..copy_len]
                        .copy_from_slice(&msg.m_payload.raw[32..32 + copy_len]);
                }
                tp_mut.tty_writeidx = 0;
                tp_mut.tty_writecount = copy_len;
            }
            do_write(minor, position, who_e, user, copy_len, flags, user as u32)
        }
        CDEV_IOCTL => {
            // Grant-based ioctl arg protocol (matches VFS cdev_io):
            //   m2_i1 = minor, m2_i2 = request, m2_i3 = grant,
            //   m2_l1 = user endpoint, m2_l2 = flags, m2_l3 = id.
            // The grant is a VFS-created magic grant over the caller's arg
            // buffer; the granter for sys_safecopy is VFS (`who_e`), whose
            // table holds it. The user endpoint travels separately so
            // TIOCSCTTY can bind the real process.
            let request = unsafe { msg.m_payload.m2.m2i2 as u32 };
            let grant = unsafe { msg.m_payload.m2.m2i3 as u32 };
            let user = unsafe { msg.m_payload.m2.m2l1 } as i32;
            let flags = unsafe { msg.m_payload.m2.m2l2 } as i32;
            let id = unsafe { msg.m_payload.m2.m2l3 } as u32;
            do_ioctl(minor, request, who_e, grant, flags, user, id)
        }
        CDEV_CANCEL => {
            let endpt = unsafe { msg.m_payload.m2.m2i2 };
            let id = unsafe { msg.m_payload.m2.m2i3 as u32 };
            do_cancel(minor, endpt, id)
        }
        CDEV_SELECT => {
            let ops = unsafe { msg.m_payload.m2.m2i2 as u32 };
            do_select(minor, ops, who_e)
        }
        _ => ENOSYS,
    }
}

// Public accessors (for tests and device drivers)

/// Get the TTY table pointer (for testing).
pub fn get_tty_table() -> *mut Tty {
    TTY_TABLE.as_ptr()
}

/// Set the console line (minor number).
pub fn set_console_line(minor: u32) {
    CONSOLE_LINE.store(minor, Ordering::Relaxed);
}

/// Get the current console line.
pub fn get_console_line() -> u32 {
    CONSOLE_LINE.load(Ordering::Relaxed)
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;

    /// Pinned by value, not by name: C compares an errno numerically. `ENOSYS`
    /// had -71 here while the kernel had -72 and `libminixfs` had Linux's -38.
    #[test]
    fn test_enosys_matches_c() {
        assert_eq!(ENOSYS, -78);
    }
    use core::sync::atomic::{AtomicBool, Ordering};

    static TEST_LOCK: AtomicBool = AtomicBool::new(false);

    struct TestLockGuard;
    impl TestLockGuard {
        fn acquire() -> Self {
            while TEST_LOCK
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                core::hint::spin_loop();
            }
            Self
        }
    }
    impl Drop for TestLockGuard {
        fn drop(&mut self) {
            TEST_LOCK.store(false, Ordering::Release);
        }
    }

    /// Reset a TTY line to its default state for testing.
    fn setup_tty(tp: &mut Tty) {
        tp.tty_events = 0;
        tp.tty_incount = 0;
        tp.tty_eotct = 0;
        tp.tty_inhead = 0;
        tp.tty_intail = 0;
        tp.tty_inbuf = [0u16; TTY_IN_BYTES];
        tp.tty_min = 1;
        tp.tty_tmr_exp = 0;
        tp.tty_reprint = 0;
        tp.tty_escaped = 0;
        tp.tty_inhibited = 0;
        tp.tty_pgrp = 42;
        tp.tty_termios = Termios::defaults();
        tp.tty_position = 0;
        tp.tty_incaller = NONE;
        tp.tty_inid = 0;
        tp.tty_ingrant = 0;
        tp.tty_inleft = 0;
        tp.tty_incum = 0;
        tp.tty_read_intr = false;
        tp.tty_echo_fn = tty_echo_dummy;
    }

    /// Reset a TTY line for raw mode tests.
    fn setup_raw(tp: &mut Tty) {
        setup_tty(tp);
        tp.tty_termios.c_lflag &= !(ICANON | ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag &= !(IXON | ISTRIP | IGNCR | ICRNL | INLCR);
    }

    /// Reset a TTY line with canonical mode, no echo, no signals.
    fn setup_canon(tp: &mut Tty) {
        setup_tty(tp);
        tp.tty_termios.c_lflag |= ICANON;
        tp.tty_termios.c_lflag &= !(ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag &= !(IXON | ISTRIP | IGNCR | ICRNL | INLCR);
    }

    /// Helper to get a mutable reference to a table entry for testing.
    fn table_mut(idx: usize) -> &'static mut Tty {
        unsafe { &mut *TTY_TABLE.as_ptr().add(idx) }
    }

    /// Helper to get an immutable reference to a table entry for testing.
    fn table_ref(idx: usize) -> &'static Tty {
        unsafe { &*TTY_TABLE.as_ptr().add(idx) }
    }

    /// Check that the input queue contains specific characters (ignoring flags).
    fn assert_queue_chars(tp: &Tty, expected: &[u8]) {
        assert_eq!(tp.tty_incount as usize, expected.len());
        let qlen = tp.tty_inbuf.len();
        let mut idx = tp.tty_intail;
        for &exp in expected {
            let ch = (tp.tty_inbuf[idx] & IN_CHAR) as u8;
            assert_eq!(ch, exp, "queue char mismatch at position {idx}");
            idx = if idx + 1 >= qlen { 0 } else { idx + 1 };
        }
    }

    #[test]
    fn test_line2tty_console_minor() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        // Activate console line 0.
        table_mut(0).tty_devread = |_, _| 0;

        let tp = line2tty(CONS_MINOR);
        assert!(tp.is_some(), "console minor 0 should map to a TTY");
        assert_eq!(tp.unwrap().tty_minor, CONS_MINOR);
    }

    #[test]
    fn test_tty_init_activates_console_lines() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        // tty_init wires the console lines (tty_line_active), so line2tty
        // resolves them without any manual devread assignment. RS-232 lines
        // stay inactive.
        assert!(line2tty(CONS_MINOR).is_some());
        assert!(line2tty(CONS_MINOR + 1).is_some());
        assert!(
            line2tty(RS232_MINOR).is_none(),
            "RS-232 lines stay inactive"
        );
    }

    #[test]
    fn test_only_the_active_console_takes_serial_input() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);
        set_console_line(CONS_MINOR);

        // The ring is one stream and the pump runs every line: exactly one console line may drain it.
        assert!(takes_serial_input(table_ref(0)));
        assert!(
            !takes_serial_input(table_ref(1)),
            "console 1 must not take the shell's input"
        );
        let pty = NR_CONS + NR_RS_LINES;
        assert!(
            !takes_serial_input(table_ref(pty)),
            "a pty slave has its own feed"
        );

        // The active line is what decides, not minor 0: the console can move.
        set_console_line(CONS_MINOR + 1);
        assert!(!takes_serial_input(table_ref(0)));
        assert!(takes_serial_input(table_ref(1)));
        set_console_line(CONS_MINOR);
    }

    #[test]
    fn test_line2tty_console_minor_1() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        table_mut(1).tty_devread = |_, _| 0;

        let tp = line2tty(CONS_MINOR + 1);
        assert!(tp.is_some());
        assert_eq!(tp.unwrap().tty_minor, CONS_MINOR + 1);
    }

    #[test]
    fn test_line2tty_log_minor_redirects() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        // Activate console line 0.
        table_mut(0).tty_devread = |_, _| 0;

        let tp = line2tty(LOG_MINOR);
        assert!(tp.is_some(), "log minor should map to console");
    }

    #[test]
    fn test_line2tty_rs232_minor() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        table_mut(NR_CONS).tty_line_active = true;

        let tp = line2tty(RS232_MINOR);
        assert!(tp.is_some(), "RS-232 minor should map");
        assert_eq!(tp.unwrap().tty_minor, RS232_MINOR);
    }

    #[test]
    fn test_line2tty_rs232_second_line() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        table_mut(NR_CONS + 1).tty_line_active = true;

        let tp = line2tty(RS232_MINOR + 1);
        assert!(tp.is_some());
        assert_eq!(tp.unwrap().tty_minor, RS232_MINOR + 1);
    }

    #[test]
    fn test_line2tty_video_minor() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = line2tty(VIDEO_MINOR);
        assert!(tp.is_none(), "video minor should return None");
    }

    #[test]
    fn test_line2tty_inactive_line() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = line2tty(RS232_MINOR);
        assert!(tp.is_none(), "inactive RS-232 line should return None");
    }

    #[test]
    fn test_line2tty_out_of_range() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = line2tty(999);
        assert!(tp.is_none());
    }

    #[test]
    fn test_line2tty_pty_slave_minor() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        // PTY slave minors map to the pty-backed lines; master minors do
        // not (the master is handled by the dedicated pty_master_* paths).
        for idx in 0..NR_PTYS {
            let tp = line2tty(TTYPX_MINOR + idx as u32);
            assert!(tp.is_some(), "pty slave {idx} should map");
            assert_eq!(tp.unwrap().tty_minor, TTYPX_MINOR + idx as u32);
            assert!(
                line2tty(PTYPX_MINOR + idx as u32).is_none(),
                "pty master {idx} has no tty line"
            );
        }
        assert!(
            line2tty(TTYPX_MINOR + NR_PTYS as u32).is_none(),
            "beyond pty slave range"
        );
    }

    #[test]
    fn test_tty_init_wires_pty_slave_lines() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        for idx in 0..NR_PTYS {
            let tp = table_ref(NR_CONS + NR_RS_LINES + idx);
            assert!(tp.tty_line_active, "pty slave {idx} active");
            assert_eq!(tp.tty_minor, TTYPX_MINOR + idx as u32);
            assert_eq!(
                tp.tty_devread as *const () as usize,
                pty_slave_read as *const () as usize
            );
            assert_eq!(
                tp.tty_devwrite as *const () as usize,
                pty_slave_write as *const () as usize
            );
            assert_eq!(
                tp.tty_echo_fn as *const () as usize,
                pty_slave_echo as *const () as usize
            );
            // Safety: exclusive access in the single-threaded test.
            assert!(
                !unsafe { pty_by_index(idx) }.is_tty_active(),
                "fresh pty {idx}"
            );
        }
    }

    #[test]
    fn test_pty_master_write_feeds_slave_queue() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let line = NR_CONS + NR_RS_LINES;
        setup_canon(table_mut(line));

        // Master write "hi\n" → slave input queue with a line break.
        assert_eq!(pty_master_write(0, b"hi\n"), 3);
        let tp = table_ref(line);
        assert_eq!(tp.tty_incount as usize, 3);
        assert_eq!(tp.tty_eotct, 1, "line break queued");
    }

    #[test]
    fn test_pty_master_write_eagain_when_queue_full() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let line = NR_CONS + NR_RS_LINES;
        setup_raw(table_mut(line));
        table_mut(line).tty_incount = TTY_IN_BYTES as i32;

        // All-or-nothing: a full input queue rejects the chunk.
        assert_eq!(pty_master_write(0, b"x"), EAGAIN);
    }

    #[test]
    fn test_pty_slave_read_eagain_then_line() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let line = NR_CONS + NR_RS_LINES;
        setup_canon(table_mut(line));

        // No complete line: EAGAIN (the single-worker VFS cannot hold a
        // suspended read while the master write feeding it waits on VFS).
        assert_eq!(do_read_pty_slave(TTYPX_MINOR, 42, 16, 0, 7), EAGAIN);
        {
            let tp = table_ref(line);
            assert_eq!(tp.tty_incaller, NONE, "read state released on EAGAIN");
            assert_eq!(tp.tty_inleft, 0);
        }

        // A master write queues the line; the next read completes it (the
        // canonical line includes the newline).
        assert_eq!(pty_master_write(0, b"ls\n"), 3);
        assert_eq!(do_read_pty_slave(TTYPX_MINOR, 42, 16, 0, 7), 3);
        let tp = table_ref(line);
        assert_eq!(&tp.tty_inbuf_user[..3], b"ls\n");
    }

    #[test]
    fn test_pty_slave_write_drains_to_master() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let line = NR_CONS + NR_RS_LINES;
        let tp = table_mut(line);
        setup_tty(tp);
        // The CDEV_WRITE inline path lands bytes in tty_writedata; the
        // devwrite hook drains them into the pty output buffer.
        tp.tty_writedata[..5].copy_from_slice(b"hello");
        tp.tty_writeidx = 0;
        tp.tty_writecount = 5;
        tp.tty_outleft = 5;
        assert_eq!(pty_slave_write(tp, 0), 1);
        assert_eq!(tp.tty_outleft, 0, "write drained");

        // The master read then drains the output buffer in order.
        let mut out = [0u8; 16];
        assert_eq!(pty_master_read(0, &mut out[..16]), 5);
        assert_eq!(&out[..5], b"hello");
    }

    #[test]
    fn test_tty_init_initializes_table() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        assert_eq!(SYSTEM_HZ.load(Ordering::Relaxed), 100);

        // Console lines should have consecutive minor numbers.
        for s in 0..NR_CONS {
            let tp = table_ref(s);
            assert_eq!(
                tp.tty_minor,
                CONS_MINOR + s as u32,
                "console line {s} minor"
            );
            assert_eq!(tp.tty_index, s as i32);
            assert_eq!(tp.tty_min, 1);
            assert_eq!(tp.tty_incaller, NONE);
            assert_eq!(tp.tty_incount, 0);
            assert_eq!(tp.tty_eotct, 0);
        }

        // RS-232 lines should have consecutive minor numbers starting at RS232_MINOR.
        for s in NR_CONS..NR_CONS + NR_RS_LINES {
            let rs_idx = s - NR_CONS;
            let tp = table_ref(s);
            assert_eq!(tp.tty_minor, RS232_MINOR + rs_idx as u32);
            assert_eq!(tp.tty_index, s as i32);
        }
    }

    #[test]
    fn test_in_process_raw_mode_basic() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_raw(&mut tp);

        let input = b"hello";
        let count = in_process(&mut tp, input);
        assert_eq!(count, input.len(), "all bytes processed");

        assert_eq!(tp.tty_incount, input.len() as i32);
        assert_eq!(tp.tty_eotct, input.len() as i32);
        assert_queue_chars(&tp, input);
    }

    #[test]
    fn test_in_process_canonical_mode() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_canon(&mut tp);

        let input = b"hello\n";
        let count = in_process(&mut tp, input);
        assert_eq!(count, input.len());

        assert_eq!(tp.tty_incount, 6);
        assert_eq!(tp.tty_eotct, 1);

        let last_idx = (tp.tty_intail + 5) % tp.tty_inbuf.len();
        assert!(
            tp.tty_inbuf[last_idx] & IN_EOT != 0,
            "newline should have IN_EOT"
        );
    }

    #[test]
    fn test_in_process_istrip() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag &= !(ICANON | ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag |= ISTRIP;
        tp.tty_termios.c_iflag &= !(IXON | IGNCR | ICRNL | INLCR);

        let input = [0xC1u8];
        let count = in_process(&mut tp, &input);
        assert_eq!(count, 1);

        let ch = (tp.tty_inbuf[tp.tty_intail] & IN_CHAR) as u8;
        assert_eq!(ch, b'A', "ISTRIP should strip high bit");
    }

    #[test]
    fn test_in_process_icrnl() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag &= !(ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag |= ICRNL;
        tp.tty_termios.c_iflag &= !(IXON | ISTRIP | IGNCR | INLCR);

        in_process(&mut tp, b"\r");
        let ch = (tp.tty_inbuf[tp.tty_intail] & IN_CHAR) as u8;
        assert_eq!(ch, b'\n', "ICRNL should map CR to LF");
    }

    #[test]
    fn test_in_process_igncr() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag &= !(ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag |= IGNCR;
        tp.tty_termios.c_iflag &= !(IXON | ISTRIP | ICRNL | INLCR);

        let count = in_process(&mut tp, b"\r");
        assert_eq!(count, 1);
        assert_eq!(tp.tty_incount, 0, "IGNCR should discard CR");
    }

    #[test]
    fn test_in_process_inlcr() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag &= !(ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag |= INLCR;
        tp.tty_termios.c_iflag &= !(IXON | ISTRIP | IGNCR | ICRNL);

        in_process(&mut tp, b"\n");
        let ch = (tp.tty_inbuf[tp.tty_intail] & IN_CHAR) as u8;
        assert_eq!(ch, b'\r', "INLCR should map LF to CR");
    }

    #[test]
    fn test_in_process_icanon_erase() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag |= ICANON | ECHOE;
        tp.tty_termios.c_lflag &= !(ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag &= !(IXON | ISTRIP | IGNCR | ICRNL | INLCR);
        tp.tty_termios.c_cc[VERASE] = 0x7F;

        let count = in_process(&mut tp, b"ab\x7fc\n");
        assert_eq!(count, 5);
        assert_queue_chars(&tp, b"ac\n");
        assert_eq!(tp.tty_eotct, 1);
    }

    #[test]
    fn test_in_process_erase_accepts_bs_and_del() {
        let _lock = TestLockGuard::acquire();
        // The default VERASE is BS (0x08, matching MINIX 3.3.0), but real
        // terminals disagree on whether the Backspace key sends BS or DEL
        // (0x7F). Both must erase, or the mismatched byte is stored as a
        // literal character and echoed as "^?".
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag |= ICANON | ECHOE;
        tp.tty_termios.c_lflag &= !(ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag &= !(IXON | ISTRIP | IGNCR | ICRNL | INLCR);
        tp.tty_termios.c_cc[VERASE] = 0x08; // default

        // DEL erases even though VERASE is BS.
        in_process(&mut tp, b"ab\x7fc\n");
        assert_queue_chars(&tp, b"ac\n");
        assert_eq!(tp.tty_eotct, 1);

        // And BS erases when VERASE is DEL.
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag |= ICANON | ECHOE;
        tp.tty_termios.c_lflag &= !(ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag &= !(IXON | ISTRIP | IGNCR | ICRNL | INLCR);
        tp.tty_termios.c_cc[VERASE] = 0x7F;
        in_process(&mut tp, b"ab\x08c\n");
        assert_queue_chars(&tp, b"ac\n");
        assert_eq!(tp.tty_eotct, 1);
    }

    #[test]
    fn test_in_process_icanon_kill() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag |= ICANON | ECHOE;
        tp.tty_termios.c_lflag &= !(ISIG | IEXTEN | ECHO | ECHOK);
        tp.tty_termios.c_iflag &= !(IXON);
        tp.tty_termios.c_cc[VKILL] = 0x15;

        let count = in_process(&mut tp, b"hello\x15world\n");
        assert_eq!(count, 12);
        assert_queue_chars(&tp, b"world\n");
        assert_eq!(tp.tty_eotct, 1);
    }

    #[test]
    fn test_in_process_icanon_eof() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_canon(&mut tp);

        in_process(&mut tp, &[0x04u8]);

        assert_eq!(tp.tty_incount, 1);
        assert_eq!(tp.tty_eotct, 1);

        let entry = tp.tty_inbuf[tp.tty_intail];
        assert!(entry & IN_EOF != 0, "EOF should have IN_EOF");
        assert!(entry & IN_EOT != 0, "EOF should have IN_EOT");
    }

    #[test]
    fn test_in_process_icanon_eol() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_canon(&mut tp);
        tp.tty_termios.c_cc[VEOL] = b'$';

        let count = in_process(&mut tp, b"hello$world\n");
        assert_eq!(count, 12);
        assert_eq!(tp.tty_incount, 12);
        assert_eq!(tp.tty_eotct, 2); // $ and \n
    }

    #[test]
    fn test_in_process_ixon_stop() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_iflag |= IXON;
        tp.tty_termios.c_lflag &= !(ICANON | ISIG | IEXTEN | ECHO);

        let count = in_process(&mut tp, &[0x13u8]);
        assert_eq!(count, 1);

        assert_eq!(tp.tty_inhibited, STOPPED);
        assert_eq!(tp.tty_events, 1);
        assert_eq!(tp.tty_incount, 0);
    }

    #[test]
    fn test_in_process_ixon_start() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_iflag |= IXON | IXANY;
        tp.tty_termios.c_lflag &= !(ICANON | ISIG | IEXTEN | ECHO);

        tp.tty_inhibited = STOPPED;

        let count = in_process(&mut tp, &[0x11u8]);
        assert_eq!(count, 1);

        assert_eq!(tp.tty_inhibited, RUNNING);
        assert_eq!(tp.tty_events, 1);
        assert_eq!(tp.tty_incount, 0);
    }

    #[test]
    fn test_in_process_ixany_restart() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_iflag |= IXON | IXANY;
        tp.tty_termios.c_lflag &= !(ICANON | ISIG | IEXTEN | ECHO);

        tp.tty_inhibited = STOPPED;

        let count = in_process(&mut tp, b"x");
        assert_eq!(count, 1);

        assert_eq!(tp.tty_inhibited, RUNNING);
        assert_eq!(tp.tty_events, 1);
        assert_eq!(tp.tty_incount, 1);
    }

    #[test]
    fn test_in_process_isig_intr() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag |= ISIG;
        tp.tty_termios.c_lflag &= !(ICANON | IEXTEN | ECHO);
        tp.tty_termios.c_iflag &= !(IXON);
        tp.tty_pgrp = 100;

        let count = in_process(&mut tp, &[0x03u8]);
        assert_eq!(count, 1);
        assert_eq!(tp.tty_incount, 0);
        assert_eq!(tp.tty_events, 1);
    }

    #[test]
    fn test_in_process_isig_quit() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag |= ISIG;
        tp.tty_termios.c_lflag &= !(ICANON | IEXTEN | ECHO);
        tp.tty_termios.c_iflag &= !(IXON);
        tp.tty_pgrp = 100;

        let count = in_process(&mut tp, &[0x1Cu8]);
        assert_eq!(count, 1);
        assert_eq!(tp.tty_incount, 0);
    }

    #[test]
    fn test_in_process_iexten_lnext() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag |= IEXTEN;
        tp.tty_termios.c_lflag &= !(ICANON | ISIG | ECHO);
        tp.tty_termios.c_iflag &= !(IXON);
        tp.tty_termios.c_cc[VLNEXT] = 0x16;

        in_process(&mut tp, &[0x16, 0x03]);

        assert_eq!(tp.tty_incount, 1);
        let entry = tp.tty_inbuf[tp.tty_intail];
        assert!(entry & IN_ESC != 0);
        assert_eq!((entry & IN_CHAR) as u8, 0x03);
    }

    #[test]
    fn test_in_process_iexten_reprint() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag |= IEXTEN;
        tp.tty_termios.c_lflag &= !(ICANON | ISIG | ECHO);
        tp.tty_termios.c_iflag &= !(IXON);
        tp.tty_termios.c_cc[VREPRINT] = 0x12;

        tp.tty_incount = 5;
        tp.tty_inbuf = [0u16; TTY_IN_BYTES];
        for i in 0..5 {
            tp.tty_inbuf[i] = b'a' as u16 + i as u16;
        }
        tp.tty_inhead = 5;

        let count = in_process(&mut tp, &[0x12u8]);
        assert_eq!(count, 1);
        assert_eq!(tp.tty_incount, 5);
    }

    #[test]
    fn test_in_process_vdisable_escaped() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag &= !(ICANON | ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag &= !(IXON | ISTRIP | IGNCR | ICRNL | INLCR);

        in_process(&mut tp, &[0xFFu8]);

        assert_eq!(tp.tty_incount, 1);
        assert!(tp.tty_inbuf[tp.tty_intail] & IN_ESC != 0);
    }

    #[test]
    fn test_in_process_buffer_full_canonical() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag |= ICANON;
        tp.tty_termios.c_lflag &= !(ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag &= !(IXON);

        tp.tty_incount = TTY_IN_BYTES as i32;
        tp.tty_inhead = 0;

        let count = in_process(&mut tp, b"x");
        assert_eq!(count, 1);
        assert_eq!(tp.tty_incount, TTY_IN_BYTES as i32);
    }

    #[test]
    fn test_in_process_buffer_full_raw() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag &= !(ICANON | ISIG | IEXTEN | ECHO);
        tp.tty_termios.c_iflag &= !(IXON);

        tp.tty_incount = TTY_IN_BYTES as i32;
        tp.tty_inhead = 0;

        let count = in_process(&mut tp, b"x");
        assert_eq!(count, 0);
    }
    #[test]
    fn test_out_process_tab_expansion() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_oflag |= OPOST | OXTABS;
        tp.tty_position = 0;

        let mut buf = [b'\t'; 64];
        let mut offset = 0usize;
        let mut icount = 1usize;
        let mut ocount = 64usize;

        out_process(&mut tp, &mut buf, &mut offset, &mut icount, &mut ocount);

        assert_eq!(icount, 1);
        assert_eq!(ocount, 8);
        assert_eq!(&buf[..8], b"        ");
    }

    #[test]
    fn test_out_process_tab_at_position_4() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_oflag |= OPOST | OXTABS;
        tp.tty_position = 4;

        let mut buf = [b'\t'; 64];
        let mut offset = 0usize;
        let mut icount = 1usize;
        let mut ocount = 64usize;

        out_process(&mut tp, &mut buf, &mut offset, &mut icount, &mut ocount);

        assert_eq!(icount, 1);
        assert_eq!(ocount, 4);
        assert_eq!(&buf[..4], b"    ");
    }

    #[test]
    fn test_out_process_newline_crlf() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_oflag |= OPOST | ONLCR;
        tp.tty_position = 0;

        let mut buf = [b'\n'; 64];
        let mut offset = 0usize;
        let mut icount = 1usize;
        let mut ocount = 64usize;

        out_process(&mut tp, &mut buf, &mut offset, &mut icount, &mut ocount);

        assert_eq!(icount, 1);
        assert_eq!(ocount, 2);
        assert_eq!(buf[0], b'\r');
        assert_eq!(buf[1], b'\n');
    }

    #[test]
    fn test_out_process_no_opost() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_oflag &= !(OPOST | ONLCR | OXTABS);
        tp.tty_position = 0;

        let mut buf = [b'\t'; 64];
        let mut offset = 0usize;
        let mut icount = 1usize;
        let mut ocount = 64usize;

        out_process(&mut tp, &mut buf, &mut offset, &mut icount, &mut ocount);

        assert_eq!(icount, 1);
        assert_eq!(ocount, 1);
        assert_eq!(buf[0], b'\t');
    }

    #[test]
    fn test_out_process_backspace() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_oflag |= OPOST;
        tp.tty_position = 5;

        let mut buf = [b'\x08'; 64];
        let mut offset = 0usize;
        let mut icount = 1usize;
        let mut ocount = 64usize;

        out_process(&mut tp, &mut buf, &mut offset, &mut icount, &mut ocount);

        assert_eq!(icount, 1);
        assert_eq!(tp.tty_position, 4);
    }

    #[test]
    fn test_out_process_carriage_return() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_oflag |= OPOST;
        tp.tty_position = 10;

        let mut buf = [b'\r'; 64];
        let mut offset = 0usize;
        let mut icount = 1usize;
        let mut ocount = 64usize;

        out_process(&mut tp, &mut buf, &mut offset, &mut icount, &mut ocount);

        assert_eq!(icount, 1);
        assert_eq!(tp.tty_position, 0);
    }

    #[test]
    fn a_second_writer_does_not_continue_an_open_line() {
        // The shell's prompt and the echo of what is typed are one writer on one line.
        assert!(!starts_its_own_line(true, 7, 7));
        // A program printing while the prompt is up starts a line of its own, so the
        // prompt is not continued into `# wlpanel: ready`.
        assert!(starts_its_own_line(true, 7, 9));
        // A line with its terminator is nobody's: either writer may start the next one.
        assert!(!starts_its_own_line(false, 7, 9));
    }

    #[test]
    fn test_sigchar_flushes_input() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);

        tp.tty_incount = 10;
        tp.tty_eotct = 3;
        tp.tty_inhead = 5;
        tp.tty_intail = 0;

        sigchar(&mut tp, SIGINT, true);

        assert_eq!(tp.tty_incount, 0);
        assert_eq!(tp.tty_eotct, 0);
        assert_eq!(tp.tty_intail, tp.tty_inhead);
        assert_eq!(tp.tty_events, 1);
        assert_eq!(tp.tty_inhibited, RUNNING);
    }

    #[test]
    fn test_sigchar_no_flush_with_noflsh() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);

        tp.tty_incount = 10;
        tp.tty_eotct = 3;
        tp.tty_termios.c_lflag |= NOFLSH;

        sigchar(&mut tp, SIGINT, true);

        assert_eq!(tp.tty_incount, 10);
        assert_eq!(tp.tty_eotct, 3);
    }

    #[test]
    fn test_sigchar_no_flush_when_not_requested() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);

        tp.tty_incount = 10;
        sigchar(&mut tp, SIGINT, false);
        assert_eq!(tp.tty_incount, 10);
    }

    #[test]
    fn test_sigchar_releases_pending_read() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_incaller = 100;
        tp.tty_inleft = 10;
        tp.tty_incum = 2;
        tp.tty_incount = 4;
        tp.tty_eotct = 1;

        sigchar(&mut tp, SIGINT, true);

        assert_eq!(tp.tty_incaller, NONE, "reader released");
        assert_eq!(tp.tty_inleft, 0);
        assert_eq!(tp.tty_incum, 0);
        assert!(tp.tty_read_intr, "read should complete with EINTR");
        assert_eq!(tp.tty_incount, 0, "ISIG flushes the queue");
        assert_eq!(tp.tty_eotct, 0);
    }

    #[test]
    fn test_sigchar_does_not_release_on_informational_signal() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_incaller = 100;
        tp.tty_inleft = 10;

        sigchar(&mut tp, SIGWINCH, false);

        assert_eq!(tp.tty_incaller, 100, "SIGWINCH must not release the read");
        assert_eq!(tp.tty_inleft, 10);
        assert!(!tp.tty_read_intr);
    }

    #[test]
    fn test_in_process_isig_interrupts_pending_read() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag |= ISIG;
        tp.tty_termios.c_lflag &= !(ICANON | IEXTEN | ECHO);
        tp.tty_termios.c_iflag &= !(IXON);
        tp.tty_incaller = 100;
        tp.tty_inleft = 10;

        let count = in_process(&mut tp, &[0x03u8]); // ^C
        assert_eq!(count, 1);

        assert_eq!(tp.tty_incaller, NONE);
        assert_eq!(tp.tty_inleft, 0);
        assert!(tp.tty_read_intr);
        assert_eq!(tp.tty_incount, 0);
        assert_eq!(tp.tty_events, 1);
    }

    #[test]
    fn test_finish_read_returns_count() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_incaller = 100;
        tp.tty_incum = 7;

        let r = finish_read(&mut tp);
        assert_eq!(r, 7);
        assert_eq!(tp.tty_incaller, NONE);
        assert_eq!(tp.tty_incum, 0);
    }

    #[test]
    fn test_finish_read_returns_eintr_when_interrupted() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_incaller = 100;
        tp.tty_incum = 0;
        tp.tty_read_intr = true;

        let r = finish_read(&mut tp);
        assert_eq!(r, EINTR);
        assert_eq!(tp.tty_incaller, NONE);
        assert!(!tp.tty_read_intr);
    }

    #[test]
    fn test_sigcalls_msg_layout() {
        // The kernel's do_kill_handler reads the target at payload offset
        // 16 (SIGCALLS_ENDPT_OFF) and the signal at offset 20
        // (SIGCALLS_SIG_OFF); the syscall trampoline writes the call
        // number + source at offsets 0-7. Verify the builder matches.
        let msg = sigcalls_msg(1234, SIGINT);
        assert_eq!(i32::from_ne_bytes(msg[16..20].try_into().unwrap()), 1234);
        assert_eq!(
            i32::from_ne_bytes(msg[20..24].try_into().unwrap()),
            SIGINT as i32
        );
        assert_eq!(msg[..16], [0u8; 16]);
        assert_eq!(msg[24..], [0u8; 40]);
    }

    fn test_devread(tp: &mut Tty, _try_only: i32) -> i32 {
        if tp.tty_incount < 5 {
            let ch = b'A' as u16 + tp.tty_incount as u16;
            tp.tty_inbuf[tp.tty_inhead] = ch;
            let qlen = tp.tty_inbuf.len();
            tp.tty_inhead = (tp.tty_inhead + 1) % qlen;
            tp.tty_incount += 1;
            tp.tty_eotct += 1;
            tp.tty_events = 1;
        }
        0
    }

    #[test]
    fn test_handle_events_processes_input() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag &= !(ICANON | ECHO | ISIG | IEXTEN);
        tp.tty_termios.c_iflag &= !(IXON | ISTRIP | IGNCR | ICRNL | INLCR);
        tp.tty_devread = test_devread;
        tp.tty_events = 1;

        handle_events(&mut tp);

        assert!(tp.tty_incount > 0);
    }

    #[test]
    fn test_handle_events_transfers_to_reader() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag &= !(ICANON | ECHO | ISIG | IEXTEN);
        tp.tty_termios.c_iflag &= !(IXON);
        tp.tty_devread = test_devread;

        tp.tty_incaller = 100;
        tp.tty_inid = 1;
        tp.tty_ingrant = 0;
        tp.tty_inleft = 10;
        tp.tty_min = 1;
        tp.tty_events = 1;

        handle_events(&mut tp);

        assert!(tp.tty_inleft == 0 || tp.tty_incum > 0);
    }

    #[test]
    fn test_handle_events_loop_terminates() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag &= !(ICANON | ECHO | ISIG | IEXTEN);
        tp.tty_termios.c_iflag &= !(IXON);

        fn one_shot_devread(tp: &mut Tty, _try_only: i32) -> i32 {
            if tp.tty_incount == 0 {
                tp.tty_inbuf[0] = b'x' as u16 | IN_EOT;
                tp.tty_inhead = 1;
                tp.tty_incount = 1;
                tp.tty_eotct = 1;
            }
            0
        }
        tp.tty_devread = one_shot_devread;
        tp.tty_events = 1;

        handle_events(&mut tp);

        assert_eq!(tp.tty_incount, 1);
        assert_eq!(tp.tty_events, 0);
    }

    /// Echo collector for tests.
    fn echo_collector(tp: &mut Tty, c: i32) {
        // Store in a fake "echo buffer" at position 0 in tty_inbuf
        // We'll just use the private data pointer as a counter.
        let _ = (tp, c);
    }

    #[test]
    fn test_rawecho_no_echo_when_echo_clear() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag &= !ECHO;

        // Just verify rawecho doesn't crash when echo is clear.
        rawecho(&mut tp, b'X' as i32);
    }

    #[test]
    fn test_back_over_empty_queue() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);

        let result = back_over(&mut tp);
        assert_eq!(result, 0);
    }

    #[test]
    fn test_back_over_on_eot() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);

        tp.tty_inbuf[0] = b'\n' as u16 | IN_EOT;
        tp.tty_inhead = 1;
        tp.tty_incount = 1;

        let result = back_over(&mut tp);
        assert_eq!(result, 0);
        assert_eq!(tp.tty_incount, 1);
    }

    #[test]
    fn test_back_over_erases_character() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_tty(&mut tp);
        tp.tty_termios.c_lflag |= ECHOE;

        tp.tty_inbuf[0] = b'a' as u16 | (1 << IN_LSHIFT);
        tp.tty_inhead = 1;
        tp.tty_incount = 1;

        let result = back_over(&mut tp);
        assert_eq!(result, 1);
        assert_eq!(tp.tty_incount, 0);
        assert_eq!(tp.tty_inhead, 0);
    }

    #[test]
    fn test_do_cancel_reading_process() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = table_mut(0);
        tp.tty_devread = |_, _| 0;
        tp.tty_incaller = 100;
        tp.tty_inid = 5;
        tp.tty_inleft = 10;
        tp.tty_incum = 3;

        let r = do_cancel(CONS_MINOR, 100, 5);
        assert_eq!(r, 3);
        assert_eq!(tp.tty_incaller, NONE);
        assert_eq!(tp.tty_inleft, 0);
    }

    #[test]
    fn test_do_cancel_writing_process() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = table_mut(0);
        tp.tty_devread = |_, _| 0;
        tp.tty_outcaller = 200;
        tp.tty_outid = 10;
        tp.tty_outleft = 20;
        tp.tty_outcum = 5;

        let r = do_cancel(CONS_MINOR, 200, 10);
        assert_eq!(r, 5);
        assert_eq!(tp.tty_outcaller, NONE);
    }

    #[test]
    fn test_do_cancel_no_match() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = table_mut(0);
        tp.tty_devread = |_, _| 0;
        tp.tty_incaller = 100;
        tp.tty_inid = 5;
        tp.tty_inleft = 10;

        let r = do_cancel(CONS_MINOR, 200, 5);
        assert_eq!(r, EDONTREPLY);
    }

    #[test]
    fn test_do_open_console_line() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = table_mut(0);
        tp.tty_devread = |_, _| 0;

        let r = do_open(CONS_MINOR, 0, 123);
        assert_eq!(r, CDEV_CTTY);
        assert_eq!(tp.tty_pgrp, 123);
        assert_eq!(tp.tty_openct, 1);
    }

    #[test]
    fn test_do_open_log_device() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = table_mut(0);
        tp.tty_devread = |_, _| 0;

        let r = do_open(LOG_MINOR, CDEV_R_BIT, 123);
        assert_eq!(r, EACCES);
    }

    #[test]
    fn test_do_close_resets_state() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = table_mut(0);
        tp.tty_devread = |_, _| 0;
        tp.tty_openct = 1;
        tp.tty_pgrp = 123;
        tp.tty_winsize = WinSize {
            ws_row: 40,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };

        let r = do_close(CONS_MINOR);
        assert_eq!(r, OK);
        assert_eq!(tp.tty_pgrp, 0);
        assert_eq!(tp.tty_openct, 0);
        // A console line returns to the console's geometry rather than to zero,
        // so a program that reopens it still gets a page length.
        assert_eq!(tp.tty_winsize.ws_row, crate::console::ROWS as u16);
        assert_eq!(tp.tty_winsize.ws_col, crate::console::COLS as u16);
    }

    #[test]
    fn test_console_reports_the_console_geometry() {
        // A full-screen program asks `TIOCGWINSZ` for its page length, and the
        // port know its console's: `console::ROWS` x `console::COLS` is the grid
        // the wserver console composes, and the shell's line editor blanks a row
        // with `COLS - 1` spaces on the same assumption. The reference's
        // `winsize_defaults` stays zeroed (`.notes/tty.md`).
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let console = table_mut(0);
        assert_eq!(console.tty_winsize.ws_row, crate::console::ROWS as u16);
        assert_eq!(console.tty_winsize.ws_col, crate::console::COLS as u16);

        // A pty slave reports nothing until its master sets a size: wterm does
        // that from its own grid at startup, and
        // `test_master_tiocswinsz_forwards_to_slave` covers the set.
        let slave = table_mut(NR_CONS + NR_RS_LINES);
        assert_eq!(slave.tty_winsize.ws_row, 0);
        assert_eq!(slave.tty_winsize.ws_col, 0);
    }

    fn setup_try(tp: &mut Tty) {
        tp.tty_events = 0;
        tp.tty_incount = 0;
        tp.tty_eotct = 0;
        tp.tty_inhead = 0;
        tp.tty_intail = 0;
        tp.tty_termios = Termios::defaults();
        tp.tty_termios.c_lflag &= !(ECHO | ISIG | IEXTEN);
        tp.tty_termios.c_iflag &= !(IXON);
    }

    #[test]
    fn test_select_try_readable() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_try(&mut tp);
        tp.tty_termios.c_lflag &= !ICANON;
        tp.tty_incount = 5;
        tp.tty_eotct = 5;

        let ready = select_try(&mut tp, CDEV_OP_RD);
        assert_eq!(ready, CDEV_OP_RD);
    }

    #[test]
    fn test_select_try_not_readable() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_try(&mut tp);

        let ready = select_try(&mut tp, CDEV_OP_RD);
        assert_eq!(ready, 0);
    }

    #[test]
    fn test_select_try_hungup() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_try(&mut tp);
        tp.tty_termios.c_ospeed = 0;

        let ready = select_try(&mut tp, CDEV_OP_RD | CDEV_OP_WR);
        assert_eq!(ready, CDEV_OP_RD | CDEV_OP_WR);
    }

    #[test]
    fn test_build_safecopy_msg_layout() {
        // Matches the kernel's do_safecopy_to/from readers:
        // granter @ 8, grant @ 12, offset @ 16, addr @ 24, bytes @ 32.
        let msg = build_safecopy_msg(1234, 7, 8, 0x5000, 44);
        assert_eq!(i32::from_ne_bytes(msg[8..12].try_into().unwrap()), 1234);
        assert_eq!(i32::from_ne_bytes(msg[12..16].try_into().unwrap()), 7);
        assert_eq!(u64::from_ne_bytes(msg[16..24].try_into().unwrap()), 8);
        assert_eq!(u64::from_ne_bytes(msg[24..32].try_into().unwrap()), 0x5000);
        assert_eq!(u64::from_ne_bytes(msg[32..40].try_into().unwrap()), 44);
    }

    #[test]
    fn test_chardriver_reply_task_layout() {
        // C mess_lchardriver_vfs_reply: status @ payload 0, id @ payload 4;
        // m_type = CDEV_REPLY.
        let mut reply = arch_common::ipc::Message {
            m_source: 0,
            m_type: arch_common::com::CDEV_REPLY as i32,
            m_payload: unsafe { core::mem::zeroed() },
        };
        unsafe {
            reply.m_payload.m2.m2i1 = 7;
            reply.m_payload.m2.m2i2 = 42;
        }
        let bytes = unsafe {
            core::slice::from_raw_parts(&reply as *const arch_common::ipc::Message as *const u8, 64)
        };
        assert_eq!(i32::from_ne_bytes(bytes[4..8].try_into().unwrap()), 0x480);
        assert_eq!(i32::from_ne_bytes(bytes[8..12].try_into().unwrap()), 7);
        assert_eq!(i32::from_ne_bytes(bytes[12..16].try_into().unwrap()), 42);
    }

    #[test]
    fn test_do_ioctl_tiocgeta_roundtrip() {
        // TIOCGETA must copy the line's termios (44 bytes — too big for any
        // inline message area) through the grant into the caller's buffer.
        let _lock = TestLockGuard::acquire();
        tty_init(100);
        unsafe {
            core::ptr::write_bytes(HOST_GRANT_BUF.get() as *mut u8, 0, 512);
        }

        let tp = table_mut(0);
        setup_tty(tp);
        tp.tty_termios.c_lflag = 0xABCD_1234;
        tp.tty_termios.c_cc[VEOF] = 0x55;

        let r = do_ioctl(
            CONS_MINOR,
            TIOCGETA,
            arch_common::com::VFS_PROC_NR,
            1,
            0,
            123,
            7,
        );
        assert_eq!(r, OK);
        let buf = unsafe { &*HOST_GRANT_BUF.get() };
        let termios = unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const Termios) };
        assert_eq!(termios.c_lflag, 0xABCD_1234);
        assert_eq!(termios.c_cc[VEOF], 0x55);
    }

    #[test]
    fn test_do_ioctl_tiocgtaken_reports_the_line_takeovers() {
        // The line editor's redraw trigger: the count another writer bumps by taking the
        // console line, read back through the grant like any other ioctl result.
        let _lock = TestLockGuard::acquire();
        tty_init(100);
        unsafe {
            core::ptr::write_bytes(HOST_GRANT_BUF.get() as *mut u8, 0, 512);
        }

        let tp = table_mut(0);
        setup_tty(tp);
        tp.tty_line_taken = 7;

        let r = do_ioctl(
            CONS_MINOR,
            TIOCGTAKEN,
            arch_common::com::VFS_PROC_NR,
            1,
            0,
            123,
            7,
        );
        assert_eq!(r, OK);
        let buf = unsafe { &*HOST_GRANT_BUF.get() };
        let count = unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const u32) };
        assert_eq!(count, 7);
    }

    #[test]
    fn test_do_ioctl_tiocseta_roundtrip() {
        // TIOCSETA must pull the new termios from the caller's buffer
        // through the grant and apply it.
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = table_mut(0);
        setup_tty(tp);

        let mut new_termios = Termios::defaults();
        new_termios.c_oflag = 0x8765_4321;
        unsafe {
            core::ptr::write_bytes(HOST_GRANT_BUF.get() as *mut u8, 0, 512);
            core::ptr::copy_nonoverlapping(
                &new_termios as *const Termios as *const u8,
                HOST_GRANT_BUF.get() as *mut u8,
                core::mem::size_of::<Termios>(),
            );
        }

        let r = do_ioctl(
            CONS_MINOR,
            TIOCSETA,
            arch_common::com::VFS_PROC_NR,
            1,
            0,
            123,
            7,
        );
        assert_eq!(r, OK);
        assert_eq!(tp.tty_termios.c_oflag, 0x8765_4321);
    }

    #[test]
    fn test_master_tiocswinsz_forwards_to_slave() {
        // TIOCSWINSZ on the pty master sets the slave line's winsize — the
        // terminal client (wterm) reports the grid size this way, so
        // TIOCGWINSZ on the slave (e.g. `stty size`) sees the real size.
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let slave = table_mut(NR_CONS + NR_RS_LINES); // pty pair 0 slave
        setup_tty(slave);
        assert_eq!(slave.tty_winsize.ws_row, 0); // zeroed by default

        let new_size = WinSize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            core::ptr::write_bytes(HOST_GRANT_BUF.get() as *mut u8, 0, 512);
            core::ptr::copy_nonoverlapping(
                &new_size as *const WinSize as *const u8,
                HOST_GRANT_BUF.get() as *mut u8,
                core::mem::size_of::<WinSize>(),
            );
        }

        let r = do_ioctl(
            PTYPX_MINOR, // master minor of pair 0
            TIOCSWINSZ,
            arch_common::com::VFS_PROC_NR,
            1,
            0,
            123,
            7,
        );
        assert_eq!(r, OK);
        assert_eq!(slave.tty_winsize.ws_row, 24);
        assert_eq!(slave.tty_winsize.ws_col, 80);

        // Non-winsize ioctls on the master still return ENOTTY.
        let r2 = do_ioctl(
            PTYPX_MINOR,
            TIOCGETA,
            arch_common::com::VFS_PROC_NR,
            1,
            0,
            123,
            7,
        );
        assert_eq!(r2, ENOTTY);
    }

    #[test]
    fn test_do_ioctl_cdev_ioctl_message_layout() {
        // The CDEV_IOCTL wire layout the tty parses (minor/request/grant/
        // user/flags/id in the m2 fields) — pin it so VFS's cdev_io build
        // and this parse stay aligned. A TIOCGETA through the parsed grant
        // proves the grant field reached do_ioctl.
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = table_mut(0);
        setup_tty(tp);
        tp.tty_termios.c_iflag = 0xCAFE_0000;

        let mut msg = arch_common::ipc::Message {
            m_source: 0,
            m_type: CDEV_IOCTL as i32,
            m_payload: unsafe { core::mem::zeroed() },
        };
        unsafe {
            msg.m_payload.m2.m2i1 = CONS_MINOR as i32;
            msg.m_payload.m2.m2i2 = TIOCGETA as i32;
            msg.m_payload.m2.m2i3 = 99; // grant
            msg.m_payload.m2.m2l1 = 321; // user endpoint
            msg.m_payload.m2.m2l2 = 1; // flags
            msg.m_payload.m2.m2l3 = 7; // id
            core::ptr::write_bytes(HOST_GRANT_BUF.get() as *mut u8, 0, 512);
        }
        let r = unsafe { handle_cdev_request(&mut msg, arch_common::com::VFS_PROC_NR, CDEV_IOCTL) };
        assert_eq!(r, OK);
        let buf = unsafe { &*HOST_GRANT_BUF.get() };
        let termios = unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const Termios) };
        assert_eq!(termios.c_iflag, 0xCAFE_0000);
    }

    /// A console line is handed over one byte at a time by `console_read` and taken one byte at
    /// a time by the shell's read loop, across a ring that wraps. A long line must keep its order
    /// through both paths: a rotated line is executed as a different command. Measured on x86
    /// with 240-byte lines and recorded in KNOWN_ISSUES `[x86]`.
    #[test]
    fn a_long_line_keeps_its_order_through_the_input_queue() {
        let _lock = TestLockGuard::acquire();

        let mut line = [b'e'; 241];
        line[..10].copy_from_slice(b"/bin/echo ");
        line[240] = b'\n';

        let mut tp = Tty::zeroed();
        setup_raw(&mut tp);
        // The console pump's shape: one byte per call.
        for &b in &line {
            assert_eq!(in_process(&mut tp, &[b]), 1);
        }
        assert_eq!(
            tp.tty_incount,
            line.len() as i32,
            "the whole line is queued"
        );

        let mut got = [0u8; 241];
        for (i, _) in line.iter().enumerate() {
            tp.tty_inleft = 1;
            tp.tty_incum = 0;
            in_transfer(&mut tp);
            assert_eq!(tp.tty_incum, 1, "the shell's read {i} returned no byte");
            got[i] = tp.tty_inbuf_user[0];
        }
        assert_eq!(got, line, "the line reached the reader rotated");
        assert_eq!(tp.tty_incount, 0, "the queue drained");
    }

    /// The same line in one call, which is how a pty master write delivers its bytes.
    #[test]
    fn a_long_burst_in_one_call_keeps_its_order() {
        let _lock = TestLockGuard::acquire();

        let mut line = [b'e'; 241];
        line[..10].copy_from_slice(b"/bin/echo ");
        line[240] = b'\n';

        let mut tp = Tty::zeroed();
        setup_raw(&mut tp);
        assert_eq!(in_process(&mut tp, &line), line.len());
        assert_queue_chars(&tp, &line);
    }

    /// `VTIME` counts tenths of a second, and the port's tick rate is 100, so a
    /// decisecond is ten ticks.
    #[test]
    fn read_timer_ticks_are_tenths_of_a_second() {
        let _lock = TestLockGuard::acquire();

        assert_eq!(read_timer_ticks(0, 100), 0, "VTIME 0 means no timer");
        assert_eq!(read_timer_ticks(1, 100), 10);
        assert_eq!(read_timer_ticks(2, 100), 20);
        // A slower clock still arms a nonzero timer rather than zero ticks.
        assert_eq!(read_timer_ticks(1, 4), 1);
    }

    /// A raw read with `VMIN == 0` and `VTIME > 0` suspends and arms the deadline;
    /// the pump's next wake is what fires it. Without the deadline the read waits
    /// for a byte that never comes.
    #[test]
    fn a_min_time_read_arms_its_deadline() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);
        set_console_line(CONS_MINOR);

        let tp = table_mut(0);
        setup_raw(tp);
        tp.tty_termios.c_cc[VMIN] = 0;
        tp.tty_termios.c_cc[VTIME] = 2;

        // `console_read` is a no-op on the host, so nothing satisfies the read.
        assert_eq!(do_read(CONS_MINOR, 0, 42, 7, 16, 0, 1), EDONTREPLY);

        let tp = table_ref(0);
        assert_eq!(tp.tty_inleft, 16, "the read is held");
        assert_ne!(tp.tty_tmr_exp, 0, "VTIME armed a deadline");
    }

    /// The deadline fires once, forces the pending read to succeed, and clears.
    #[test]
    fn an_expired_read_timer_forces_the_read_to_succeed() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = table_mut(0);
        setup_raw(tp);
        tp.tty_inleft = 16;
        tp.tty_min = 1;
        tp.tty_termios.c_cc[VMIN] = 0;
        tp.tty_termios.c_cc[VTIME] = 2;
        settimer(tp, true);
        let deadline = table_ref(0).tty_tmr_exp;
        assert_eq!(
            deadline, 20,
            "two deciseconds at 100 Hz, from tick 0 on the host"
        );

        // One tick early: still waiting.
        expire_timers_at(deadline - 1);
        assert_eq!(table_ref(0).tty_tmr_exp, deadline, "not fired yet");
        assert_eq!(table_ref(0).tty_min, 1, "still waiting for a byte");

        expire_timers_at(deadline);
        assert_eq!(table_ref(0).tty_tmr_exp, 0, "the timer is spent");
        assert_eq!(table_ref(0).tty_min, 0, "the read may return what it has");
        assert_eq!(table_ref(0).tty_events, 1, "the line wants another pass");
        assert!(
            read_ready_to_reply(table_ref(0)),
            "the expired timer is what lets the zero-byte reply go out"
        );

        // A spent timer does not fire again and does not touch the line.
        table_mut(0).tty_min = 1;
        expire_timers_at(deadline + 1000);
        assert_eq!(table_ref(0).tty_min, 1, "a spent deadline is not a timer");
    }

    /// A deadline can outlive its read (C arms it before the non-blocking check and
    /// `tty_icancel` does not cancel it). Firing then must not clear `tty_min`, or
    /// the next raw read would return immediately.
    #[test]
    fn a_stale_read_timer_leaves_the_next_read_alone() {
        let _lock = TestLockGuard::acquire();
        tty_init(100);

        let tp = table_mut(0);
        setup_raw(tp);
        tp.tty_termios.c_cc[VMIN] = 1;
        tp.tty_termios.c_cc[VTIME] = 1;
        settimer(tp, true);
        let deadline = table_ref(0).tty_tmr_exp;
        assert_eq!(
            deadline, 10,
            "one decisecond at 100 Hz, from tick 0 on the host"
        );

        expire_timers_at(deadline);
        assert_eq!(table_ref(0).tty_tmr_exp, 0, "the deadline still clears");
        assert_eq!(table_ref(0).tty_min, 1, "no read was pending");
    }

    /// C's `handle_events` reply rule: once the queued bytes reach `tty_min` the
    /// read is answered. A zero `tty_min` makes that immediate, which is how a
    /// timed-out read (or a hung-up line) returns zero bytes.
    #[test]
    fn a_zero_min_read_is_ready_to_reply() {
        let _lock = TestLockGuard::acquire();
        let mut tp = Tty::zeroed();
        setup_raw(&mut tp);

        tp.tty_inleft = 16;
        tp.tty_incum = 0;
        tp.tty_min = 1;
        assert!(!read_ready_to_reply(&tp), "VMIN 1 waits for a byte");

        tp.tty_min = 0;
        assert!(
            read_ready_to_reply(&tp),
            "a fired timer completes the read with zero bytes"
        );

        tp.tty_min = 2;
        tp.tty_incum = 1;
        assert!(
            !read_ready_to_reply(&tp),
            "one byte does not satisfy VMIN 2"
        );
        tp.tty_incum = 2;
        assert!(read_ready_to_reply(&tp), "two bytes satisfy VMIN 2");

        tp.tty_min = 0;
        tp.tty_inleft = 0;
        assert!(!read_ready_to_reply(&tp), "no read is held");
    }
}
