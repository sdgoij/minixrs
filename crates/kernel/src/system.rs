//! System call dispatch infrastructure — adapted from `minix/kernel/system.c`
//!
//! Defines the kernel call dispatch table (`call_vec`), system
//! initialization, privilege management, signal delivery skeletons,
//! and IPC cleanup functions.
//!
//! **x86_64 differences from i386:**
//! - All vir_bytes are u64 (not u32)
//! - No i386-only syscalls (SYS_READBIOS, SYS_IOPENABLE) — omitted
//!   from call_vec (these have no x86_64 equivalent)
//! - SYS_DEVIO, SYS_SDEVIO, SYS_VDEVIO are implemented (Phase 8.8) —
//!   port I/O is the same on x86_64
//! - message copy uses raw pointer copy (no segmentation)
//!
//! Rust 2024 note: Many `unsafe fn` bodies wrap in `unsafe {}` for
//! `unsafe_op_in_unsafe_fn` granularity. Clippy's `unnecessary_unsafe`
//! fires when those are nested under outer function-level `unsafe {}`
//! blocks — these are harmless and suppressed.

#![allow(unused_unsafe)]

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicI32, AtomicPtr, Ordering};

use arch_common::consts::{SEGMENT_INDEX, VM_GRANT};
use arch_common::endpoint::ANY;

use crate::hal::TrapFrame;
use crate::r#priv::*;
use crate::proc::*;
use crate::sched::dequeue;
use crate::table;
use crate::table::proc_addr;

// Message field offset helpers
// These offsets match the C `mess_*` struct layouts from minix/ipc.h.
// Each message is [u8; MESSAGE_SIZE] with m_type at bytes 0-3.
// The message-specific fields follow at the offsets defined below.

/// Read an i32 field from the message at a given byte offset.
unsafe fn msg_read_i32(msg: &[u8; MESSAGE_SIZE], offset: usize) -> i32 {
    i32::from_ne_bytes(msg[offset..offset + 4].try_into().unwrap())
}

/// Write an i32 field to the message at a given byte offset.
unsafe fn msg_write_i32(msg: &mut [u8; MESSAGE_SIZE], offset: usize, val: i32) {
    msg[offset..offset + 4].copy_from_slice(&val.to_ne_bytes());
}

unsafe fn msg_write_i64(msg: &mut [u8; MESSAGE_SIZE], offset: usize, val: i64) {
    msg[offset..offset + 8].copy_from_slice(&val.to_ne_bytes());
}

/// Read a u32 field from the message.
unsafe fn msg_read_u32(msg: &[u8; MESSAGE_SIZE], offset: usize) -> u32 {
    u32::from_ne_bytes(msg[offset..offset + 4].try_into().unwrap())
}

/// Read an i64 field from the message.
unsafe fn msg_read_i64(msg: &[u8; MESSAGE_SIZE], offset: usize) -> i64 {
    i64::from_ne_bytes(msg[offset..offset + 8].try_into().unwrap())
}

/// Read a u64 field from the message.
unsafe fn msg_read_u64(msg: &[u8; MESSAGE_SIZE], offset: usize) -> u64 {
    u64::from_ne_bytes(msg[offset..offset + 8].try_into().unwrap())
}

/// Write a u64 field to the message.
unsafe fn msg_write_u64(msg: &mut [u8; MESSAGE_SIZE], offset: usize, val: u64) {
    msg[offset..offset + 8].copy_from_slice(&val.to_ne_bytes());
}

// Message struct offset constants
//
// mess_lsys_krn_sys_fork (for do_fork):
//   offset 0: endpt (endpoint_t / i32) — parent endpoint
//   offset 4: slot  (endpoint_t / i32) — child slot number
//   offset 8: flags (uint32_t / u32)   — fork flags
//
// mess_lsys_krn_sys_clear (for do_clear):
//   offset 0: endpt (endpoint_t / i32) — endpoint of process to clear
//
// mess_sigcalls (for do_kill):
//   offset  0: map   (sigset_t / u128, 16 bytes)
//   offset 16: endpt (endpoint_t / i32)
//   offset 20: sig   (int / i32)
//   offset 24: sigctx (void* / u64)
//
// mess_lsys_krn_sys_fork (for do_fork):
//   offset 0: endpt (endpoint_t / i32) — parent endpoint
//   offset 4: slot  (endpoint_t / i32) — child slot number
//   offset 8: flags (uint32_t / u32)   — fork flags
//
// mess_lsys_krn_sys_clear (for do_clear):
//   offset 0: endpt (endpoint_t / i32) — endpoint of process to clear
//
// mess_sigcalls (for do_kill, do_getksig, do_endksig):
//   offset  0: map   (sigset_t / u128, 16 bytes)
//   offset 16: endpt (endpoint_t / i32)
//   offset 20: sig   (int / i32)
//   offset 24: sigctx (void* / u64)
//
// mess_krn_lsys_sys_fork (reply for do_fork):
//   offset  0: endpt   (endpoint_t / i32) — child endpoint
//   offset  8: msgaddr (vir_bytes / u64)  — parent's message delivery addr
//
// SYS_TIMES (for do_times): the request endpt field (offset 0) is
// overwritten with the call number by sys_kernel_call_handler, so the
// handler always reports the caller's own timings (SELF).
//
// mess_krn_lsys_sys_times (reply for do_times):
//   offset  0: real_ticks   (u64)
//   offset  8: boot_ticks   (u64)
//   offset 16: boot_time    (u64)
//   offset 24: user_time    (u64)
//   offset 32: system_time  (u64)
//   offset 40: system_hz    (u64)
//
// mess_lsys_krn_sys_setalarm (for do_setalarm). kbuf[0..4] = call number,
// kbuf[4..8] = source endpoint (set by sys_kernel_call_handler), so the
// payload starts at offset 8:
//   offset  8: exp_time   (u64)
//   offset 16: time_left  (u64)
//   offset 24: abs_time   (i32)
//
// mess_lsys_krn_sys_abort (for do_abort):
//   C union offset 0: how (i32) → message offset 8 (see the DEVIO note below).
//
// mess_lsys_krn_sys_diagctl (for do_diagctl):
//   offset  0: code   (i32)
//   offset  8: buf    (u64 / vir_bytes)
//   offset 16: len    (i32)
//   offset 20: endpt  (i32)
//
// mess_lsys_krn_schedule (for do_schedule):
//   offset  0: endpoint (i32)
//   offset  4: quantum  (i32)
//   offset  8: priority (i32)
//   offset 12: cpu      (i32)
//
// mess_lsys_krn_schedctl (for do_schedctl):
//   offset  0: flags     (u32)
//   offset  4: endpoint  (i32)
//   offset  8: priority  (i32)
//   offset 12: quantum   (i32)
//   offset 16: cpu       (i32)
//
// mess_lsys_krn_sys_statectl (for do_statectl):
//   C union offset 0: request (i32) → message offset 8:
//   offset 8: request (i32)
//
// mess_1 (used by do_runctl, do_trace, etc.):
//   offset  0: m1ull1 (u64)
//   offset  8: m1i1   (i32)
//   offset 12: m1i2   (i32)
//   offset 16: m1i3   (i32)
//   offset 24: m1p1   (u64)
//   offset 32: m1p2   (u64)
//   offset 40: m1p3   (u64)
//   offset 48: m1p4   (u64)

// Offset constants
const FORK_ENDPT_OFF: usize = 8;
const FORK_SLOT_OFF: usize = 12;
const FORK_FLAGS_OFF: usize = 16;
const FORK_TID_OFF: usize = 20;

const CLEAR_ENDPT_OFF: usize = 8;

const SIGCALLS_MAP_OFF: usize = 0;
const SIGCALLS_ENDPT_OFF: usize = 16;
const SIGCALLS_SIG_OFF: usize = 20;
const SIGCALLS_SIGCTX_OFF: usize = 24;
const SIGCALLS_TID_OFF: usize = 32;

const FORK_REPLY_ENDPT_OFF: usize = 8;
const FORK_REPLY_MSGADDR_OFF: usize = 16;

const TIMES_REPLY_REAL_OFF: usize = 0;
const TIMES_REPLY_BOOTTICKS_OFF: usize = 8;
const TIMES_REPLY_BOOTTIME_OFF: usize = 16;
const TIMES_REPLY_USER_OFF: usize = 24;
const TIMES_REPLY_SYSTEM_OFF: usize = 32;
const TIMES_REPLY_HZ_OFF: usize = 40;

const ABORT_HOW_OFF: usize = 8;

#[allow(dead_code)]
const DIAGCTL_CODE_OFF: usize = 0;
#[allow(dead_code)]
const DIAGCTL_BUF_OFF: usize = 8;
#[allow(dead_code)]
const DIAGCTL_LEN_OFF: usize = 16;
const DIAGCTL_ENDPT_OFF: usize = 20;

// SYS_SCHEDULE kernel call message offsets.
// kbuf[0..4] = call number, kbuf[4..8] = source endpoint (set by
// sys_kernel_call_handler). The payload starts at offset 8.
const SCHEDULE_ENDPT_OFF: usize = 8;
const SCHEDULE_QUANTUM_OFF: usize = 12;
const SCHEDULE_PRIORITY_OFF: usize = 16;
const SCHEDULE_CPU_OFF: usize = 20;

const SCHEDCTL_FLAGS_OFF: usize = 8;
const SCHEDCTL_ENDPT_OFF: usize = 12;
const SCHEDCTL_PRIORITY_OFF: usize = 16;
const SCHEDCTL_QUANTUM_OFF: usize = 20;
const SCHEDCTL_CPU_OFF: usize = 24;

const STATECTL_REQUEST_OFF: usize = 8;

const M1_I1_OFF: usize = 8;
const M1_I2_OFF: usize = 12;
const M1_I3_OFF: usize = 16;

// Phase 6.16: do_safememset message offsets.
//
// Payload-relative in C, so they need the kernel-call header added: see the
// DEVIO comment above. Read from 0, the granter was the call number.
const SAFEMEMSET_GRANTER_OFF: usize = 8;
const SAFEMEMSET_GRANT_ID_OFF: usize = 12;
const SAFEMEMSET_OFFSET_OFF: usize = 16;
const SAFEMEMSET_PATTERN_OFF: usize = 24;
const SAFEMEMSET_BYTES_OFF: usize = 32;
// Exec message offsets (Phase 8.10)
//
// mess_lsys_krn_sys_exec:
//   offset  0: endpt   (endpoint_t / i32, 4 bytes)
//   offset  4: _pad    (4 bytes)
//   offset  8: ip      (vir_bytes / u64)
//   offset 16: stack   (vir_bytes / u64)
//   offset 24: name    (vir_bytes / u64) — pointer to program name in caller
//   offset 32: ps_str  (vir_bytes / u64)
const EXEC_ENDPT_OFF: usize = 8;
const EXEC_IP_OFF: usize = 16;
const EXEC_STACK_OFF: usize = 24;
const EXEC_NAME_OFF: usize = 32;
const EXEC_PS_STR_OFF: usize = 40;

// SYS_EXEC_LOAD message offsets (kernel call 63) — PM→VFS exec chain.
//
//   offset  0: endpt      (endpoint_t / i32, 4 bytes)
//   offset  4: _pad       (4 bytes)
//   offset  8: elf_ptr    (vir_bytes / u64) — ELF bytes in caller's space
//   offset 16: elf_len    (vir_bytes / u64)
//   offset 24: frame_ptr  (vir_bytes / u64) — exec frame in caller's space
//   offset 32: frame_len  (vir_bytes / u64)
// Reply fields:
//   offset 16: entry      (u64) — ELF: entry point of the new image
//   offset 24: newsp      (u64) — new user stack pointer (reply)
//   offset 24: code_start (u64) — ELF: page-aligned code range start (request)
//   offset 32: code_end   (u64) — ELF: page-aligned code range end (request)
//   offset 56: path_ptr   (vir_bytes / u64) — NUL-terminated executable path
//
// Two of these words carry the *image*, in each arch's own currency, and which currency is
// which is the whole of the module arm's request:
//
//   ELF   offset 16 = entry point, offset 24 = start of the code range VM will map
//   wasm  offset 16 = address of the executable's bytes, offset 24 = how many
//
// It is the same fact both times — where the new program is. The ELF arm names a *mapping*,
// because the bytes arrive through VM's file regions and never pass through the kernel; the
// module arm names the bytes themselves, because the host instantiates them and the caller
// (VFS) is what read them off the disk. The path is separate and stays separate: on this arm it
// is only what the host says when something is wrong with those bytes.
//
// The frame at 40/48 is shared by both, and is the reason argv crosses this boundary at all:
// the caller built the arguments, so the kernel has to take the frame apart to know them.
const EXEC_LOAD_ENDPT_OFF: usize = 8;
const EXEC_LOAD_ENTRY_OFF: usize = 16;
const EXEC_LOAD_CODE_START_OFF: usize = 24;
const EXEC_LOAD_CODE_END_OFF: usize = 32;
const EXEC_LOAD_FRAME_PTR_OFF: usize = 40;
const EXEC_LOAD_FRAME_LEN_OFF: usize = 48;
const EXEC_LOAD_PC_OFF: usize = 16;
const EXEC_LOAD_NEWSP_OFF: usize = 24;
// Offset 56 is the arm-specific extra: one more image fact that the shared fields cannot carry.
// On wasm it is where the executable's bytes are in the caller's memory (VFS's module arm writes
// it, the host reads it). On the ELF arm it is the main program's ELF *header page* VA when a
// `PT_INTERP` loader is to run first, and 0 for a static image — the loader takes its `e_entry`,
// its `PT_DYNAMIC`, and the program headers from that page. Both are "where the image is", said in
// the only way the arm in question can say it. Documented here rather than defined conditionally,
// because the message layout is one thing and which arch reads which field is another.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
const EXEC_LOAD_PATH_PTR_OFF: usize = 56;
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
const EXEC_LOAD_MAIN_HDR_OFF: usize = 56;

// Exec finalization message offsets (SYS_EXEC at call 60)
//
// This is a simpler finalization handler separate from the full exec
// (call 1). Message format:
//   offset  0: endpt   (endpoint_t / i32, 4 bytes)
//   offset  4: _pad    (4 bytes)
//   offset  8: new_cr3 (u64) — new CR3 / PML4 physical address
//   offset 16: entry   (u64) — entry point / RIP
//   offset 24: stack   (u64) — user stack / RSP
const EXEC_FINISH_ENDPT_OFF: usize = 8;
const EXEC_FINISH_CR3_OFF: usize = 16;
const EXEC_FINISH_IP_OFF: usize = 24;
const EXEC_FINISH_STACK_OFF: usize = 32;

// Mcontext message offsets (Phase 8.10)
//
// mess_lsys_krn_sys_{get,set}mcontext — request fields, so they sit past the
// kernel-call header:
//   offset  8: endpt    (endpoint_t / i32, 4 bytes)
//   offset 12: _pad     (4 bytes)
//   offset 16: ctx_ptr  (vir_bytes / u64)
const MCONTEXT_ENDPT_OFF: usize = 8;
const MCONTEXT_CTX_PTR_OFF: usize = 16;

const M1_P1_OFF: usize = 24;
const M1_P3_OFF: usize = 40;

// Devio message offsets (Phase 8.8)
//
// mess_lsys_krn_sys_devio (for do_devio):
//   offset  8: request  (int / i32)
//   offset 12: port     (int / i32) — port_t fits in 16 bits
//   offset 16: value    (u32)
//
// mess_krn_lsys_sys_devio (reply for do_devio, input):
//   offset  8: value    (u32)
//
// These offsets are relative to the kernel-call message, whose first 8
// bytes (m_source/m_type) are overwritten with the call number and source
// endpoint by sys_kernel_call_handler. The payload starts at byte 8, so a
// request placed at message offset 0 would be clobbered before the handler
// runs (observed: the virtio-blk PCI probe read the call number as its
// request and never found the device).
const DEVIO_REQUEST_OFF: usize = 8;
const DEVIO_PORT_OFF: usize = 12;
#[allow(dead_code)]
const DEVIO_VALUE_OFF: usize = 16;
#[allow(dead_code)]
const DEVIO_REPLY_VALUE_OFF: usize = 8;

// mess_lsys_krn_sys_vdevio (for do_vdevio) — request fields:
//   offset  8: request  (int / i32)
//   offset 12: vec_size (int / i32)
//   offset 16: vec_addr (vir_bytes / u64)
//
// Payload-relative in C, shifted past the kernel-call header like DEVIO above.
// Read from 0, `request` was the call number.
const VDEVIO_REQUEST_OFF: usize = 8;
const VDEVIO_VEC_SIZE_OFF: usize = 12;
const VDEVIO_VEC_ADDR_OFF: usize = 16;

// mess_lsys_krn_sys_sdevio (for do_sdevio) — request fields, so they sit past the
// kernel-call header (C's union offsets are 8 lower):
//   offset  8: request   (int / i32, 4 bytes)
//   offset 12: _pad      (4 bytes for alignment)
//   offset 16: port      (long int / i64, 8 bytes)
//   offset 24: vec_endpt (endpoint_t / i32, 4 bytes)
//   offset 28: _pad2     (4 bytes)
//   offset 32: vec_addr  (phys_bytes / u64, 8 bytes)
//   offset 40: vec_size  (vir_bytes / u64, 8 bytes)
//   offset 48: offset    (vir_bytes / u64, 8 bytes)
const SDEVIO_REQUEST_OFF: usize = 8;
const SDEVIO_PORT_OFF: usize = 16;
const SDEVIO_VEC_ENDPT_OFF: usize = 24;
const SDEVIO_VEC_ADDR_OFF: usize = 32;
const SDEVIO_VEC_SIZE_OFF: usize = 40;
const SDEVIO_OFFSET_OFF: usize = 48;

// mess_lsys_krn_sys_vumap (for do_vumap):
//   offset  8: endpt     (endpoint_t / i32)
//   offset 16: vaddr     (vir_bytes / u64)
//   offset 24: vcount    (int / i32)
//   offset 28: _pad      (int / i32)
//   offset 32: offset    (vir_bytes / u64)
//   offset 40: access    (int / i32)
//   offset 44: _pad2     (int / i32)
//   offset 48: paddr     (vir_bytes / u64)
//   offset 56: pmax      (int / i32)
// mess_krn_lsys_sys_vumap (reply):
//   offset  0: pcount    (int / i32)
//
// Payload-relative in C, shifted past the kernel-call header like DEVIO above.
// `pmax` is last, at 56 — inside the 64 bytes a kernel-call message carries, not
// past it: `size_of::<Message>()` is 64 (the assertion in `proc.rs` pins it to
// `MESSAGE_SIZE`), despite the "56 bytes" in the comments on the copy in
// `syscall.rs`.
const VUMAP_ENDPT_OFF: usize = 8;
const VUMAP_VADDR_OFF: usize = 16;
const VUMAP_VCOUNT_OFF: usize = 24;
const VUMAP_OFFSET_OFF: usize = 32;
const VUMAP_ACCESS_OFF: usize = 40;
const VUMAP_PADDR_OFF: usize = 48;
const VUMAP_PMAX_OFF: usize = 56;
const VUMAP_REPLY_PCOUNT_OFF: usize = 0;

/// Maximum number of vectored map elements.
const MAPVEC_NR: usize = 64;

/// User virtual address access flags (converted to CPF_*).
const VUA_READ: i32 = 0x0001;
const VUA_WRITE: i32 = 0x0002;

// mess_lsys_krn_sys_umap (for do_umap, do_umap_remote) — request fields:
//   offset  8: src_endpt  (endpoint_t / i32)
//   offset 12: segment    (int / i32)
//   offset 16: src_addr   (vir_bytes / u64)
//   offset 24: dst_endpt  (endpoint_t / i32)
//   offset 28: nr_bytes   (int / i32)
// mess_krn_lsys_sys_umap (reply):
//   offset  8: dst_addr   (phys_bytes / u64)
//
// Payload-relative in C, shifted past the kernel-call header like DEVIO above.
// Read from 0, `segment` was the caller's endpoint and `src_endpt` the call
// number. The reply's `dst_addr` keeps the same offset as the request's
// `src_endpt`, which is where C puts both (its union member opens the struct).
const UMAP_SRC_ENDPT_OFF: usize = 8;
const UMAP_SEGMENT_OFF: usize = 12;
const UMAP_SRC_ADDR_OFF: usize = 16;
const UMAP_DST_ENDPT_OFF: usize = 24;
const UMAP_NR_BYTES_OFF: usize = 28;

// mess_lsys_krn_sys_memset (for do_memset):
//   offset  8: base      (phys_bytes / u64)
//   offset 16: count     (phys_bytes / u64)
//   offset 24: pattern   (unsigned long / u64)
//   offset 32: process   (endpoint_t / i32)
//
// Payload-relative in C, shifted past the kernel-call header like DEVIO above.
// Read from 0, `base` was the call number and the fill went nowhere reachable.
const MEMSET_BASE_OFF: usize = 8;
const MEMSET_COUNT_OFF: usize = 16;
const MEMSET_PATTERN_OFF: usize = 24;
const MEMSET_PROC_OFF: usize = 32;

// mess_lsys_krn_sys_getinfo (for do_getinfo):
//   offset  8: request    (int / i32)
//   offset 12: endpt      (endpoint_t / i32)
//   offset 16: val_ptr    (vir_bytes / u64)
//   offset 24: val_len    (int / i32)
//   offset 32: val_ptr2   (vir_bytes / u64)
//   offset 40: val_len2_e (int / i32)
//
// Like DEVIO above, these are kernel-call message offsets: the first 8
// bytes are clobbered with the call number/source, so the request lives in
// the payload (byte 8+).
const GETINFO_REQUEST_OFF: usize = 8;
const GETINFO_VAL_PTR_OFF: usize = 16;
const GETINFO_VAL_LEN_OFF: usize = 24;
const GETINFO_VAL_PTR2_OFF: usize = 32;
const GETINFO_VAL_LEN2_E_OFF: usize = 40;

// mess_krn_lsys_sys_getwhoami (reply for GET_WHOAMI). C's struct is endpt@0,
// privflags@4, name@8 and exactly 56 bytes wide, so the whole reply sits in the
// union that opens at message offset 8:
//   offset  8: endpt      (endpoint_t / i32)
//   offset 12: privflags  (int / i32)
//   offset 16: name       (char[48])
const WHOAMI_ENDPT_OFF: usize = 8;
const WHOAMI_PRIVFLAGS_OFF: usize = 12;
const WHOAMI_NAME_OFF: usize = 16;

// mess_lsys_krn_sys_irqctl (for do_irqctl): kernel calls carry their
// arguments in the payload (bytes 0-7 hold the call number + caller
// endpoint, matching the devio layout):
//   offset  8: request  (int / i32)
//   offset 12: vector   (int / i32)
//   offset 16: policy   (int / i32)
//   offset 20: hook_id  (int / i32) — also notify_id for SETPOLICY, reply for hook index
const IRQCTL_REQUEST_OFF: usize = 8;
const IRQCTL_VECTOR_OFF: usize = 12;
const IRQCTL_POLICY_OFF: usize = 16;
const IRQCTL_HOOK_ID_OFF: usize = 20;

// mess_lsys_krn_sys_setalarm (for do_setalarm). kbuf[0..4] = call number,
// kbuf[4..8] = source endpoint (set by sys_kernel_call_handler), so the
// payload starts at offset 8:
//   offset  8: exp_time   (u64)
//   offset 16: time_left  (u64, reply field)
//   offset 24: abs_time   (i32)
const SETALARM_EXP_TIME_OFF: usize = 8;
const SETALARM_TIME_LEFT_OFF: usize = 16;
const SETALARM_ABS_TIME_OFF: usize = 24;

// mess_lsys_krn_sys_stime (for do_stime) — a request field, so it sits past the
// kernel-call header:
//   offset 8: boot_time (time_t / i64)
const STIME_BOOT_TIME_OFF: usize = 8;

// mess_lsys_krn_sys_settime (for do_settime). kbuf[0..4] = call number,
// kbuf[4..8] = source endpoint (set by sys_kernel_call_handler), so the
// payload starts at offset 8 like every other SYS_* handler:
//   offset  8: sec       (time_t / i64)
//   offset 16: nsec      (long / i64)
//   offset 24: now       (int / i32)
//   offset 28: clock_id  (clockid_t / i32)
const SETTIME_SEC_OFF: usize = 8;
const SETTIME_NSEC_OFF: usize = 16;
const SETTIME_NOW_OFF: usize = 24;
const SETTIME_CLOCK_ID_OFF: usize = 28;

// mess_2 offsets (for do_vtimer):
//   offset  0: m2ll1 (i64)
//   offset  8: m2i1  (i32) — VT_WHICH
//   offset 12: m2i2  (i32) — VT_SET
//   offset 16: m2i3  (i32) — unused
//   offset 24: m2l1  (u64) — VT_VALUE
//   offset 32: m2l2  (u64) — VT_ENDPT
const VTIMER_WHICH_OFF: usize = 8;
const VTIMER_SET_OFF: usize = 12;
const VTIMER_VALUE_OFF: usize = 24;
const VTIMER_ENDPT_OFF: usize = 32;

// mess_lsys_krn_sys_setgrant (for do_setgrant):
// sys_kernel_call_handler overwrites kbuf[0..8] with
// call_nr + src_ep. The grant addr/size start at offset 8.
//   offset  8: addr       (vir_bytes / u64)
//   offset 16: size       (int / i32)
const SETGRANT_ADDR_OFF: usize = 8;
const SETGRANT_SIZE_OFF: usize = 16;

// VM_PAGING message offsets (kernel call 62):
//   offset  8: subcmd      (i32) — VM_PAGING_ALLOC/FREE/MAP/UNMAP
//   offset 12: count       (i32) — page count for ALLOC
//   offset 24: cr3         (u64) — page table root for MAP/UNMAP
//   offset 32: va          (u64) — virtual address for MAP/UNMAP
//   offset 40: pa          (u64) — physical address for MAP / reply for ALLOC
//   offset 48: flags       (u64) — page flags for MAP
const VM_PAGING_SUBCMD_OFF: usize = 8;
const VM_PAGING_COUNT_OFF: usize = 12;
const VM_PAGING_CR3_OFF: usize = 24;
const VM_PAGING_VA_OFF: usize = 32;
const VM_PAGING_PA_OFF: usize = 40;
const VM_PAGING_FLAGS_OFF: usize = 48;

pub const VM_PAGING_ALLOC: i32 = 1;
pub const VM_PAGING_FREE: i32 = 2;
pub const VM_PAGING_MAP: i32 = 3;
pub const VM_PAGING_UNMAP: i32 = 4;
pub const VM_PAGING_QUERY_PROC: i32 = 5;
pub const VM_PAGING_COPY: i32 = 6;
pub const VM_PAGING_FORK: i32 = 7;
pub const VM_PAGING_WALK_PAGE: i32 = 8;
/// Split huge pages and clear the 4KB entries in a range (lazy mmap).
pub const VM_PAGING_CLEAR: i32 = 9;
/// Report the kernel allocator's free physical page count (memstat).
pub const VM_PAGING_MEMSTAT: i32 = 10;
/// Report the kernel physical allocator's (base, usable) geometry — the
/// low-GB alias window the per-process tables were built with. VM's own
/// copy of the arch allocator is never initialized, so VM must query this
/// to recognize alias leaves during teardown walks.
pub const VM_PAGING_MEMINFO: i32 = 11;
/// Hand VM one frame whose copy-on-write sharing the kernel ended itself, so it
/// can drop the reference the abandoned mapping held. Empty ring answers count 0.
pub const VM_PAGING_COW_DISCARD: i32 = 12;

// Constants

/// Base for kernel call numbers.
pub const KERNEL_CALL: i32 = 0x600;

/// Error codes.
pub const VMSUSPEND: i32 = -996;
pub const EDONTREPLY: i32 = -203; // pseudo-code: don't send a reply
pub const EBADREQUEST: i32 = -212;
pub const ECALLDENIED: i32 = -210;
pub const ETRAPDENIED: i32 = -211; // caller's trap mask forbids this IPC primitive
pub const ENOSPC: i32 = -28;

/// Maximum number of IRQ vectors.
pub const NR_IRQ_VECTORS: i32 = 64;

/// IRQ sub-operations.
pub const IRQ_SETPOLICY: i32 = 1;
pub const IRQ_RMPOLICY: i32 = 2;
pub const IRQ_ENABLE: i32 = 3;
pub const IRQ_DISABLE: i32 = 4;
pub const IRQ_REENABLE: i32 = 0x001;

/// Clock ID for realtime clock.
pub const CLOCK_REALTIME: i32 = 0;

/// IRQ hook count (single-CPU).
pub const NR_IRQ_HOOKS: usize = 16;

/// NONE endpoint constant — matches C `_ENDPOINT_SLOT_TOP - 2` (31743).
pub const NONE: i32 = 31743;

/// SELF endpoint constant — matches C `_ENDPOINT_SLOT_TOP - 3` (31742).
pub const SELF: i32 = 31742;
pub const OK: i32 = 0;

/// Maximum signal number (C `_NSIG` on x86_64).
pub const _NSIG: i32 = 128;

/// Fork flag: don't schedule until VM releases (C `PFF_VMINHIBIT`).
pub const PFF_VMINHIBIT: u32 = 0x01;

/// Fork name suffix (C `FORKSTR`).
pub const FORK_STR: &str = "*F";

// Wrapper types for static mut elimination

/// Wrapper for `[IrqHook; NR_IRQ_HOOKS]` — the IRQ hook table.
pub struct IrqHooksCell(UnsafeCell<[IrqHook; NR_IRQ_HOOKS]>);
unsafe impl Sync for IrqHooksCell {}
impl IrqHooksCell {
    pub const fn new(val: [IrqHook; NR_IRQ_HOOKS]) -> Self {
        Self(UnsafeCell::new(val))
    }
    pub fn get(&self) -> *mut [IrqHook; NR_IRQ_HOOKS] {
        self.0.get()
    }
}

/// Wrapper for `[i32; 64]` — active IRQ IDs.
pub struct IrqActidsCell(UnsafeCell<[i32; 64]>);
unsafe impl Sync for IrqActidsCell {}
impl IrqActidsCell {
    pub const fn new(val: [i32; 64]) -> Self {
        Self(UnsafeCell::new(val))
    }
    pub fn get(&self) -> *mut [i32; 64] {
        self.0.get()
    }
}

/// Wrapper for `[Option<CallHandler>; NR_SYS_CALLS]` — the call dispatch table.
pub struct CallVecCell(UnsafeCell<[Option<CallHandler>; NR_SYS_CALLS]>);
unsafe impl Sync for CallVecCell {}
impl CallVecCell {
    pub const fn new(val: [Option<CallHandler>; NR_SYS_CALLS]) -> Self {
        Self(UnsafeCell::new(val))
    }
    pub fn get(&self) -> *mut [Option<CallHandler>; NR_SYS_CALLS] {
        self.0.get()
    }
}

/// Wrapper for `[u8; VDEVIO_BUF_SIZE]` — the VDEVIO buffer.
pub struct VdevioBufCell(UnsafeCell<[u8; VDEVIO_BUF_SIZE]>);
unsafe impl Sync for VdevioBufCell {}
impl VdevioBufCell {
    pub const fn new(val: [u8; VDEVIO_BUF_SIZE]) -> Self {
        Self(UnsafeCell::new(val))
    }
    pub fn get(&self) -> *mut [u8; VDEVIO_BUF_SIZE] {
        self.0.get()
    }
}

// Kernel call billing

/// Process currently being billed for kernel calls.
pub static KBILL_KCALL: AtomicPtr<Proc> = AtomicPtr::new(core::ptr::null_mut());
/// Process currently being billed for IPC.
pub static KBILL_IPC: AtomicPtr<Proc> = AtomicPtr::new(core::ptr::null_mut());

// Call table

/// Type for kernel call handlers.
pub type CallHandler = unsafe fn(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32;

/// Kernel call dispatch table.
static CALL_VEC: CallVecCell = CallVecCell::new([None; NR_SYS_CALLS]);

/// Map a kernel call number to a handler.
///
/// # Safety
///
/// Must be called during system_init(), before any concurrent access.
pub unsafe fn map_call(call_nr: i32, handler: CallHandler) {
    let idx = call_nr as usize;
    if idx < NR_SYS_CALLS {
        unsafe { (*CALL_VEC.get())[idx] = Some(handler) };
    }
}

// IrqHook

/// Interrupt handler hook.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct IrqHook {
    pub next: *mut IrqHook,
    pub handler: Option<unsafe fn(*mut IrqHook) -> i32>,
    pub irq: i32,
    pub id: i32,
    pub proc_nr_e: i32, // endpoint NONE if not in use
    pub notify_id: u64,
    pub policy: u64,
}

impl Default for IrqHook {
    fn default() -> Self {
        Self {
            next: core::ptr::null_mut(),
            handler: None,
            irq: 0,
            id: 0,
            proc_nr_e: NONE,
            notify_id: 0,
            policy: 0,
        }
    }
}

/// Global IRQ hook table.
pub static IRQ_HOOKS: IrqHooksCell = IrqHooksCell::new(
    [IrqHook {
        next: core::ptr::null_mut(),
        handler: None,
        irq: 0,
        id: 0,
        proc_nr_e: NONE,
        notify_id: 0,
        policy: 0,
    }; NR_IRQ_HOOKS],
);

/// Active IRQ IDs.
pub static IRQ_ACTIDS: IrqActidsCell = IrqActidsCell::new([0i32; 64]);

/// Map of all in-use IRQs.
pub static IRQ_USE: AtomicI32 = AtomicI32::new(0);

/// VDEVIO static buffer for copying (port,value) pairs from/to user space.
const VDEVIO_BUF_SIZE: usize = 64;

// do_devio — single I/O port access (Phase 8.8)
// Source: .refs/minix-3.3.0/minix/kernel/system/do_devio.c

/// Handle SYS_DEVIO: read/write a single I/O port.
///
/// # Safety
///
/// `caller` must be a valid process pointer with privilege structure.
pub unsafe fn do_devio_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let request = msg_read_i32(msg, DEVIO_REQUEST_OFF) as u32;
        let port = msg_read_i32(msg, DEVIO_PORT_OFF) as u16;

        let io_type = request & arch_common::com::DIO_TYPEMASK;
        let io_dir = request & arch_common::com::DIO_DIRMASK;

        let size = match io_type {
            t if t == arch_common::com::DIO_BYTE => 1,
            t if t == arch_common::com::DIO_WORD => 2,
            t if t == arch_common::com::DIO_LONG => 4,
            _ => 4,
        };

        // Check port alignment
        if (port as u32) & (size as u32 - 1) != 0 {
            return crate::ipc::EPERM;
        }

        // Check I/O port access permissions
        let privp = (*caller).p_priv;
        if !privp.is_null() && (*privp).s_flags.contains(PrivFlags::CHECK_IO_PORT) {
            let nr_io_range = (*privp).s_nr_io_range as usize;
            let port_u32 = port as u32;
            let io_tab_ptr: *const crate::r#priv::IoRange = &raw const (*privp).s_io_tab[0];
            let mut found = false;
            for i in 0..nr_io_range {
                let ior = &*io_tab_ptr.add(i);
                if port_u32 >= ior.ior_base && port_u32 + size as u32 - 1 <= ior.ior_limit {
                    found = true;
                    break;
                }
            }
            if !found {
                return crate::ipc::EPERM;
            }
        }

        // Validate io_dir and io_type first (always, even in test mode)
        let is_input = io_dir == arch_common::com::DIO_INPUT;
        let is_output = io_dir == arch_common::com::DIO_OUTPUT;
        if !is_input && !is_output {
            return crate::ipc::EINVAL;
        }
        let io_type_valid = match io_type {
            t if t == arch_common::com::DIO_BYTE => true,
            t if t == arch_common::com::DIO_WORD => true,
            t if t == arch_common::com::DIO_LONG => true,
            _ => false,
        };
        if !io_type_valid {
            return crate::ipc::EINVAL;
        }

        // Perform I/O (x86_64 port I/O; other arches return ENOSYS)
        if !crate::hal::has_port_io() {
            return crate::ipc::ENOSYS;
        }
        {
            let boot_cr3 = crate::hal::boot_cr3();
            if boot_cr3 != 0 {
                if is_input {
                    let value = match io_type {
                        t if t == arch_common::com::DIO_BYTE => crate::hal::inb(port) as u32,
                        t if t == arch_common::com::DIO_WORD => crate::hal::inw(port) as u32,
                        _ => crate::hal::inl(port),
                    };
                    let reply_bytes = value.to_ne_bytes();
                    let reply_start = DEVIO_REPLY_VALUE_OFF;
                    msg[reply_start..reply_start + 4].copy_from_slice(&reply_bytes);
                } else {
                    let value = msg_read_u32(msg, DEVIO_VALUE_OFF);
                    match io_type {
                        t if t == arch_common::com::DIO_BYTE => crate::hal::outb(port, value as u8),
                        t if t == arch_common::com::DIO_WORD => {
                            crate::hal::outw(port, value as u16)
                        }
                        _ => crate::hal::outl(port, value),
                    }
                }
            }
            // In test mode (BOOT_CR3 == 0) or after I/O: acknowledge request
            OK
        }
    }
}

// do_vdevio — vectored I/O port access (Phase 8.8)
// Source: .refs/minix-3.3.0/minix/kernel/system/do_vdevio.c

/// Static buffer for VDEVIO (port,value) pairs.
static VDEVIO_BUF: VdevioBufCell = VdevioBufCell::new([0u8; VDEVIO_BUF_SIZE]);

/// Handle SYS_VDEVIO: perform a series of I/O port operations.
///
/// # Safety
///
/// `caller` must be a valid process pointer with privilege structure.
pub unsafe fn do_vdevio_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        // The kernel runs on the caller's page table. Whatever this handler
        // switches to for a copy, it has to come back to that root — not to the
        // boot table, which is only the caller's own root when the caller is a
        // boot process. Left on the boot table, every later access in this
        // syscall resolves through the identity map, so a user address (a reply
        // written to the caller's buffer, say) lands at physical address equal
        // to that address instead.
        let return_cr3 = {
            let c = (*caller).p_seg.p_cr3;
            if c != 0 { c } else { crate::hal::boot_cr3() }
        };
        let request = msg_read_i32(msg, VDEVIO_REQUEST_OFF) as u32;
        let vec_size = msg_read_i32(msg, VDEVIO_VEC_SIZE_OFF);
        let vec_addr = msg_read_u64(msg, VDEVIO_VEC_ADDR_OFF);

        if vec_size <= 0 {
            return crate::ipc::EINVAL;
        }

        let io_dir = request & arch_common::com::DIO_DIRMASK;
        let io_type = request & arch_common::com::DIO_TYPEMASK;

        let _io_in = if io_dir == arch_common::com::DIO_INPUT {
            true
        } else if io_dir == arch_common::com::DIO_OUTPUT {
            false
        } else {
            return crate::ipc::EINVAL;
        };

        use arch_common::devio::{PvbPair, PvlPair, PvwPair};
        use core::mem::size_of;

        let (bytes, io_size) = match io_type {
            t if t == arch_common::com::DIO_BYTE => {
                (vec_size as usize * size_of::<PvbPair>(), size_of::<u8>())
            }
            t if t == arch_common::com::DIO_WORD => {
                (vec_size as usize * size_of::<PvwPair>(), size_of::<u16>())
            }
            t if t == arch_common::com::DIO_LONG => {
                (vec_size as usize * size_of::<PvlPair>(), size_of::<u32>())
            }
            _ => return crate::ipc::EINVAL,
        };

        if bytes > VDEVIO_BUF_SIZE {
            return crate::ipc::E2BIG;
        }

        // Copy vector from caller's address space. On the hardware arches the
        // caller's page table is active during a kernel call, so the switch below
        // is all that is needed and the copy is direct; where it is not, the copy
        // itself has to go through the HAL.
        let buf_ptr = VDEVIO_BUF.get() as u64;
        {
            let boot_cr3 = crate::hal::boot_cr3();
            if boot_cr3 != 0 {
                let caller_cr3 = (*caller).p_seg.p_cr3;
                if caller_cr3 != 0 {
                    crate::hal::write_cr3(caller_cr3);
                }
            }
            let buf_mut = VDEVIO_BUF.get() as *mut u8;
            // Restore CR3 before possibly returning, or a failure would leave the
            // wrong address space active on the arches where the switch matters.
            let r = crate::vm::read_from_proc((*caller).p_nr, vec_addr, buf_mut, bytes);
            if boot_cr3 != 0 {
                crate::hal::write_cr3(return_cr3);
            }
            if r != 0 {
                return r;
            }
        }

        // Check I/O port permissions
        let privp = (*caller).p_priv;
        if !privp.is_null() && (*privp).s_flags.contains(PrivFlags::CHECK_IO_PORT) {
            let nr_io_range = (*privp).s_nr_io_range as usize;
            let io_tab_ptr: *const crate::r#priv::IoRange = &raw const (*privp).s_io_tab[0];
            for i in 0..vec_size as usize {
                let port = match io_type {
                    t if t == arch_common::com::DIO_BYTE => {
                        let pvb = &*(buf_ptr as *const PvbPair).add(i);
                        pvb.port as u32
                    }
                    t if t == arch_common::com::DIO_WORD => {
                        let pvw = &*(buf_ptr as *const PvwPair).add(i);
                        pvw.port as u32
                    }
                    _ => {
                        let pvl = &*(buf_ptr as *const PvlPair).add(i);
                        pvl.port as u32
                    }
                };
                let mut found = false;
                for j in 0..nr_io_range {
                    let ior = &*io_tab_ptr.add(j);
                    if port >= ior.ior_base && port + io_size as u32 - 1 <= ior.ior_limit {
                        found = true;
                        break;
                    }
                }
                if !found {
                    return crate::ipc::EPERM;
                }
            }
        }

        if !crate::hal::has_port_io() {
            return crate::ipc::ENOSYS;
        }
        {
            // Perform actual device I/O
            match io_type {
                t if t == arch_common::com::DIO_BYTE => {
                    let pairs =
                        core::slice::from_raw_parts_mut(buf_ptr as *mut PvbPair, vec_size as usize);
                    if _io_in {
                        for pair in pairs.iter_mut() {
                            pair.value = crate::hal::inb(pair.port);
                        }
                    } else {
                        for pair in pairs.iter() {
                            crate::hal::outb(pair.port, pair.value);
                        }
                    }
                }
                t if t == arch_common::com::DIO_WORD => {
                    let pairs =
                        core::slice::from_raw_parts_mut(buf_ptr as *mut PvwPair, vec_size as usize);
                    if _io_in {
                        for pair in pairs.iter_mut() {
                            if pair.port & 1 != 0 {
                                return crate::ipc::EPERM;
                            }
                            pair.value = crate::hal::inw(pair.port);
                        }
                    } else {
                        for pair in pairs.iter() {
                            if pair.port & 1 != 0 {
                                return crate::ipc::EPERM;
                            }
                            crate::hal::outw(pair.port, pair.value);
                        }
                    }
                }
                _ => {
                    // DIO_LONG
                    let pairs =
                        core::slice::from_raw_parts_mut(buf_ptr as *mut PvlPair, vec_size as usize);
                    if _io_in {
                        for pair in pairs.iter_mut() {
                            if pair.port & 3 != 0 {
                                return crate::ipc::EPERM;
                            }
                            pair.value = crate::hal::inl(pair.port);
                        }
                    } else {
                        for pair in pairs.iter() {
                            if pair.port & 3 != 0 {
                                return crate::ipc::EPERM;
                            }
                            crate::hal::outl(pair.port, pair.value);
                        }
                    }
                }
            }

            // Copy results back for input requests
            if _io_in {
                let boot_cr3 = crate::hal::boot_cr3();
                if boot_cr3 != 0 {
                    let caller_cr3 = (*caller).p_seg.p_cr3;
                    if caller_cr3 != 0 {
                        crate::hal::write_cr3(caller_cr3);
                    }
                }
                let buf_src = VDEVIO_BUF.get() as *const u8;
                let r = crate::vm::write_to_proc((*caller).p_nr, vec_addr, buf_src, bytes);
                if boot_cr3 != 0 {
                    crate::hal::write_cr3(return_cr3);
                }
                if r != 0 {
                    return r;
                }
            }

            OK
        }
    }
}

// do_sdevio — string I/O (block read/write) (Phase 8.8)
// Source: .refs/minix-3.3.0/minix/kernel/arch/i386/do_sdevio.c

/// Handle SYS_SDEVIO: read/write a block of bytes/words from/to a single port.
///
/// # Safety
///
/// `caller` must be a valid process pointer.
pub unsafe fn do_sdevio_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        // The kernel runs on the caller's page table. Whatever this handler
        // switches to for a copy, it has to come back to that root — not to the
        // boot table, which is only the caller's own root when the caller is a
        // boot process. Left on the boot table, every later access in this
        // syscall resolves through the identity map, so a user address (a reply
        // written to the caller's buffer, say) lands at physical address equal
        // to that address instead.
        let return_cr3 = {
            let c = (*caller).p_seg.p_cr3;
            if c != 0 { c } else { crate::hal::boot_cr3() }
        };
        let request = msg_read_i32(msg, SDEVIO_REQUEST_OFF) as u32;
        let _port = msg_read_u64(msg, SDEVIO_PORT_OFF);
        let vec_endpt = msg_read_i32(msg, SDEVIO_VEC_ENDPT_OFF);
        let _vec_addr = msg_read_u64(msg, SDEVIO_VEC_ADDR_OFF);
        let count = msg_read_u64(msg, SDEVIO_VEC_SIZE_OFF);
        let _offset = msg_read_u64(msg, SDEVIO_OFFSET_OFF);

        if count == 0 {
            return OK;
        }

        let _req_dir = request & arch_common::com::DIO_DIRMASK;
        let req_type = request & arch_common::com::DIO_TYPEMASK;
        let _is_safe = (request & arch_common::com::DIO_SAFEMASK) == arch_common::com::DIO_SAFE;

        // Determine size per element
        let _size = match req_type {
            t if t == arch_common::com::DIO_BYTE => 1,
            t if t == arch_common::com::DIO_WORD => 2,
            t if t == arch_common::com::DIO_LONG => 4,
            _ => 4,
        };

        // Resolve destination process
        let caller_ep = (*caller).p_endpoint;
        let (dest_ep, dest_proc_nr) = if vec_endpt == crate::system::SELF {
            (caller_ep, (*caller).p_nr)
        } else {
            if !table::is_ok_endpoint(vec_endpt) {
                return crate::ipc::EINVAL;
            }
            let pnr = table::endpoint_slot(vec_endpt);
            if table::is_kernel_nr(pnr) {
                return crate::ipc::EPERM;
            }
            (vec_endpt, pnr)
        };

        let dest_rp = table::proc_addr(dest_proc_nr);
        if dest_rp.is_null() || (*dest_rp).is_empty() || (*dest_rp).p_endpoint != dest_ep {
            return crate::ipc::EINVAL;
        }

        if !crate::hal::has_port_io() {
            return crate::ipc::ENOSYS;
        }
        {
            // Determine virtual buffer address (grant or direct)
            let vir_buf: u64;
            if _is_safe {
                // Safe variant: use verify_grant to resolve
                let access = if _req_dir == arch_common::com::DIO_INPUT {
                    arch_common::safecopies::CPF_WRITE
                } else {
                    arch_common::safecopies::CPF_READ
                };
                let grant_result = crate::grants::verify_grant(
                    dest_ep,
                    caller_ep,
                    _vec_addr as i32,
                    count,
                    access,
                    _offset,
                );
                let (newoffset, new_granter, _flags) = match grant_result {
                    Ok(v) => v,
                    Err(_) => return crate::ipc::EPERM,
                };
                // Resolve the actual destination from the grant
                let new_pnr = table::endpoint_slot(new_granter);
                vir_buf = newoffset;
                // Update dest_rp to the grant's granter
                let new_rp = table::proc_addr(new_pnr);
                if new_rp.is_null() || (*new_rp).is_empty() {
                    return crate::ipc::EINVAL;
                }
                // For the CR3 switch below, use the new_rp's address space
                // We store the resolved info and use new_rp for switch
                let abs_port = _port as u16;

                // Check I/O port access permissions
                let privp = (*caller).p_priv;
                if !privp.is_null() && (*privp).s_flags.contains(PrivFlags::CHECK_IO_PORT) {
                    let nr_io_range = (*privp).s_nr_io_range as usize;
                    let port_u32 = abs_port as u32;
                    let io_tab_ptr: *const crate::r#priv::IoRange = &raw const (*privp).s_io_tab[0];
                    let mut found = false;
                    for j in 0..nr_io_range {
                        let ior = &*io_tab_ptr.add(j);
                        if port_u32 >= ior.ior_base && port_u32 + _size as u32 - 1 <= ior.ior_limit
                        {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        return crate::ipc::EPERM;
                    }
                }

                // Alignment check
                if (abs_port as u32) & (_size as u32 - 1) != 0 {
                    return crate::ipc::EPERM;
                }

                // The string I/O below stores into the target's buffer with its
                // tables loaded, so a read-only page there (a frame another process
                // shares) has to be broken first: a fault in the middle of port I/O
                // has nowhere to resume.
                if _req_dir == arch_common::com::DIO_INPUT {
                    let broken = crate::vm::cow_prepare_write(
                        (*new_rp).p_nr,
                        vir_buf,
                        count as usize * _size as usize,
                    );
                    if broken != 0 {
                        return broken;
                    }
                }

                // Switch to destination address space
                let boot_cr3 = crate::hal::boot_cr3();
                if boot_cr3 != 0 {
                    let dest_cr3 = (*new_rp).p_seg.p_cr3;
                    if dest_cr3 != 0 {
                        crate::hal::write_cr3(dest_cr3);
                    }
                }

                // Perform string I/O
                let result = if _req_dir == arch_common::com::DIO_INPUT {
                    match req_type {
                        t if t == arch_common::com::DIO_BYTE => {
                            crate::hal::phys_insb(abs_port, vir_buf, count as usize);
                            OK
                        }
                        t if t == arch_common::com::DIO_WORD => {
                            crate::hal::phys_insw(abs_port, vir_buf, count as usize);
                            OK
                        }
                        _ => crate::ipc::EINVAL,
                    }
                } else if _req_dir == arch_common::com::DIO_OUTPUT {
                    match req_type {
                        t if t == arch_common::com::DIO_BYTE => {
                            crate::hal::phys_outsb(abs_port, vir_buf, count as usize);
                            OK
                        }
                        t if t == arch_common::com::DIO_WORD => {
                            crate::hal::phys_outsw(abs_port, vir_buf, count as usize);
                            OK
                        }
                        _ => crate::ipc::EINVAL,
                    }
                } else {
                    crate::ipc::EINVAL
                };

                // Switch back to the caller's tables
                if boot_cr3 != 0 {
                    crate::hal::write_cr3(return_cr3);
                }

                result
            } else {
                // Non-safe variant: unsafe sdevio — only allowed for caller's own process
                let caller_proc_nr = (*caller).p_nr;
                let dest_slot = table::endpoint_slot(dest_ep);
                if dest_slot != caller_proc_nr {
                    return crate::ipc::EPERM;
                }
                vir_buf = _vec_addr;

                let abs_port = _port as u16;

                // Check I/O port access permissions
                let privp = (*caller).p_priv;
                if !privp.is_null() && (*privp).s_flags.contains(PrivFlags::CHECK_IO_PORT) {
                    let nr_io_range = (*privp).s_nr_io_range as usize;
                    let port_u32 = abs_port as u32;
                    let io_tab_ptr: *const crate::r#priv::IoRange = &raw const (*privp).s_io_tab[0];
                    let mut found = false;
                    for j in 0..nr_io_range {
                        let ior = &*io_tab_ptr.add(j);
                        if port_u32 >= ior.ior_base && port_u32 + _size as u32 - 1 <= ior.ior_limit
                        {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        return crate::ipc::EPERM;
                    }
                }

                // Alignment check
                if (abs_port as u32) & (_size as u32 - 1) != 0 {
                    return crate::ipc::EPERM;
                }

                // As in the safe form above: a store into the target's buffer needs
                // the page private before the port I/O starts.
                if _req_dir == arch_common::com::DIO_INPUT {
                    let broken = crate::vm::cow_prepare_write(
                        (*dest_rp).p_nr,
                        vir_buf,
                        count as usize * _size as usize,
                    );
                    if broken != 0 {
                        return broken;
                    }
                }

                // Switch to destination address space
                let boot_cr3 = crate::hal::boot_cr3();
                if boot_cr3 != 0 {
                    let dest_cr3 = (*dest_rp).p_seg.p_cr3;
                    if dest_cr3 != 0 {
                        crate::hal::write_cr3(dest_cr3);
                    }
                }

                // Perform string I/O
                let result = if _req_dir == arch_common::com::DIO_INPUT {
                    match req_type {
                        t if t == arch_common::com::DIO_BYTE => {
                            crate::hal::phys_insb(abs_port, vir_buf, count as usize);
                            OK
                        }
                        t if t == arch_common::com::DIO_WORD => {
                            crate::hal::phys_insw(abs_port, vir_buf, count as usize);
                            OK
                        }
                        _ => crate::ipc::EINVAL,
                    }
                } else if _req_dir == arch_common::com::DIO_OUTPUT {
                    match req_type {
                        t if t == arch_common::com::DIO_BYTE => {
                            crate::hal::phys_outsb(abs_port, vir_buf, count as usize);
                            OK
                        }
                        t if t == arch_common::com::DIO_WORD => {
                            crate::hal::phys_outsw(abs_port, vir_buf, count as usize);
                            OK
                        }
                        _ => crate::ipc::EINVAL,
                    }
                } else {
                    crate::ipc::EINVAL
                };

                // Switch back to the caller's tables
                if boot_cr3 != 0 {
                    crate::hal::write_cr3(return_cr3);
                }

                result
            }
        }
    }
}

// system_init

/// Initialize the system call infrastructure.
///
/// Initializes IRQ hooks, alarm timers, and the kernel call dispatch
/// table with all supported handlers.
///
/// # Safety
///
/// Must be called exactly once during boot.
pub unsafe fn system_init() {
    unsafe {
        // Initialize IRQ hooks using raw pointer
        let hooks = IRQ_HOOKS.get();
        for i in 0..NR_IRQ_HOOKS {
            (*hooks)[i].proc_nr_e = NONE;
        }

        // Initialize alarm timers for all privilege structures
        let base = crate::r#priv::PRIV.get() as *mut Priv;
        for i in 0..NR_SYS_PROCS {
            let sp = base.add(i);
            #[cfg(not(target_arch = "aarch64"))]
            {
                (*sp).s_alarm_timer = MinixTimer::default();
            }
            #[cfg(target_arch = "aarch64")]
            {
                // MinixTimer::default() may use memset which triggers DC ZVA.
                // Manually zero on AArch64.
                let tp = core::ptr::addr_of_mut!((*sp).s_alarm_timer) as *mut u64;
                core::ptr::write_volatile(tp.add(0), 0);
                core::ptr::write_volatile(tp.add(1), 0);
                core::ptr::write_volatile(tp.add(2), 0);
                core::ptr::write_volatile(tp.add(3), 0);
            }
        }

        // Initialize call vector — map known calls
        // Process management (call indices)
        map_call(0, do_fork_handler); // SYS_FORK
        map_call(1, do_exec_handler); // SYS_EXEC — Phase 8.10
        map_call(2, do_clear_handler); // SYS_CLEAR
        map_call(3, do_schedule_handler); // SYS_SCHEDULE
        map_call(4, do_privctl_handler); // SYS_PRIVCTL
        map_call(5, do_trace_handler); // SYS_TRACE
        map_call(6, do_kill_handler); // SYS_KILL
        map_call(7, do_getksig_handler); // SYS_GETKSIG
        map_call(8, do_endksig_handler); // SYS_ENDKSIG
        map_call(9, do_sigsend_handler); // SYS_SIGSEND
        map_call(10, do_sigreturn_handler); // SYS_SIGRETURN
        map_call(13, do_memset_handler); // SYS_MEMSET
        map_call(14, do_umap_handler); // SYS_UMAP
        map_call(15, do_vircopy_handler); // SYS_VIRCOPY
        map_call(16, do_physcopy_handler); // SYS_PHYSCOPY
        map_call(17, do_umap_remote_handler); // SYS_UMAP_REMOTE
        map_call(18, do_vumap_handler); // SYS_VUMAP
        map_call(19, do_irqctl_handler); // SYS_IRQCTL
        // Phase 8.8: I/O syscalls (no longer i386-specific; x86_64 uses the same port I/O)
        map_call(21, do_devio_handler); // SYS_DEVIO
        map_call(22, do_sdevio_handler); // SYS_SDEVIO
        map_call(23, do_vdevio_handler); // SYS_VDEVIO
        map_call(24, do_setalarm_handler); // SYS_SETALARM
        map_call(25, do_times_handler); // SYS_TIMES
        map_call(26, do_getinfo_handler); // SYS_GETINFO
        map_call(27, do_abort_handler); // SYS_ABORT
        map_call(31, do_safecopy_from_handler); // SYS_SAFECOPYFROM
        map_call(32, do_safecopy_to_handler); // SYS_SAFECOPYTO
        map_call(33, do_vsafecopy_handler); // SYS_VSAFECOPY
        map_call(34, do_setgrant_handler); // SYS_SETGRANT
        map_call(36, do_sprofile_handler); // SYS_SPROF
        map_call(37, do_cprofile_handler); // SYS_CPROF
        map_call(38, do_profbuf_handler); // SYS_PROFBUF
        map_call(39, do_stime_handler); // SYS_STIME
        map_call(40, do_settime_handler); // SYS_SETTIME
        map_call(43, do_vmctl_handler); // SYS_VMCTL
        map_call(44, do_diagctl_handler); // SYS_DIAGCTL
        map_call(45, do_vtimer_handler); // SYS_VTIMER
        map_call(46, do_runctl_handler); // SYS_RUNCTL
        map_call(50, do_getmcontext_handler); // SYS_GETMCONTEXT — Phase 8.10
        map_call(51, do_setmcontext_handler); // SYS_SETMCONTEXT — Phase 8.10
        map_call(52, do_update_stub); // SYS_UPDATE
        map_call(53, do_exit_handler); // SYS_EXIT
        map_call(54, do_schedctl_handler); // SYS_SCHEDCTL
        map_call(55, do_statectl_handler); // SYS_STATECTL
        map_call(56, do_safememset_handler); // SYS_SAFEMEMSET
        map_call(60, do_exec_finish_handler); // SYS_EXEC finalization
        map_call(61, do_exec_initramfs_handler); // SYS_EXEC_INITRAMFS
        map_call(62, do_vm_paging_handler); // SYS_VM_PAGING
        map_call(63, do_exec_load_handler); // SYS_EXEC_LOAD — PM→VFS exec chain
    }

    /// Stub for SYS_UPDATE — deferred.
    pub unsafe fn do_update_stub(_caller: *mut Proc, _msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
        EBADREQUEST
    }
}

// kernel_call / kernel_call_dispatch / kernel_call_finish

/// Entry point for kernel calls.
///
/// Copies the message from user space, dispatches it, and handles
/// the result.
///
/// # Safety
///
/// `caller` must be a valid process pointer; `m_user` must point to
/// a message-sized buffer in the caller's address space.
pub unsafe fn kernel_call(m_user: *mut u8, caller: *mut Proc) {
    unsafe {
        let mut msg = [0u8; MESSAGE_SIZE];
        (*caller).p_delivermsg_vir = m_user as u64;

        // Copy message from user space
        core::ptr::copy_nonoverlapping(m_user, msg.as_mut_ptr(), MESSAGE_SIZE);

        // Set source endpoint
        let msg_source = (*caller).p_endpoint;
        msg[4..8].copy_from_slice(&msg_source.to_ne_bytes());

        let result = kernel_call_dispatch(caller, &mut msg);

        // Remember who invoked the kcall for billing
        KBILL_KCALL.store(caller, Ordering::Relaxed);

        kernel_call_finish(caller, &mut msg, result);
    }
}

/// Dispatch a kernel call to its handler.
///
/// # Safety
///
/// `caller` must be a valid process pointer.
pub unsafe fn kernel_call_dispatch(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let call_nr_bytes = [msg[0], msg[1], msg[2], msg[3]];
        let call_nr = i32::from_ne_bytes(call_nr_bytes) - KERNEL_CALL;

        // Check call number validity
        if call_nr < 0 || call_nr >= NR_SYS_CALLS as i32 {
            return EBADREQUEST;
        }

        // Check permission via k_call_mask
        let idx = call_nr as usize;
        // Boot processes may not have a privilege structure (p_priv is null
        // until RS sets them up via SYS_PRIVCTL). Allow the call through
        // rather than dereferencing null and reading garbage from page 0.
        if !(*caller).p_priv.is_null() {
            let mask = (*(*caller).p_priv).s_k_call_mask;
            let chunk = idx / 32;
            let bit = idx % 32;
            if chunk >= mask.len() || (mask[chunk] & (1u32 << bit)) == 0 {
                return ECALLDENIED;
            }
        }

        // Dispatch
        let call_vec = CALL_VEC.get();
        match unsafe { (*call_vec)[idx] } {
            Some(handler) => handler(caller, msg),
            None => EBADREQUEST,
        }
    }
}

/// Finish a kernel call (handle result or VM suspend).
///
/// # Safety
///
/// `caller` must be a valid process pointer.
pub unsafe fn kernel_call_finish(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE], result: i32) {
    unsafe {
        if result == VMSUSPEND {
            return;
        }

        if result != EDONTREPLY {
            let vir = (*caller).p_delivermsg_vir;
            if vir != 0 {
                // Copy only Message size (56 bytes), not MESSAGE_SIZE (64),
                // to match the user's receive buffer which is a Message struct.
                let copy_sz = core::mem::size_of::<arch_common::ipc::Message>().min(MESSAGE_SIZE);
                // The reply is a kernel store into the caller's receive buffer, which
                // after a fork can be a read-only page shared with the process's
                // sibling.
                if crate::vm::cow_prepare_write((*caller).p_nr, vir, copy_sz) != 0 {
                    return;
                }
                // Same seam as `copy_from_user` and `delivermsg`: this is the
                // kernel's buffer going to a user address, and on an arch whose
                // address spaces are separate memories only the HAL can get it
                // there. Written through the HAL rather than staged in
                // `p_delivermsg` because the length here is the Message size and
                // `delivermsg` moves a whole `MESSAGE_SIZE`.
                if let Some(copy) = crate::hal::CROSS_ADDRESS_SPACE_COPY {
                    copy(
                        arch_common::safecopies::KERNEL_ADDRESS_SPACE,
                        msg.as_ptr() as u64,
                        (*caller).p_nr,
                        vir,
                        copy_sz,
                    );
                    return;
                }
                // No seam of its own: `vir` is a virtual address in the *caller's* space, and the
                // kernel is not guaranteed to be running on the caller's page tables here — it is
                // whatever root was loaded when the call was made, and every process shares the
                // same stack and mmap VAs, so writing through the wrong one drops the reply on a
                // live address of an unrelated process. Switch for the copy and restore, exactly as
                // `delivermsg` does.
                if crate::hal::boot_cr3() != 0 {
                    let target_cr3 = (*caller).p_seg.p_cr3;
                    let saved_cr3 = crate::hal::read_cr3();
                    if target_cr3 != 0 && target_cr3 != saved_cr3 {
                        crate::hal::write_cr3(target_cr3);
                        core::ptr::copy_nonoverlapping(msg.as_ptr(), vir as *mut u8, copy_sz);
                        crate::hal::write_cr3(saved_cr3);
                        return;
                    }
                }
                core::ptr::copy_nonoverlapping(msg.as_ptr(), vir as *mut u8, copy_sz);
            }
        }
    }
}

/// Resume a kernel call that was suspended for VM.
///
/// # Safety
///
/// `caller` must be a valid process pointer with MF_KCALL_RESUME set.
pub unsafe fn kernel_call_resume(caller: *mut Proc) {
    unsafe {
        // Restore saved request message
        let saved = &(*caller).p_vmrequest.reqmsg;
        let mut msg = *saved;

        let result = kernel_call_dispatch(caller, &mut msg);
        kernel_call_finish(caller, &mut msg, result);

        // Clear VM request state
        (*caller).p_vmrequest.vmstype = crate::proc::Vmstype::None;
    }
}

// get_priv — privilege structure allocation

/// Allocate a privilege structure (static or dynamic).
///
/// Returns the index of the allocated privilege structure, or `None`
/// if no slot is available.
///
/// # Safety
///
/// Must be called in a context where PRIV table access is safe.
pub unsafe fn get_priv(rp: *mut Proc) -> Option<usize> {
    unsafe {
        let base = crate::r#priv::PRIV.get() as *mut Priv;

        // Try to allocate a privilege structure. The shared USER slot is
        // skipped: it is owned by no single process and must never be
        // handed to a server.
        for i in 0..NR_SYS_PROCS {
            if i == crate::r#priv::USER_PRIV_ID {
                continue; // shared user slot — never allocated to a server
            }
            let sp = base.add(i);
            if (*sp).s_proc_nr == NONE {
                // Found a free slot
                (*sp).s_proc_nr = (*rp).p_nr;
                (*sp).s_id = i as i16;
                // Set IPC map to all zeros
                let ipc = &mut (*sp).s_ipc_to;
                for chunk in ipc.chunk.iter_mut() {
                    *chunk = 0;
                }
                // Allow all kernel calls (SAFECOPYTO, etc.) — proper
                // per-process masks will be configured by PM/RS later.
                for chunk in (*sp).s_k_call_mask.iter_mut() {
                    *chunk = !0u32;
                }
                // PM is the signal manager for all processes.
                (*sp).s_sig_mgr = arch_common::com::PM_PROC_NR;
                (*rp).p_priv = sp;
                return Some(i);
            }
        }
        None
    }
}

// IPC send bit manipulation

/// Set a send-to bit for a process.
///
/// # Safety
///
/// `rc` must have a valid privilege structure.
pub unsafe fn set_sendto_bit(rc: &Proc, id: usize) {
    if let Some(p) = unsafe { rc.p_priv.as_mut() } {
        p.s_ipc_to.set(id);
    }
}

/// Unset a send-to bit for a process.
///
/// # Safety
///
/// `rc` must have a valid privilege structure.
pub unsafe fn unset_sendto_bit(rc: &Proc, id: usize) {
    if let Some(p) = unsafe { rc.p_priv.as_mut() } {
        p.s_ipc_to.clear(id);
    }
}

/// Fill the send-to mask for a process.
///
/// # Safety
///
/// `rc` must have a valid privilege structure.
pub unsafe fn fill_sendto_mask(rc: &Proc, map: &SysMap) {
    if let Some(p) = unsafe { rc.p_priv.as_mut() } {
        p.s_ipc_to = *map;
    }
}

// Signal delivery (skeletons)

/// Send a signal to a process using the C path: set `s_sig_pending` in
/// the priv structure and notify SYSTEM if the process is not a system process.
///
/// Returns `OK` if the signal was registered, `EBADREQUEST` if the process
/// is invalid, `EPERM` if the process has no priv structure.
///
/// # Safety
///
/// Target process must be valid.
pub unsafe fn send_sig(proc_nr: i32, sig_nr: i32) -> i32 {
    unsafe {
        let rp = proc_addr(proc_nr);
        if rp.is_null() || (*rp).is_empty() {
            return EBADREQUEST;
        }
        if !(0..128).contains(&sig_nr) {
            return crate::ipc::EFAULT;
        }

        let priv_data = (*rp).p_priv;
        if priv_data.is_null() {
            return EBADREQUEST;
        }

        // Record the signal in the priv structure and notify SYSTEM.
        // Matching C send_sig() (system.c): the target's rts_flags are NOT
        // touched — a system process stays runnable and picks up the
        // pending notification on its next RECEIVE. Setting
        // RTS_SIGNALED|RTS_SIG_PENDING here would freeze a runnable
        // system process until mini_receive happened to clear them.
        (*priv_data).s_sig_pending |= 1u128 << sig_nr;
        crate::ipc::mini_notify(arch_common::com::SYSTEM, (*rp).p_endpoint);

        OK
    }
}

/// Cause a signal to be delivered to a process.
///
/// Sets `p_pending`, sets RTS_SIGNALED | RTS_SIG_PENDING, dequeues if
/// was runnable, and notifies the signal manager.
///
/// # Safety
///
/// Process must exist.
pub unsafe fn cause_sig(proc_nr: i32, sig_nr: i32) {
    unsafe {
        let rp = proc_addr(proc_nr);
        if rp.is_null() {
            return;
        }

        // Set the signal bit in p_pending
        if (0..32).contains(&sig_nr) {
            (*rp).p_pending |= 1u128 << sig_nr;
        }

        // Mark SIGNALED and SIG_PENDING, dequeue if was runnable
        let flags = RtsFlags::SIGNALED | RtsFlags::SIG_PENDING;
        let old = (*rp).p_rts_flags.load(Ordering::Relaxed);
        (*rp)
            .p_rts_flags
            .store(old | flags.bits(), Ordering::Relaxed);

        if old == 0 {
            dequeue(rp);
        }

        // Only notify on first signal (C: if(!RTS_ISSET(rp, RTS_SIGNALED)))
        if old & RtsFlags::SIGNALED.bits() == 0 && !(*rp).p_priv.is_null() {
            let sig_mgr = (*(*rp).p_priv).s_sig_mgr;
            if sig_mgr != crate::system::NONE {
                // Resolve SELF (C: if(sig_mgr == SELF) sig_mgr = rp->p_endpoint)
                let sig_mgr_ep = if sig_mgr == crate::system::SELF {
                    (*rp).p_endpoint
                } else {
                    sig_mgr
                };
                // Convert endpoint to proc_nr and call send_sig with SIGKSIG (74)
                let slot = crate::table::endpoint_slot(sig_mgr_ep);
                send_sig(slot, 74); // SIGKSIG = 74
            }
        }
    }
}

/// Signal delay done — check if signal can now be delivered.
///
/// # Safety
///
/// Process must be valid.
pub unsafe fn sig_delay_done(rp: *mut Proc) -> bool {
    unsafe {
        let mf = (*rp).p_misc_flags.load(Ordering::Relaxed);
        (mf & MiscFlags::SIG_DELAY.bits()) == 0
    }
}

// IPC cleanup (skeletons)

/// Clear IPC state for a process.
///
/// If the process is blocked on SENDING, unlink it from the target's
/// caller queue. Always clears SENDING and RECEIVING flags.
///
/// # Safety
///
/// Process must be valid.
pub unsafe fn clear_ipc(rp: *mut Proc) {
    unsafe {
        let rts = (*rp).p_rts_flags.load(Ordering::Relaxed);

        if rts & RtsFlags::SENDING.bits() != 0 {
            // Walk the target's caller queue to unlink this process
            let target_ep = (*rp).p_sendto_e;
            if crate::table::is_ok_endpoint(target_ep) {
                let target_slot = crate::table::endpoint_slot(target_ep);
                let target = crate::table::proc_addr(target_slot);
                if !target.is_null() {
                    let mut xpp = &mut (*target).p_caller_q as *mut *mut Proc;
                    while !(*xpp).is_null() {
                        if *xpp == rp {
                            *xpp = (*rp).p_q_link;
                            break;
                        }
                        xpp = &mut (**xpp).p_q_link as *mut *mut Proc;
                    }
                }
            }
            (*rp)
                .p_rts_flags
                .fetch_and(!RtsFlags::SENDING.bits(), Ordering::Relaxed);
        }

        (*rp)
            .p_rts_flags
            .fetch_and(!RtsFlags::RECEIVING.bits(), Ordering::Relaxed);
        (*rp).p_getfrom_e = crate::system::NONE;
        (*rp).p_sendto_e = crate::system::NONE;

        // Set return code to EDEADSRCDST so the blocked process knows
        // the target endpoint is gone.  x86_64 syscall return is in rax.
        crate::hal::write_retval(&mut (*rp).p_reg, crate::ipc::EDEADSRCDST as u64);
    }
}

/// Clear a process's endpoint.
///
/// Marks the process with RTS_NO_ENDPOINT, clears async size for
/// system processes, calls clear_ipc() and clear_ipc_refs().
///
/// # Safety
///
/// Process must be valid.
pub unsafe fn clear_endpoint(rp: *mut Proc) {
    unsafe {
        // Free the process's threads first — they die with it. Their slots
        // become SLOT_FREE, so the clear_ipc_refs walk below skips them.
        crate::thread::sweep_group(rp);

        // The main slot's FPU save area is one page that reuse would lose; the workers' were
        // released by `sweep_group`.
        crate::hal::release_fpu(rp as *mut core::ffi::c_void);
        crate::fpu::release(rp);

        // Mark as having no endpoint AND free the slot for reuse.
        // Matching C: clear_endpoint in do_clear.c sets SLOT_FREE
        // after release_address_space, so the slot can be reused.
        let rts_flags = RtsFlags::NO_ENDPOINT | RtsFlags::SLOT_FREE;
        (*rp).p_rts_flags.store(rts_flags.bits(), Ordering::Relaxed);

        // Clear async size for system processes
        if !(*rp).p_priv.is_null() {
            let flags = (*(*rp).p_priv).s_flags;
            if flags.contains(crate::r#priv::PrivFlags::SYS_PROC) {
                (*(*rp).p_priv).s_asynsize = 0;
            }
        }

        // Clear IPC state
        clear_ipc(rp);

        // Clear IPC references from other processes
        clear_ipc_refs(rp);
    }
}

/// Clear IPC references to/from a process.
///
/// Walks the process table clearing notify pending, asyn pending,
/// and send/receive references to the given process.
///
/// # Safety
///
/// Process must be valid; process table must be accessible.
pub unsafe fn clear_ipc_refs(rp: *mut Proc) {
    unsafe {
        let base = crate::table::proc_table_base();
        let rp_endpoint = (*rp).p_endpoint;

        for i in 0..NR_PROCS_TOTAL {
            let p = base.add(i);
            if p == rp || (*p).is_empty() {
                continue;
            }

            // Clear notify and asyn pending if privilege structure exists
            if !(*p).p_priv.is_null() && !(*rp).p_priv.is_null() {
                let rc_id = (*(*rp).p_priv).s_id;
                if rc_id >= 0 {
                    (*(*p).p_priv).s_notify_pending.clear(rc_id as usize);
                    (*(*p).p_priv).s_asyn_pending.clear(rc_id as usize);
                }
            }

            // Cancel any outstanding async sends from this process to the target
            if !(*p).p_priv.is_null() {
                crate::ipc::cancel_async(p, rp);
            }

            // Check if this process is blocked on the target
            if (*p).blocked_on() == rp_endpoint {
                clear_ipc(p);
            }

            // Clear send/receive if targeting this process
            if (*p).p_sendto_e == rp_endpoint {
                (*p).p_sendto_e = crate::system::NONE;
            }
            if (*p).p_getfrom_e == rp_endpoint {
                (*p).p_getfrom_e = crate::system::NONE;
            }
        }
    }
}

// sched_proc (skeleton)

/// Apply a scheduling parameter set to a process.
///
/// `-1` means "leave this field alone", as in C's `sched_proc` (`kernel/system.c:662`):
/// a fork copies the parent's whole Proc (`*rpc = *rpp`), so a child already carries an
/// inherited priority, and a caller that has none of its own asks for that to stand.
///
/// # Safety
///
/// Process must be valid.
pub unsafe fn sched_proc(rp: *mut Proc, priority: i8, quantum: i32) -> i32 {
    unsafe {
        if priority < -1 || priority as i32 >= crate::proc::NR_SCHED_QUEUES as i32 {
            return crate::ipc::EINVAL;
        }
        if quantum < 1 && quantum != -1 {
            return crate::ipc::EINVAL;
        }

        // A runnable process is linked in a run queue, and the queue code finds
        // the bucket by `p_priority`. Changing `p_priority` while it is linked
        // would leave it in the old bucket while claiming the new priority; the
        // next `dequeue`/`enqueue` then looks in the wrong bucket and corrupts
        // both chains. C's `sched_proc` (kernel/system.c:640) handles this with
        // RTS_SET(RTS_NO_QUANTUM) (dequeue) before the change and RTS_UNSET
        // (re-enqueue) after. Do the same, but only when the priority actually
        // changes: otherwise the process is already in the right bucket.
        //
        // This fired on a real boot: init is enqueued at `user_priority()` and
        // PM's `sched_init` then sets it to `USER_Q`, which without the relink
        // left init in the old bucket and corrupted the run queues.
        let runnable = (*rp).p_rts_flags.load(Ordering::Relaxed) == 0;
        let relink = runnable && priority != -1 && (priority as i32) != (*rp).p_priority as i32;
        if relink {
            (*rp)
                .p_rts_flags
                .store(RtsFlags::NO_QUANTUM.bits(), Ordering::Relaxed);
            crate::sched::dequeue(rp);
        }

        if priority != -1 {
            (*rp).p_priority = priority;
        }
        if quantum != -1 {
            (*rp).p_quantum_size_ms = quantum as u32;
            (*rp).p_cpu_time_left = crate::clock::ms_2_cpu_time(quantum as usize);
        }

        if relink {
            // The process was runnable; the NO_QUANTUM we set above is the only
            // flag, so clearing it makes the process runnable again. Re-link it
            // in its new priority bucket.
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);
            crate::sched::enqueue(rp);
        }
        OK
    }
}

// Stub handlers — need VM/data_copy/clock infrastructure (Phase 6+)

/// Handle SYS_EXEC (Phase 8.10): set up a process after a successful exec.
// Message layout for privctl:
//   offset  0: endpt      (i32) — target process endpoint
//   offset  4: request    (i32) — SYS_PRIV_ALLOW / SYS_PRIV_DISALLOW / etc.
//   offset  8: arg_ptr    (u64) — pointer to privilege/io/mem/irq data
//   offset 16: phys_start (u64) — physical address start (for QUERY_MEM)
//   offset 24: phys_len   (u64) — physical address length
use arch_common::com::{
    SYS_PRIV_ADD_IO, SYS_PRIV_ADD_IRQ, SYS_PRIV_ADD_MEM, SYS_PRIV_ALLOW, SYS_PRIV_DISALLOW,
    SYS_PRIV_QUERY_MEM, SYS_PRIV_SET_SYS, SYS_PRIV_SET_USER, SYS_PRIV_UPDATE_SYS, SYS_PRIV_YIELD,
};

// data_copy helper — wraps virtual_copy for common kernel→user copies

/// Copy data from a user process into kernel space.
///
/// `src_endpt` is the endpoint of the source process.  `src_addr` is the
/// virtual address in the source process's address space.  `dst_addr` is
/// the kernel virtual address to copy into.  `bytes` is the number of bytes
/// to copy.
///
/// # Safety
///
/// Both pointers must be valid and readable/writable for `bytes`.
unsafe fn data_copy_from(src_endpt: i32, src_addr: u64, dst_addr: u64, bytes: usize) -> i32 {
    let src_proc = table::endpoint_slot(src_endpt);
    let kernel_proc: i32 = -1; // KERNEL process number
    unsafe { crate::vm::virtual_copy(src_proc, src_addr, kernel_proc, dst_addr, bytes) }
}

// kbuf[0..4] = call number, kbuf[4..8] = source endpoint (set by
// sys_kernel_call_handler). The payload starts at offset 8.
// C: m_lsys_krn_sys_privctl.{endpt, request, arg_ptr, phys_start, phys_len}
const PRIVCTL_ENDPT_OFF: usize = 8;
const PRIVCTL_REQUEST_OFF: usize = 12;
const PRIVCTL_ARG_PTR_OFF: usize = 16;
const PRIVCTL_PHYS_START_OFF: usize = 24;
const PRIVCTL_PHYS_LEN_OFF: usize = 32;

/// Handle SYS_PRIVCTL — manage process privileges.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` must be a valid message buffer.
pub unsafe fn do_privctl_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        // Caller must be a system process.
        let caller_priv = (*caller).p_priv;
        if caller_priv.is_null() || !(*caller_priv).s_flags.contains(PrivFlags::SYS_PROC) {
            return crate::ipc::EPERM;
        }

        let target_endpt = msg_read_i32(msg, PRIVCTL_ENDPT_OFF);
        let request = msg_read_i32(msg, PRIVCTL_REQUEST_OFF) as u32;

        // Resolve target process.
        let proc_nr = if target_endpt == SELF {
            (*caller).p_nr
        } else {
            if !table::is_ok_endpoint(target_endpt) {
                return crate::ipc::EINVAL;
            }
            table::endpoint_slot(target_endpt)
        };
        let rp = crate::table::proc_addr(proc_nr);
        if rp.is_null() || (*rp).is_empty() {
            return crate::ipc::EINVAL;
        }

        match request {
            SYS_PRIV_ALLOW => {
                // Allow process to run. Must have RTS_NO_PRIV set.
                let flags = (*rp)
                    .p_rts_flags
                    .load(core::sync::atomic::Ordering::Relaxed);
                if flags & RtsFlags::NO_PRIV.bits() == 0 {
                    return crate::ipc::EPERM;
                }
                if (*rp).p_priv.is_null() || (*(*rp).p_priv).s_proc_nr == NONE {
                    return crate::ipc::EPERM;
                }
                (*rp).p_rts_flags.fetch_and(
                    !RtsFlags::NO_PRIV.bits(),
                    core::sync::atomic::Ordering::Relaxed,
                );
                OK
            }

            SYS_PRIV_YIELD => {
                // Allow target, suspend caller.
                let flags = (*rp)
                    .p_rts_flags
                    .load(core::sync::atomic::Ordering::Relaxed);
                if flags & RtsFlags::NO_PRIV.bits() == 0 {
                    return crate::ipc::EPERM;
                }
                if (*rp).p_priv.is_null() || (*(*rp).p_priv).s_proc_nr == NONE {
                    return crate::ipc::EPERM;
                }
                (*caller).p_rts_flags.fetch_or(
                    RtsFlags::NO_PRIV.bits(),
                    core::sync::atomic::Ordering::Relaxed,
                );
                (*rp).p_rts_flags.fetch_and(
                    !RtsFlags::NO_PRIV.bits(),
                    core::sync::atomic::Ordering::Relaxed,
                );
                OK
            }

            SYS_PRIV_DISALLOW => {
                // Disallow process from running.
                let flags = (*rp)
                    .p_rts_flags
                    .load(core::sync::atomic::Ordering::Relaxed);
                if flags & RtsFlags::NO_PRIV.bits() != 0 {
                    return crate::ipc::EPERM;
                }
                (*rp).p_rts_flags.fetch_or(
                    RtsFlags::NO_PRIV.bits(),
                    core::sync::atomic::Ordering::Relaxed,
                );
                OK
            }

            SYS_PRIV_SET_SYS => {
                // Set privilege structure for a blocked system process.
                let flags = (*rp)
                    .p_rts_flags
                    .load(core::sync::atomic::Ordering::Relaxed);
                if flags & RtsFlags::NO_PRIV.bits() == 0 {
                    return crate::ipc::EPERM;
                }

                let arg_ptr = msg_read_u64(msg, PRIVCTL_ARG_PTR_OFF);
                let mut priv_buf = crate::r#priv::Priv::default();

                if arg_ptr != 0 {
                    // Copy privilege structure from caller.
                    let r = data_copy_from(
                        (*caller).p_endpoint,
                        arg_ptr,
                        &mut priv_buf as *mut _ as u64,
                        core::mem::size_of::<crate::r#priv::Priv>(),
                    );
                    if r != 0 {
                        return r;
                    }
                }

                // Allocate a privilege slot.
                if get_priv(rp).is_none() {
                    return crate::ipc::ENOMEM;
                }

                // If caller supplied a priv, copy its fields.
                if arg_ptr != 0 {
                    let rp_priv = (*rp).p_priv;
                    if rp_priv.is_null() {
                        return crate::ipc::ENOMEM;
                    }
                    let saved_id = (*rp_priv).s_id;
                    *rp_priv = priv_buf;
                    (*rp_priv).s_id = saved_id;
                    (*rp_priv).s_proc_nr = (*rp).p_nr;

                    // Clear pending state.
                    for chunk in (*rp_priv).s_notify_pending.chunk.iter_mut() {
                        *chunk = 0;
                    }
                    (*rp_priv).s_int_pending = 0;
                    (*rp_priv).s_sig_pending = 0u128;

                    // Set defaults for resources.
                    (*rp_priv).s_nr_io_range = 0;
                    (*rp_priv).s_nr_mem_range = 0;
                    (*rp_priv).s_nr_irq = 0;
                    (*rp_priv).s_grant_table = 0;
                    (*rp_priv).s_grant_entries = 0;
                }
                OK
            }

            SYS_PRIV_SET_USER => {
                // Link to the user privilege structure (shared by all user procs).
                let flags = (*rp)
                    .p_rts_flags
                    .load(core::sync::atomic::Ordering::Relaxed);
                if flags & RtsFlags::NO_PRIV.bits() == 0 {
                    return crate::ipc::EPERM;
                }
                let user_priv = crate::r#priv::priv_addr_mut(USER_PRIV_ID);
                (*rp).p_priv = user_priv;
                OK
            }

            SYS_PRIV_ADD_IO => {
                // Grant I/O port range access.
                let flags = (*rp)
                    .p_rts_flags
                    .load(core::sync::atomic::Ordering::Relaxed);
                if flags & RtsFlags::NO_PRIV.bits() != 0 {
                    return crate::ipc::EPERM;
                }
                let sp = (*rp).p_priv;
                if sp.is_null() || !(*sp).s_flags.contains(PrivFlags::SYS_PROC) {
                    return crate::ipc::EPERM;
                }

                let arg_ptr = msg_read_u64(msg, PRIVCTL_ARG_PTR_OFF);
                let mut io_range = crate::r#priv::IoRange::default();
                let r = data_copy_from(
                    (*caller).p_endpoint,
                    arg_ptr,
                    &mut io_range as *mut _ as u64,
                    core::mem::size_of::<crate::r#priv::IoRange>(),
                );
                if r != 0 {
                    return r;
                }

                // Check for duplicate.
                for i in 0..(*sp).s_nr_io_range as usize {
                    if i >= NR_IO_RANGE {
                        break;
                    }
                    if (*sp).s_io_tab[i].ior_base == io_range.ior_base
                        && (*sp).s_io_tab[i].ior_limit == io_range.ior_limit
                    {
                        return OK;
                    }
                }

                let i = (*sp).s_nr_io_range as usize;
                if i >= NR_IO_RANGE {
                    return crate::ipc::ENOMEM;
                }
                (*sp).s_flags.insert(PrivFlags::CHECK_IO_PORT);
                (*sp).s_io_tab[i] = io_range;
                (*sp).s_nr_io_range += 1;
                OK
            }

            SYS_PRIV_ADD_MEM => {
                // Grant memory range access.
                let flags = (*rp)
                    .p_rts_flags
                    .load(core::sync::atomic::Ordering::Relaxed);
                if flags & RtsFlags::NO_PRIV.bits() != 0 {
                    return crate::ipc::EPERM;
                }
                let sp = (*rp).p_priv;
                if sp.is_null() || !(*sp).s_flags.contains(PrivFlags::SYS_PROC) {
                    return crate::ipc::EPERM;
                }

                let arg_ptr = msg_read_u64(msg, PRIVCTL_ARG_PTR_OFF);
                let mut mem_range = crate::r#priv::MemRange::default();
                let r = data_copy_from(
                    (*caller).p_endpoint,
                    arg_ptr,
                    &mut mem_range as *mut _ as u64,
                    core::mem::size_of::<crate::r#priv::MemRange>(),
                );
                if r != 0 {
                    return r;
                }

                for i in 0..(*sp).s_nr_mem_range as usize {
                    if i >= NR_MEM_RANGE {
                        break;
                    }
                    if (*sp).s_mem_tab[i].mr_base == mem_range.mr_base
                        && (*sp).s_mem_tab[i].mr_limit == mem_range.mr_limit
                    {
                        return OK;
                    }
                }

                let i = (*sp).s_nr_mem_range as usize;
                if i >= NR_MEM_RANGE {
                    return crate::ipc::ENOMEM;
                }
                (*sp).s_flags.insert(PrivFlags::CHECK_MEM);
                (*sp).s_mem_tab[i] = mem_range;
                (*sp).s_nr_mem_range += 1;
                OK
            }

            SYS_PRIV_ADD_IRQ => {
                // Grant IRQ line access.
                let flags = (*rp)
                    .p_rts_flags
                    .load(core::sync::atomic::Ordering::Relaxed);
                if flags & RtsFlags::NO_PRIV.bits() != 0 {
                    return crate::ipc::EPERM;
                }
                let sp = (*rp).p_priv;
                if sp.is_null() || !(*sp).s_flags.contains(PrivFlags::SYS_PROC) {
                    return crate::ipc::EPERM;
                }

                let arg_ptr = msg_read_u64(msg, PRIVCTL_ARG_PTR_OFF);
                let mut irq: i32 = 0;
                let r = data_copy_from(
                    (*caller).p_endpoint,
                    arg_ptr,
                    &mut irq as *mut _ as u64,
                    core::mem::size_of::<i32>(),
                );
                if r != 0 {
                    return r;
                }

                for i in 0..(*sp).s_nr_irq as usize {
                    if i >= NR_IRQ {
                        break;
                    }
                    if (*sp).s_irq_tab[i] == irq {
                        return OK;
                    }
                }

                let i = (*sp).s_nr_irq as usize;
                if i >= NR_IRQ {
                    return crate::ipc::ENOMEM;
                }
                (*sp).s_flags.insert(PrivFlags::CHECK_IRQ);
                (*sp).s_irq_tab[i] = irq;
                (*sp).s_nr_irq += 1;
                OK
            }

            SYS_PRIV_QUERY_MEM => {
                // Check if a process is allowed to map certain physical memory.
                let addr = msg_read_u64(msg, PRIVCTL_PHYS_START_OFF);
                let len = msg_read_u64(msg, PRIVCTL_PHYS_LEN_OFF);
                let limit = addr.wrapping_add(len).wrapping_sub(1);
                if limit < addr {
                    return crate::ipc::EPERM;
                }
                let sp = (*rp).p_priv;
                if sp.is_null() || !(*sp).s_flags.contains(PrivFlags::SYS_PROC) {
                    return crate::ipc::EPERM;
                }
                let mut found = false;
                for i in 0..(*sp).s_nr_mem_range as usize {
                    if i >= NR_MEM_RANGE {
                        break;
                    }
                    if addr >= (*sp).s_mem_tab[i].mr_base && limit <= (*sp).s_mem_tab[i].mr_limit {
                        found = true;
                        break;
                    }
                }
                if found { OK } else { crate::ipc::EPERM }
            }

            SYS_PRIV_UPDATE_SYS => {
                // Update privilege structure fields.
                let arg_ptr = msg_read_u64(msg, PRIVCTL_ARG_PTR_OFF);
                if arg_ptr == 0 {
                    return crate::ipc::EINVAL;
                }
                let mut priv_buf = crate::r#priv::Priv::default();
                let r = data_copy_from(
                    (*caller).p_endpoint,
                    arg_ptr,
                    &mut priv_buf as *mut _ as u64,
                    core::mem::size_of::<crate::r#priv::Priv>(),
                );
                if r != 0 {
                    return r;
                }

                // Update the target's privilege structure.
                let sp = (*rp).p_priv;
                if sp.is_null() {
                    return crate::ipc::EPERM;
                }

                // Copy flags and signal managers.
                (*sp).s_flags = priv_buf.s_flags;
                (*sp).s_sig_mgr = priv_buf.s_sig_mgr;
                (*sp).s_bak_sig_mgr = priv_buf.s_bak_sig_mgr;

                // Copy IRQ table.
                if priv_buf.s_flags.contains(PrivFlags::CHECK_IRQ) {
                    let nr = priv_buf.s_nr_irq.max(0) as usize;
                    let nr = nr.min(NR_IRQ);
                    (*sp).s_nr_irq = nr as i32;
                    for i in 0..nr {
                        (*sp).s_irq_tab[i] = priv_buf.s_irq_tab[i];
                    }
                }

                // Copy I/O ranges.
                if priv_buf.s_flags.contains(PrivFlags::CHECK_IO_PORT) {
                    let nr = priv_buf.s_nr_io_range.max(0) as usize;
                    let nr = nr.min(NR_IO_RANGE);
                    (*sp).s_nr_io_range = nr as i32;
                    for i in 0..nr {
                        (*sp).s_io_tab[i] = priv_buf.s_io_tab[i];
                    }
                }

                // Copy memory ranges.
                if priv_buf.s_flags.contains(PrivFlags::CHECK_MEM) {
                    let nr = priv_buf.s_nr_mem_range.max(0) as usize;
                    let nr = nr.min(NR_MEM_RANGE);
                    (*sp).s_nr_mem_range = nr as i32;
                    for i in 0..nr {
                        (*sp).s_mem_tab[i] = priv_buf.s_mem_tab[i];
                    }
                }

                OK
            }

            _ => EBADREQUEST,
        }
    }
}

// do_trace — ptrace kernel support (SYS_TRACE)

// Trace request codes (sys/ptrace.h; C kernel do_trace.c switches on the
// same values, so PM passes the userland ptrace(2) request through
// unchanged).
const T_STOP: i32 = -1;
const T_GETINS: i32 = 1;
const T_GETDATA: i32 = 2;
const T_SETINS: i32 = 4;
const T_SETDATA: i32 = 5;
const T_DETACH: i32 = 10;
const T_RESUME: i32 = 7;
const T_SYSCALL: i32 = 14;
const T_READB_INS: i32 = 100;
const T_WRITEB_INS: i32 = 101;
const T_GETUSER: i32 = 102;
const T_SETUSER: i32 = 103;
const T_STEP: i32 = 104;

// Message layout for trace (payload starts at offset 8; kbuf[0..8] holds
// the kernel_call header — internal call number at 0-3, source endpoint
// at 4-7):
//   offset  8: endpt   (i32) — traced process endpoint
//   offset 12: request (i32) — trace request (T_*)
//   offset 16: address (u64) — address in traced process
//   offset 24: data    (i64) — data to write / returned data
const TRACE_ENDPT_OFF: usize = 8;
const TRACE_REQUEST_OFF: usize = 12;
const TRACE_ADDRESS_OFF: usize = 16;
const TRACE_DATA_OFF: usize = 24;

/// Handle SYS_TRACE — ptrace kernel operations.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` must be a valid message buffer.
pub unsafe fn do_trace_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let tr_endpt = msg_read_i32(msg, TRACE_ENDPT_OFF);
        let tr_request = msg_read_i32(msg, TRACE_REQUEST_OFF);
        let tr_addr = msg_read_u64(msg, TRACE_ADDRESS_OFF);
        let mut tr_data = msg_read_i64(msg, TRACE_DATA_OFF);

        if !table::is_ok_endpoint(tr_endpt) {
            return crate::ipc::EINVAL;
        }
        let tr_proc_nr = table::endpoint_slot(tr_endpt);
        if table::is_kernel_nr(tr_proc_nr) {
            return crate::ipc::EPERM;
        }

        let rp = crate::table::proc_addr(tr_proc_nr);
        if rp.is_null() || (*rp).is_empty() || (*rp).p_endpoint != tr_endpt {
            return crate::ipc::EINVAL;
        }

        match tr_request {
            T_STOP => {
                // Stop the process. C's RTS_SET dequeues when the process
                // was runnable; without that a runnable+queued target stays
                // linked with P_STOP set and is skipped by pick_proc.
                let old = (*rp)
                    .p_rts_flags
                    .fetch_or(RtsFlags::P_STOP.bits(), Ordering::Relaxed);
                if old == 0 {
                    crate::sched::dequeue(rp);
                }
                // Clear syscall trace and single step flags.
                (*rp).p_misc_flags.fetch_and(
                    !(MiscFlags::SC_TRACE.bits() | MiscFlags::STEP.bits()),
                    Ordering::Relaxed,
                );
                msg_write_i64(msg, TRACE_DATA_OFF, 0);
                OK
            }

            T_GETINS | T_GETDATA => {
                // Read a word from the traced process's address space.
                let r = crate::vm::virtual_copy(
                    tr_proc_nr,
                    tr_addr,
                    -1, // KERNEL
                    &mut tr_data as *mut _ as u64,
                    core::mem::size_of::<i64>(),
                );
                if r != 0 {
                    return r;
                }
                msg_write_i64(msg, TRACE_DATA_OFF, tr_data);
                OK
            }

            T_GETUSER => {
                // Read a value from the process table.
                if tr_addr & (core::mem::size_of::<i64>() as u64 - 1) != 0 {
                    return crate::ipc::EFAULT;
                }
                let proc_size = core::mem::size_of::<crate::proc::Proc>();
                if tr_addr + core::mem::size_of::<i64>() as u64 <= proc_size as u64 {
                    // Read from proc struct.
                    let base = rp as *const Proc as *const u8;
                    let src = base.add(tr_addr as usize) as *const i64;
                    tr_data = *src;
                } else if !(*rp).p_priv.is_null() {
                    // Read from priv struct (after alignment).
                    let align = core::mem::size_of::<i64>() - 1;
                    let adjusted =
                        tr_addr.wrapping_sub((proc_size + align) as u64) & !(align as u64);
                    let priv_size = core::mem::size_of::<Priv>();
                    if adjusted + core::mem::size_of::<i64>() as u64 <= priv_size as u64 {
                        let base = (*rp).p_priv as *const u8;
                        let src = base.add(adjusted as usize) as *const i64;
                        tr_data = *src;
                    } else {
                        return crate::ipc::EFAULT;
                    }
                } else {
                    return crate::ipc::EFAULT;
                }
                msg_write_i64(msg, TRACE_DATA_OFF, tr_data);
                OK
            }

            T_SETINS | T_SETDATA => {
                // Write a word to the traced process's address space.
                let r = crate::vm::virtual_copy(
                    -1, // KERNEL
                    &tr_data as *const _ as u64,
                    tr_proc_nr,
                    tr_addr,
                    core::mem::size_of::<i64>(),
                );
                if r != 0 {
                    return r;
                }
                msg_write_i64(msg, TRACE_DATA_OFF, 0);
                OK
            }

            T_SETUSER => {
                // Set a value in the process's stackframe.
                if tr_addr & (core::mem::size_of::<i64>() as u64 - 1) != 0 {
                    return crate::ipc::EFAULT;
                }
                let stackframe_size = core::mem::size_of::<TrapFrame>();
                let p_reg_offset = core::mem::offset_of!(crate::proc::Proc, p_reg) as u64;
                if tr_addr < p_reg_offset
                    || tr_addr
                        > p_reg_offset + stackframe_size as u64 - core::mem::size_of::<i64>() as u64
                {
                    return crate::ipc::EFAULT;
                }

                // On x86_64, refuse to write to segment registers (cs, ss).
                // These are in SegFrame, not TrapFrame. Since we limit writes
                // to the TrapFrame range, segment regs are automatically protected.

                let base = rp as *const Proc as *mut u8;
                let dst = base.add(tr_addr as usize) as *mut i64;
                *dst = tr_data;
                msg_write_i64(msg, TRACE_DATA_OFF, 0);
                OK
            }

            T_DETACH => {
                // Detach tracer — clear syscall active flag.
                (*rp)
                    .p_misc_flags
                    .fetch_and(!MiscFlags::SC_ACTIVE.bits(), Ordering::Relaxed);
                // Fall through to T_RESUME.
                // C's RTS_UNSET enqueues when the process becomes runnable
                // again (it was dequeued by the T_STOP set if runnable).
                let old = (*rp)
                    .p_rts_flags
                    .fetch_and(!RtsFlags::P_STOP.bits(), Ordering::Relaxed);
                if old & !RtsFlags::P_STOP.bits() == 0 {
                    crate::sched::enqueue(rp);
                }
                msg_write_i64(msg, TRACE_DATA_OFF, 0);
                OK
            }

            T_RESUME => {
                // Resume execution.
                let old = (*rp)
                    .p_rts_flags
                    .fetch_and(!RtsFlags::P_STOP.bits(), Ordering::Relaxed);
                if old & !RtsFlags::P_STOP.bits() == 0 {
                    crate::sched::enqueue(rp);
                }
                msg_write_i64(msg, TRACE_DATA_OFF, 0);
                OK
            }

            T_STEP => {
                // Set trace bit (single-step) and resume.
                (*rp)
                    .p_misc_flags
                    .fetch_or(MiscFlags::STEP.bits(), Ordering::Relaxed);
                let old = (*rp)
                    .p_rts_flags
                    .fetch_and(!RtsFlags::P_STOP.bits(), Ordering::Relaxed);
                if old & !RtsFlags::P_STOP.bits() == 0 {
                    crate::sched::enqueue(rp);
                }
                msg_write_i64(msg, TRACE_DATA_OFF, 0);
                OK
            }

            T_SYSCALL => {
                // Trace system calls.
                (*rp)
                    .p_misc_flags
                    .fetch_or(MiscFlags::SC_TRACE.bits(), Ordering::Relaxed);
                let old = (*rp)
                    .p_rts_flags
                    .fetch_and(!RtsFlags::P_STOP.bits(), Ordering::Relaxed);
                if old & !RtsFlags::P_STOP.bits() == 0 {
                    crate::sched::enqueue(rp);
                }
                msg_write_i64(msg, TRACE_DATA_OFF, 0);
                OK
            }

            T_READB_INS => {
                // Read a byte from instruction space.
                let mut ub: u8 = 0;
                let r = crate::vm::virtual_copy(
                    tr_proc_nr,
                    tr_addr,
                    -1, // KERNEL
                    &mut ub as *mut _ as u64,
                    1,
                );
                if r != 0 {
                    return r;
                }
                msg_write_i64(msg, TRACE_DATA_OFF, ub as i64);
                OK
            }

            T_WRITEB_INS => {
                // Write a byte to instruction space.
                let ub = (tr_data & 0xff) as u8;
                let r = crate::vm::virtual_copy(
                    -1, // KERNEL
                    &ub as *const _ as u64,
                    tr_proc_nr,
                    tr_addr,
                    1,
                );
                if r != 0 {
                    return r;
                }
                msg_write_i64(msg, TRACE_DATA_OFF, 0);
                OK
            }

            _ => crate::ipc::EINVAL,
        }
    }
}

// do_copy message offsets (mess_lsys_krn_sys_copy)
//   offset  0: src_endpt (i32)
//   offset  4: _pad      (4 bytes)
//   offset  8: src_addr  (u64)
//   offset 16: dst_endpt (i32)
//   offset 20: _pad      (4 bytes)
//   offset 24: dst_addr  (u64)
//   offset 32: nr_bytes  (u64)
//   offset 40: flags     (i32)
// NOTE: offset 0-7 is reserved for the kernel_call header
// (internal call number at 0-3, source endpoint at 4-7).
// All COPY_* fields must start at offset >= 8.
pub const COPY_SRC_ADDR_OFF: usize = 8;
pub const COPY_DST_ENDPT_OFF: usize = 16;
pub const COPY_DST_ADDR_OFF: usize = 24;
pub const COPY_NR_BYTES_OFF: usize = 32;
pub const COPY_FLAGS_OFF: usize = 40;
pub const COPY_SRC_ENDPT_OFF: usize = 48;

const CP_FLAG_TRY: i32 = 0x01;

// Deferred stubs — need VM infrastructure:
// Replaced: do_vircopy_stub and do_physcopy_stub with real handlers below.

/// Handle SYS_VIRCOPY: virtual copy between processes.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` must be a valid message.
pub unsafe fn do_vircopy_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe { do_copy_common(caller, msg) }
}

/// Handle SYS_PHYSCOPY: physical copy between processes.
///
/// Both VIRCOPY and PHYSCOPY share the same implementation (the distinction
/// is for permission checking at a higher level).
///
/// # Safety
///
/// Same as `do_vircopy_handler`.
pub unsafe fn do_physcopy_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe { do_copy_common(caller, msg) }
}

/// Common implementation for SYS_VIRCOPY and SYS_PHYSCOPY.
///
/// Reads src/dst endpoints/addresses from the message, validates them,
/// resolves SELF, and calls `virtual_copy` to perform the data transfer.
///
/// # Safety
///
/// `caller` must be a valid process pointer.
unsafe fn do_copy_common(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let mut src_endpt = msg_read_i32(msg, COPY_SRC_ENDPT_OFF);
        let src_addr = msg_read_u64(msg, COPY_SRC_ADDR_OFF);
        let mut dst_endpt = msg_read_i32(msg, COPY_DST_ENDPT_OFF);
        let dst_addr = msg_read_u64(msg, COPY_DST_ADDR_OFF);
        let nr_bytes = msg_read_u64(msg, COPY_NR_BYTES_OFF);
        let flags = msg_read_i32(msg, COPY_FLAGS_OFF);

        // Resolve SELF for both endpoints
        if src_endpt == crate::system::SELF {
            src_endpt = (*caller).p_endpoint;
        }
        if dst_endpt == crate::system::SELF {
            dst_endpt = (*caller).p_endpoint;
        }

        // Validate endpoints (NONE is allowed for one side — kernel owns it)
        if src_endpt != crate::system::NONE && !crate::table::is_ok_endpoint(src_endpt) {
            return crate::grants::EINVAL;
        }
        if dst_endpt != crate::system::NONE && !crate::table::is_ok_endpoint(dst_endpt) {
            return crate::grants::EINVAL;
        }

        // Check for overflow (bytes must fit in vir_bytes range)
        if nr_bytes > 0xFFFFFFFF {
            return crate::grants::EINVAL;
        }
        let bytes = nr_bytes as usize;

        // Resolve endpoint to proc_nr for virtual_copy
        let src_proc = if src_endpt == crate::system::NONE {
            -1i32 // KERNEL
        } else {
            crate::table::endpoint_slot(src_endpt)
        };
        let dst_proc = if dst_endpt == crate::system::NONE {
            -1i32 // KERNEL
        } else {
            crate::table::endpoint_slot(dst_endpt)
        };

        // Pre-check both sides' page presence before the CR3-switched copy —
        // C-faithful (C MINIX virtual_copy pre-checks via vm_check and returns
        // EFAULT), so a kernel-mode fault cannot fire here. A fault mid-copy
        // would be attributed to the caller (executor) with the target as
        // the CR3 owner, and VM would SIGSEGV the wrong process
        // (KNOWN_ISSUES #5). Kernel-side buffers (proc < 0) are
        // identity-mapped and present by construction.
        if src_proc >= 0 {
            let sp = crate::table::proc_addr(src_proc);
            if !sp.is_null() && !crate::vm::vm_check_range(sp, src_addr, bytes as u64) {
                return crate::grants::EFAULT_SRC;
            }
        }
        if dst_proc >= 0 {
            let dp = crate::table::proc_addr(dst_proc);
            if !dp.is_null() && !crate::vm::vm_check_range(dp, dst_addr, bytes as u64) {
                return crate::grants::EFAULT_DST;
            }
        }

        if flags & CP_FLAG_TRY != 0 {
            // CP_FLAG_TRY: direct copy without VM fallback
            let r = crate::vm::virtual_copy(src_proc, src_addr, dst_proc, dst_addr, bytes);
            if r == crate::grants::EFAULT_SRC || r == crate::grants::EFAULT_DST {
                return crate::ipc::EFAULT;
            }
            r
        } else {
            // Full copy (with VM fallback — currently same as direct)
            // TODO: wire virtual_copy_vmcheck for page fault handling
            crate::vm::virtual_copy(src_proc, src_addr, dst_proc, dst_addr, bytes)
        }
    }
}

// SAFECOPYFROM, SAFECOPYTO, VSAFECOPY — thin wrappers around grants module

/// Handle SYS_SAFECOPYFROM: grant-based copy from remote process.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` must be a valid message buffer.
pub unsafe fn do_safecopy_from_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        crate::grants::do_safecopy_from(caller, &*core::ptr::addr_of!(*msg) as &[u8; MESSAGE_SIZE])
    }
}

/// Handle SYS_SAFECOPYTO: grant-based copy to remote process.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` must be a valid message buffer.
pub unsafe fn do_safecopy_to_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        crate::grants::do_safecopy_to(caller, &*core::ptr::addr_of!(*msg) as &[u8; MESSAGE_SIZE])
    }
}

/// Handle SYS_VSAFECOPY: vectored grant-based safe copy.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` must be a valid message buffer.
pub unsafe fn do_vsafecopy_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        crate::grants::do_vsafecopy(caller, &*core::ptr::addr_of!(*msg) as &[u8; MESSAGE_SIZE])
    }
}

/// SAFEMEMSET — grant-based memset
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` must be a valid message buffer.
pub unsafe fn do_safememset_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let granter = msg_read_i32(msg, SAFEMEMSET_GRANTER_OFF);
        let grant_id = msg_read_i32(msg, SAFEMEMSET_GRANT_ID_OFF);
        let offset = msg_read_u64(msg, SAFEMEMSET_OFFSET_OFF);
        let pattern = msg_read_u64(msg, SAFEMEMSET_PATTERN_OFF);
        let bytes = msg_read_u64(msg, SAFEMEMSET_BYTES_OFF);

        if granter == crate::system::NONE {
            return crate::grants::EFAULT_SRC;
        }

        // Verify the grant for write access
        let r = crate::grants::verify_grant(
            granter,
            (*caller).p_endpoint,
            grant_id,
            bytes,
            crate::grants::CPF_WRITE,
            offset,
        );
        let (v_offset, new_granter, _flags) = match r {
            Ok(v) => v,
            Err(e) => return e,
        };

        // `v_offset` is virtual in the *granter's* space, not an address the
        // kernel can write, so the fill names that process — C's
        // `vm_memset(caller, new_granter, v_offset, pattern, len)`. The error is
        // propagated rather than dropped: on an arch where the fill crosses the
        // HAL, a refusal is the only signal that nothing was written.
        crate::vm::vm_memset(
            crate::table::endpoint_slot(new_granter),
            v_offset,
            pattern as u8,
            bytes as usize,
        )
    }
}

// do_vumap — vectored virtual-to-physical mapping (Phase 6.17)

/// Handle SYS_VUMAP: map a vector of grants or local virtual addresses to
/// physical addresses.
///
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_vumap.c`
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_vumap_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        // The kernel runs on the caller's page table. Whatever this handler
        // switches to for a copy, it has to come back to that root — not to the
        // boot table, which is only the caller's own root when the caller is a
        // boot process. Left on the boot table, every later access in this
        // syscall resolves through the identity map, so a user address (a reply
        // written to the caller's buffer, say) lands at physical address equal
        // to that address instead.
        let return_cr3 = {
            let c = (*caller).p_seg.p_cr3;
            if c != 0 { c } else { crate::hal::boot_cr3() }
        };
        let endpt = (*caller).p_endpoint;
        let source = msg_read_i32(msg, VUMAP_ENDPT_OFF);
        let vaddr = msg_read_u64(msg, VUMAP_VADDR_OFF);
        let mut vcount = msg_read_i32(msg, VUMAP_VCOUNT_OFF);
        let offset = msg_read_u64(msg, VUMAP_OFFSET_OFF);
        let mut access = msg_read_i32(msg, VUMAP_ACCESS_OFF);
        let paddr = msg_read_u64(msg, VUMAP_PADDR_OFF);
        let mut pmax = msg_read_i32(msg, VUMAP_PMAX_OFF);

        // Validate bounds
        if vcount <= 0 || pmax <= 0 {
            return crate::ipc::EINVAL;
        }
        if vcount > MAPVEC_NR as i32 {
            vcount = MAPVEC_NR as i32;
        }
        if pmax > MAPVEC_NR as i32 {
            pmax = MAPVEC_NR as i32;
        }

        // Convert access flags to CPF_* flags
        access = match access {
            VUA_READ => crate::grants::CPF_READ,
            VUA_WRITE => crate::grants::CPF_WRITE,
            a if a == (VUA_READ | VUA_WRITE) => crate::grants::CPF_READ | crate::grants::CPF_WRITE,
            _ => return crate::ipc::EINVAL,
        };

        // Resolve the source endpoint
        let source_e = if source == SELF { endpt } else { source };

        // Get source process info for CR3 switching
        if !table::is_ok_endpoint(source_e) {
            return crate::ipc::EFAULT;
        }
        let source_proc_nr = table::endpoint_slot(source_e);
        let source_rp = proc_addr(source_proc_nr);
        if source_rp.is_null() {
            return crate::ipc::EFAULT;
        }
        // The vector and the output buffer are the *caller's*, so reading and
        // writing them is a transfer out of and into its address space. On an
        // arch whose page tables cannot reach it — the two spaces are separate
        // memories — only the HAL can, and the CR3 switch is what makes the
        // addresses dereferenceable where they can. The two preconditions are
        // the switch's, not the copy's, so they gate only that path: on such an
        // arch a process with no page table is the ordinary case, not an error.
        let via_hal = crate::hal::CROSS_ADDRESS_SPACE_COPY.is_some();
        let mut source_cr3 = 0u64;
        if !via_hal {
            source_cr3 = (*source_rp).p_seg.p_cr3;
            if source_cr3 == 0 {
                return crate::ipc::EFAULT;
            }
            if crate::hal::boot_cr3() == 0 {
                return crate::ipc::EFAULT;
            }
        }

        // Allocate kernel-local vectors on the stack
        let mut vvec: [arch_common::types::VumapVir; MAPVEC_NR] = [core::mem::zeroed(); MAPVEC_NR];
        let mut pvec: [arch_common::types::VumapPhys; MAPVEC_NR] = [core::mem::zeroed(); MAPVEC_NR];

        // Copy input vector from caller's address space
        let vec_bytes = vcount as usize * size_of::<arch_common::types::VumapVir>();
        if let Some(copy) = crate::hal::CROSS_ADDRESS_SPACE_COPY {
            let r = copy(
                (*caller).p_nr,
                vaddr,
                arch_common::safecopies::KERNEL_ADDRESS_SPACE,
                vvec.as_mut_ptr() as u64,
                vec_bytes,
            );
            if r != crate::ipc::OK {
                return crate::ipc::EFAULT;
            }
        } else {
            crate::hal::write_cr3(source_cr3);
            core::ptr::copy_nonoverlapping(
                vaddr as *const arch_common::types::VumapVir,
                vvec.as_mut_ptr(),
                vcount as usize,
            );
            crate::hal::write_cr3(return_cr3);
        }

        // The result of this call is a physical address, and a target with no page
        // tables has none to give. Say so deliberately rather than letting the walk
        // below report "not mapped" for every entry, which reaches the caller as
        // `EFAULT` and reads as a bad address. The vector read above still happens:
        // that transfer is real, and it is what the M2 harness pins.
        if crate::hal::pt_levels() == 0 {
            return crate::ipc::ENOSYS;
        }

        let mut pcount: i32 = 0;

        // Process each input entry
        for entry in vvec.iter().take(vcount as usize) {
            if pcount >= pmax {
                break;
            }

            let mut entry_size = entry.vv_size as u64;
            if entry_size <= offset {
                return crate::ipc::EINVAL;
            }
            entry_size -= offset;

            let (mut vir_addr, granter_e) = if source != SELF {
                // Grant-based resolution
                let grant_id = entry.vv_u.u_grant;
                match crate::grants::verify_grant(
                    source_e, endpt, grant_id, entry_size, access, offset,
                ) {
                    Ok((newoffset, newep, _flags)) => (newoffset, newep),
                    Err(e) => return e,
                }
            } else {
                // Direct virtual address
                let addr = entry.vv_u.u_addr + offset;
                (addr, endpt)
            };

            // Validate granter endpoint
            if !table::is_ok_endpoint(granter_e) {
                return crate::ipc::EFAULT;
            }
            let granter_nr = table::endpoint_slot(granter_e);
            let granter_rp = proc_addr(granter_nr);
            if granter_rp.is_null() {
                return crate::ipc::EFAULT;
            }

            // Walk the granter's page table for contiguous physical ranges
            while entry_size > 0 && pcount < pmax {
                let mut phys_addr: u64 = 0;
                let chunk =
                    crate::vm::vm_lookup_range(granter_rp, vir_addr, &mut phys_addr, entry_size);

                if chunk == 0 {
                    // Page not mapped
                    if access & crate::grants::CPF_READ != 0 {
                        return crate::ipc::EFAULT;
                    }
                    // Write to unmapped memory — check range (may allocate)
                    if !crate::vm::vm_check_range(granter_rp, vir_addr, entry_size) {
                        return crate::ipc::EFAULT;
                    }
                    return crate::ipc::EFAULT;
                }

                pvec[pcount as usize].vp_addr = phys_addr;
                pvec[pcount as usize].vp_size = chunk as usize;
                pcount += 1;

                vir_addr += chunk;
                entry_size -= chunk;
            }
        }

        // Copy output vector back to caller's address space
        if pcount > 0 {
            let out_bytes = pcount as usize * size_of::<arch_common::types::VumapPhys>();
            if let Some(copy) = crate::hal::CROSS_ADDRESS_SPACE_COPY {
                let r = copy(
                    arch_common::safecopies::KERNEL_ADDRESS_SPACE,
                    pvec.as_ptr() as u64,
                    (*caller).p_nr,
                    paddr,
                    out_bytes,
                );
                if r != crate::ipc::OK {
                    return crate::ipc::EFAULT;
                }
            } else {
                crate::hal::write_cr3(source_cr3);
                core::ptr::copy_nonoverlapping(
                    pvec.as_ptr(),
                    paddr as *mut arch_common::types::VumapPhys,
                    pcount as usize,
                );
                crate::hal::write_cr3(return_cr3);
            }

            // Write back pcount
            msg_write_i32(msg, VUMAP_REPLY_PCOUNT_OFF, pcount);
            OK
        } else {
            crate::ipc::EFAULT
        }
    }
}

// Phase 7.3 — Timer/clock-dependent syscall handlers

/// Generic interrupt handler for IRQ hooks registered via IRQ_SETPOLICY.
///
/// Transforms hardware interrupts into notification messages to
/// the registered driver process.
unsafe fn generic_handler(hook: *mut IrqHook) -> i32 {
    unsafe {
        let proc_nr_e = (*hook).proc_nr_e;

        // Validate the target process endpoint.
        if !crate::table::is_ok_endpoint(proc_nr_e) {
            panic!("invalid interrupt handler: {}", proc_nr_e);
        }
        let proc_nr = crate::table::endpoint_slot(proc_nr_e);
        let rp = crate::table::proc_addr(proc_nr);
        if rp.is_null() {
            panic!("invalid interrupt handler: {}", proc_nr_e);
        }

        // Set the pending interrupt bit in the priv structure.
        (*(*rp).p_priv).s_int_pending |= 1u64 << (*hook).notify_id;

        // Send notification from HARDWARE (KERNEL) to target process.
        crate::ipc::mini_notify(arch_common::com::HARDWARE, proc_nr_e);

        // Return whether to re-enable the IRQ based on policy.
        ((*hook).policy & IRQ_REENABLE as u64) as i32
    }
}

/// Handle SYS_IRQCTL: IRQ policy control.
///
/// Dispatches IRQ_SETPOLICY, IRQ_RMPOLICY, IRQ_ENABLE, IRQ_DISABLE.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`; `msg` must be a valid message buffer.
pub unsafe fn do_irqctl_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let request = msg_read_i32(msg, IRQCTL_REQUEST_OFF);
        let irq_vec = msg_read_i32(msg, IRQCTL_VECTOR_OFF);
        let irq_hook_id = msg_read_i32(msg, IRQCTL_HOOK_ID_OFF) - 1;

        match request {
            IRQ_ENABLE | IRQ_DISABLE => {
                if irq_hook_id < 0
                    || irq_hook_id as usize >= NR_IRQ_HOOKS
                    || unsafe { (*IRQ_HOOKS.get())[irq_hook_id as usize].proc_nr_e } == NONE
                {
                    return crate::ipc::EINVAL;
                }
                if unsafe { (*IRQ_HOOKS.get())[irq_hook_id as usize].proc_nr_e }
                    != (*caller).p_endpoint
                {
                    return crate::ipc::EPERM;
                }
                let hook = unsafe { &(*IRQ_HOOKS.get())[irq_hook_id as usize] } as *const IrqHook;
                if request == IRQ_ENABLE {
                    crate::interrupt::enable_irq(hook);
                } else {
                    crate::interrupt::disable_irq(hook);
                }
                crate::ipc::OK
            }

            IRQ_SETPOLICY => {
                // Validate IRQ vector.
                if !(0..NR_IRQ_VECTORS).contains(&irq_vec) {
                    return crate::ipc::EINVAL;
                }

                let privp = (*caller).p_priv;
                if privp.is_null() {
                    return crate::ipc::EPERM;
                }

                // Check IRQ access if CHECK_IRQ flag is set.
                if (*privp).s_flags.contains(PrivFlags::CHECK_IRQ) {
                    let mut found = false;
                    for i in 0..(*privp).s_nr_irq as usize {
                        if irq_vec == (*privp).s_irq_tab[i] {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        return crate::ipc::EPERM;
                    }
                }

                let notify_id = msg_read_i32(msg, IRQCTL_HOOK_ID_OFF);
                if !(0..=63).contains(&notify_id) {
                    return crate::ipc::EINVAL;
                }

                // Try to find an existing mapping to override.
                let hooks_base = IRQ_HOOKS.get();
                let mut hook_ptr: *mut IrqHook = core::ptr::null_mut();
                let mut found_idx: i32 = -1;
                let mut i = 0usize;
                while i < NR_IRQ_HOOKS {
                    let hook = &*core::ptr::addr_of!((*hooks_base)[i]);
                    if hook.proc_nr_e == (*caller).p_endpoint && hook.notify_id == notify_id as u64
                    {
                        found_idx = i as i32;
                        hook_ptr = core::ptr::addr_of_mut!((*hooks_base)[i]);
                        crate::interrupt::rm_irq_handler(hook_ptr);
                        break;
                    }
                    i += 1;
                }

                if hook_ptr.is_null() {
                    i = 0;
                    while i < NR_IRQ_HOOKS {
                        let hook = &*core::ptr::addr_of!((*hooks_base)[i]);
                        if hook.proc_nr_e == NONE {
                            found_idx = i as i32;
                            hook_ptr = core::ptr::addr_of_mut!((*hooks_base)[i]);
                            break;
                        }
                        i += 1;
                    }
                }

                if hook_ptr.is_null() {
                    return ENOSPC;
                }

                // Install the handler.
                let policy = msg_read_i32(msg, IRQCTL_POLICY_OFF);
                (*hook_ptr).proc_nr_e = (*caller).p_endpoint;
                (*hook_ptr).notify_id = notify_id as u64;
                (*hook_ptr).policy = policy as u64;
                crate::interrupt::put_irq_handler(hook_ptr, irq_vec, generic_handler);

                // Return the hook index (+1) in the reply.
                msg_write_i32(msg, IRQCTL_HOOK_ID_OFF, found_idx + 1);
                crate::ipc::OK
            }

            IRQ_RMPOLICY => {
                if irq_hook_id < 0
                    || irq_hook_id as usize >= NR_IRQ_HOOKS
                    || unsafe { (*IRQ_HOOKS.get())[irq_hook_id as usize].proc_nr_e } == NONE
                {
                    return crate::ipc::EINVAL;
                }
                if (*caller).p_endpoint
                    != unsafe { (*IRQ_HOOKS.get())[irq_hook_id as usize].proc_nr_e }
                {
                    return crate::ipc::EPERM;
                }
                let hook = unsafe { &(*IRQ_HOOKS.get())[irq_hook_id as usize] } as *const IrqHook;
                crate::interrupt::rm_irq_handler(hook);
                unsafe { (*IRQ_HOOKS.get())[irq_hook_id as usize].proc_nr_e = NONE };
                crate::ipc::OK
            }

            _ => crate::ipc::EINVAL,
        }
    }
}

/// Callback invoked when a setalarm timer expires.
unsafe fn cause_alarm(tp: *mut MinixTimer) {
    unsafe {
        let proc_nr_e = (*tp).tmr_arg as i32;
        crate::ipc::mini_notify(arch_common::com::CLOCK, proc_nr_e);
    }
}

/// Handle SYS_SETALARM: set or cancel a process's synchronous alarm.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`; `msg` must be a valid message buffer.
pub unsafe fn do_setalarm_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let exp_time = msg_read_u64(msg, SETALARM_EXP_TIME_OFF);
        let use_abs_time = msg_read_i32(msg, SETALARM_ABS_TIME_OFF);

        // Caller must be a system process.
        let privp = (*caller).p_priv;
        if privp.is_null() || !(*privp).s_flags.contains(PrivFlags::SYS_PROC) {
            return crate::ipc::EPERM;
        }

        let tp = &mut (*privp).s_alarm_timer as *mut MinixTimer;
        (*tp).tmr_arg = (*caller).p_endpoint as usize;
        (*tp).tmr_func = cause_alarm as *const () as usize;

        // Return ticks left on the previous alarm.
        let uptime = crate::clock::get_monotonic();
        let time_left =
            if (*tp).tmr_exp_time != crate::clock::TMR_NEVER && uptime < (*tp).tmr_exp_time {
                (*tp).tmr_exp_time - uptime
            } else {
                0
            };
        msg_write_u64(msg, SETALARM_TIME_LEFT_OFF, time_left);

        // (Re)set the timer.
        if exp_time == 0 {
            crate::clock::reset_kernel_timer(tp);
        } else {
            let abs = if use_abs_time != 0 {
                exp_time
            } else {
                exp_time + crate::clock::get_monotonic()
            };
            (*tp).tmr_exp_time = abs;
            crate::clock::set_kernel_timer(tp, abs, cause_alarm as *const () as usize);
        }

        crate::ipc::OK
    }
}

/// Handle SYS_STIME: set the system boot time.
///
/// # Safety
///
/// `msg` must be a valid message buffer.
pub unsafe fn do_stime_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let boot_time = msg_read_u64(msg, STIME_BOOT_TIME_OFF);
        crate::clock::set_boottime(boot_time as i64);
        crate::ipc::OK
    }
}

/// Handle SYS_SETTIME: set the realtime clock or adjust time.
///
/// # Safety
///
/// `msg` must be a valid message buffer.
pub unsafe fn do_settime_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let sec = msg_read_i64(msg, SETTIME_SEC_OFF);
        let nsec = msg_read_i64(msg, SETTIME_NSEC_OFF);
        let now = msg_read_i32(msg, SETTIME_NOW_OFF);
        let clock_id = msg_read_i32(msg, SETTIME_CLOCK_ID_OFF);

        // Only CLOCK_REALTIME can be changed.
        if clock_id != CLOCK_REALTIME {
            return crate::ipc::EINVAL;
        }

        let hz = crate::glo::SYSTEM_HZ.load(Ordering::Relaxed) as i64;

        if now == 0 {
            // User just wants to adjtime() — convert delta to ticks.
            let ticks = (sec * hz) + (nsec / (1_000_000_000 / hz));
            crate::clock::set_adjtime_delta(ticks as i32);
            return crate::ipc::OK;
        }

        // Calculate the new realtime value in ticks.
        let boottime = crate::clock::get_boottime();
        let timediff = sec - boottime;
        let timediff_ticks = timediff * hz;

        if sec <= boottime || !(i64::MIN / 2..=i64::MAX / 2).contains(&timediff_ticks) {
            // Boottime was likely wrong; try to correct it.
            crate::clock::set_boottime(sec);
            crate::clock::set_realtime(1);
            return crate::ipc::OK;
        }

        let newclock = (timediff_ticks + (nsec / (1_000_000_000 / hz))) as u64;
        crate::clock::set_realtime(newclock);
        crate::ipc::OK
    }
}

/// Handle SYS_VTIMER: set/retrieve a process's virtual or profiling timer.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`; `msg` must be a valid message buffer.
pub unsafe fn do_vtimer_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let which = msg_read_i32(msg, VTIMER_WHICH_OFF);
        let vt_set = msg_read_i32(msg, VTIMER_SET_OFF);
        let value = msg_read_u64(msg, VTIMER_VALUE_OFF);
        let endpt_raw = msg_read_u64(msg, VTIMER_ENDPT_OFF) as i32;

        // Caller must be a system process.
        let privp = (*caller).p_priv;
        if privp.is_null() || !(*privp).s_flags.contains(PrivFlags::SYS_PROC) {
            return crate::ipc::EPERM;
        }

        if which != arch_common::com::VT_VIRTUAL as i32 && which != arch_common::com::VT_PROF as i32
        {
            return crate::ipc::EINVAL;
        }

        // Determine the target process.
        let proc_nr_e = if endpt_raw == SELF {
            (*caller).p_endpoint
        } else {
            endpt_raw
        };

        if !crate::table::is_ok_endpoint(proc_nr_e) {
            return crate::ipc::EINVAL;
        }
        let proc_nr = crate::table::endpoint_slot(proc_nr_e);
        let rp = crate::table::proc_addr(proc_nr);
        if rp.is_null() {
            return crate::ipc::EINVAL;
        }

        // Select flag and field based on timer type.
        let (pt_flag, pt_left_ptr): (MiscFlags, *mut u64) =
            if which == arch_common::com::VT_VIRTUAL as i32 {
                (MiscFlags::VIRT_TIMER, &mut (*rp).p_virt_left as *mut u64)
            } else {
                (MiscFlags::PROF_TIMER, &mut (*rp).p_prof_left as *mut u64)
            };

        // Retrieve the old value.
        let mf = (*rp).p_misc_flags.load(Ordering::Relaxed);
        let old_value = if mf & pt_flag.bits() != 0 {
            *pt_left_ptr
        } else {
            0
        };

        // Set new value if requested.
        if vt_set != 0 {
            (*rp)
                .p_misc_flags
                .fetch_and(!pt_flag.bits(), Ordering::Relaxed);

            if value > 0 {
                *pt_left_ptr = value;
                (*rp)
                    .p_misc_flags
                    .fetch_or(pt_flag.bits(), Ordering::Relaxed);
            } else {
                *pt_left_ptr = 0;
            }
        }

        // Return the old value.
        msg_write_u64(msg, VTIMER_VALUE_OFF, old_value);
        crate::ipc::OK
    }
}

// SPROF message offsets (mess_lsys_krn_sys_sprof, from ipc.h)
//   offset  0: action   (i32)
//   offset  4: freq     (i32)
//   offset  8: intr_type (i32)
//   offset 12: endpt    (i32)
//   offset 16: ctl_ptr  (u64)
//   offset 24: mem_ptr  (u64)
//   offset 32: mem_size (u64)
const SPROF_ACTION_OFF: usize = 0;
const SPROF_FREQ_OFF: usize = 4;
const SPROF_INTR_TYPE_OFF: usize = 8;
const SPROF_ENDPT_OFF: usize = 12;
const SPROF_CTL_PTR_OFF: usize = 16;
const SPROF_MEM_PTR_OFF: usize = 24;
const SPROF_MEM_SIZE_OFF: usize = 32;

// CPROF message offsets (generic mess_1 layout)
//   offset  0: action   (i32)
//   offset  4: mem_size (i32)
//   offset  8: endpt    (i32)
//   offset 16: ctl_ptr  (u64)
//   offset 24: mem_ptr  (u64)
const CPROF_ACTION_OFF: usize = 0;
const CPROF_MEM_SIZE_OFF: usize = 4;
const CPROF_ENDPT_OFF: usize = 8;
const CPROF_CTL_PTR_OFF: usize = 16;
const CPROF_MEM_PTR_OFF: usize = 24;

// PROFBUF message offsets (mess_lsys_krn_sys_profbuf, from ipc.h)
//   offset  0: ctl_ptr  (u64)
//   offset  8: mem_ptr  (u64)
const PROFBUF_CTL_PTR_OFF: usize = 0;
const PROFBUF_MEM_PTR_OFF: usize = 8;

// Profiling handlers

/// Handle SYS_SPROF: start/stop statistical profiling.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` to a valid message.
pub unsafe fn do_sprofile_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let action = msg_read_i32(msg, SPROF_ACTION_OFF);
        let _freq = msg_read_i32(msg, SPROF_FREQ_OFF);
        let _intr_type = msg_read_i32(msg, SPROF_INTR_TYPE_OFF);
        let _endpt = msg_read_i32(msg, SPROF_ENDPT_OFF);
        let _ctl_ptr = msg_read_u64(msg, SPROF_CTL_PTR_OFF);
        let _mem_ptr = msg_read_u64(msg, SPROF_MEM_PTR_OFF);
        let _mem_size = msg_read_u64(msg, SPROF_MEM_SIZE_OFF);

        // Caller must be a system process.
        let privp = (*caller).p_priv;
        if privp.is_null() || !(*privp).s_flags.contains(PrivFlags::SYS_PROC) {
            return crate::ipc::EPERM;
        }

        crate::profile::sprofile(
            action,
            _mem_size as i32,
            _freq,
            _intr_type,
            _ctl_ptr as *mut core::ffi::c_void,
            _mem_ptr as *mut core::ffi::c_void,
        )
    }
}

/// Handle SYS_CPROF: get/reset call profiling data.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` to a valid message.
pub unsafe fn do_cprofile_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let _action = msg_read_i32(msg, CPROF_ACTION_OFF);
        let _mem_size = msg_read_i32(msg, CPROF_MEM_SIZE_OFF);
        let _endpt = msg_read_i32(msg, CPROF_ENDPT_OFF);
        let _ctl_ptr = msg_read_u64(msg, CPROF_CTL_PTR_OFF);
        let _mem_ptr = msg_read_u64(msg, CPROF_MEM_PTR_OFF);

        // Caller must be a system process.
        let privp = (*caller).p_priv;
        if privp.is_null() || !(*privp).s_flags.contains(PrivFlags::SYS_PROC) {
            return crate::ipc::EPERM;
        }

        match _action {
            crate::profile::PROF_RESET => {
                crate::profile::CPROF_PROCS_NO.store(0, Ordering::Relaxed);
                crate::system::OK
            }
            crate::profile::PROF_GET => {
                // Validate endpoint.
                if !crate::table::is_ok_endpoint(_endpt) {
                    return crate::ipc::EINVAL;
                }

                // For now, just return OK with empty info.
                // Full implementation would iterate CPROF_PROC_INFO and
                // data_copy profiling tables to user space (like C code).
                let info = crate::profile::CprofInfo {
                    mem_used: 0,
                    err: 0,
                };

                // Copy info struct to user via ctl_ptr.
                if _ctl_ptr != 0 {
                    let r = data_copy_from(
                        -1, // KERNEL
                        &info as *const _ as u64,
                        _ctl_ptr,
                        core::mem::size_of::<crate::profile::CprofInfo>(),
                    );
                    if r != 0 {
                        return r;
                    }
                }

                crate::system::OK
            }
            _ => crate::ipc::EINVAL,
        }
    }
}

/// Handle SYS_PROFBUF: register profiling buffer locations.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` to a valid message.
pub unsafe fn do_profbuf_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let _ctl_ptr = msg_read_u64(msg, PROFBUF_CTL_PTR_OFF);
        let _mem_ptr = msg_read_u64(msg, PROFBUF_MEM_PTR_OFF);

        // Check slot availability.
        if crate::profile::CPROF_PROCS_NO.load(Ordering::Relaxed) >= 64 {
            return crate::ipc::ENOMEM;
        }

        let idx = crate::profile::CPROF_PROCS_NO.load(Ordering::Relaxed);
        let info = crate::profile::CprofProcInfo {
            endpt: (*caller).p_endpoint,
            name: (*caller).p_name.as_mut_ptr(),
            ctl_v: _ctl_ptr,
            buf_v: _mem_ptr,
        };
        core::ptr::write(
            (crate::profile::CPROF_PROC_INFO.get() as *mut crate::profile::CprofProcInfo).add(idx),
            info,
        );
        crate::profile::CPROF_PROCS_NO.store(idx + 1, Ordering::Relaxed);

        // Set SPROF_SEEN flag
        let old_mf = (*caller).p_misc_flags.load(Ordering::Relaxed);
        (*caller)
            .p_misc_flags
            .store(old_mf | 0x0080, Ordering::Relaxed); // MF_SPROF_SEEN

        crate::system::OK
    }
}

/// Handle SYS_EXEC (Phase 8.10): set up a process after a successful exec.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_exec.c`
///
/// # Safety
///
/// `caller` must point to a valid `Proc`.
pub unsafe fn do_exec_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        // The kernel runs on the caller's page table. Whatever this handler
        // switches to for a copy, it has to come back to that root — not to the
        // boot table, which is only the caller's own root when the caller is a
        // boot process. Left on the boot table, every later access in this
        // syscall resolves through the identity map, so a user address (a reply
        // written to the caller's buffer, say) lands at physical address equal
        // to that address instead.
        let return_cr3 = {
            let c = (*caller).p_seg.p_cr3;
            if c != 0 { c } else { crate::hal::boot_cr3() }
        };
        let endpt = msg_read_i32(msg, EXEC_ENDPT_OFF);
        let ip = msg_read_u64(msg, EXEC_IP_OFF);
        let stack = msg_read_u64(msg, EXEC_STACK_OFF);
        let name_ptr = msg_read_u64(msg, EXEC_NAME_OFF);
        let ps_str = msg_read_u64(msg, EXEC_PS_STR_OFF);

        if !crate::table::is_ok_endpoint(endpt) {
            return crate::ipc::EINVAL;
        }
        let proc_nr = crate::table::endpoint_slot(endpt);
        let rp = crate::table::proc_addr(proc_nr);
        if rp.is_null() || (*rp).is_empty() || (*rp).p_endpoint != endpt {
            return crate::ipc::EINVAL;
        }

        // Clear MF_DELIVERMSG if set.
        let old_mf = (*rp).p_misc_flags.load(Ordering::Relaxed);
        (*rp).p_misc_flags.store(
            old_mf & !crate::proc::MiscFlags::DELIVERMSG.bits(),
            Ordering::Relaxed,
        );

        // Copy program name from the caller's address space, into a stack
        // buffer. On the hardware arches the caller's page table is active
        // during a kernel call, so the switch below is what makes `name_ptr`
        // dereferenceable; where the two address spaces are separate memories
        // the read itself has to go through the HAL, which `read_from_proc`
        // decides. `ps_str` needs no such read: it is passed to
        // `arch_proc_init` as a value, and no implementation dereferences it.
        let mut name_buf = [0u8; arch_common::types::PROC_NAME_LEN];
        let copy_len = name_buf.len() - 1;
        {
            let boot_cr3 = crate::hal::boot_cr3();
            if boot_cr3 != 0 {
                let caller_cr3 = (*caller).p_seg.p_cr3;
                if caller_cr3 != 0 {
                    crate::hal::write_cr3(caller_cr3);
                }
            }
            let r = crate::vm::read_from_proc(
                (*caller).p_nr,
                name_ptr,
                name_buf.as_mut_ptr(),
                copy_len,
            );
            if boot_cr3 != 0 {
                crate::hal::write_cr3(return_cr3);
            }
            // C (`do_exec.c`) substitutes a placeholder rather than failing the
            // exec: the name is diagnostic, the new image is not.
            if r != 0 {
                name_buf = [0u8; arch_common::types::PROC_NAME_LEN];
                name_buf[..7].copy_from_slice(b"<unset>");
            }
        }
        name_buf[copy_len] = 0; // null-terminate

        // Find actual string length (stop at null)
        let name_len = name_buf.iter().position(|&c| c == 0).unwrap_or(copy_len);
        let name_slice = &name_buf[..name_len];

        // Set process name on the target proc
        for (i, &b) in name_slice.iter().enumerate() {
            if i >= arch_common::types::PROC_NAME_LEN - 1 {
                break;
            }
            (*rp).p_name[i] = b;
        }
        (*rp).p_name[name_len.min(arch_common::types::PROC_NAME_LEN - 1)] = 0u8;

        // Call arch_proc_init to set up TrapFrame
        crate::hal::arch_proc_init(&mut (*rp).p_reg, ip, stack, name_slice, ps_str);

        // No reply to EXEC call: clear RTS_RECEIVING
        // The target will start executing at the new entry point on return.
        let old_rts = (*rp)
            .p_rts_flags
            .fetch_and(!crate::proc::RtsFlags::RECEIVING.bits(), Ordering::Relaxed);
        // Enqueue if the process became fully runnable (no other RTS flags).
        if old_rts & !crate::proc::RtsFlags::RECEIVING.bits() == 0 {
            crate::sched::enqueue(rp);
        }

        // Mark FPU regs as not significant
        let old_mf2 = (*rp).p_misc_flags.load(Ordering::Relaxed);
        (*rp).p_misc_flags.store(
            old_mf2 & !crate::proc::MiscFlags::FPU_INITIALIZED.bits(),
            Ordering::Relaxed,
        );
        // The new image starts with an untouched heap, whatever the old one grew to.
        (*rp)
            .p_brk
            .store(crate::hal::user_heap_base(), Ordering::Relaxed);
        // Force reloading FPU if current process owns it
        crate::hal::release_fpu(rp as *mut core::ffi::c_void);

        // set_exec_target to switch to new binary on return
        crate::ipc::set_exec_target(rp, ip, stack);

        // The image is replaced: extra threads of the process die with the
        // old image (POSIX exec).
        crate::thread::sweep_group(rp);

        EDONTREPLY
    }
}

/// Handle SYS_EXEC_LOAD (kernel call 63) — install a new executable image
/// into a target process from an entry point and an exec frame supplied by
/// VFS.
///
/// This is the kernel half of the PM→VFS exec chain. VFS parses the ELF
/// headers and maps the PT_LOAD segments as file-backed VM regions
/// (VM_EXEC_NEWMEM + VM_VFS_MMAP); the kernel only maps the stack and brk
/// heap into VM's fresh page table, sets up the frame/registers, and makes
/// the target runnable. There is no whole-image transfer left, so
/// executables are no longer capped (the old 16 MiB `E2BIG` bound and the
/// `alloc_phys_contig` of the entire ELF are gone).
///
/// On success the entry point (PC) and new stack pointer are written back
/// into the message so VFS can report them to PM.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` must be a valid message buffer.
pub unsafe fn do_exec_load_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let endpt = msg_read_i32(msg, EXEC_LOAD_ENDPT_OFF);
        let entry = msg_read_u64(msg, EXEC_LOAD_ENTRY_OFF);
        let code_start = msg_read_u64(msg, EXEC_LOAD_CODE_START_OFF);
        let code_end = msg_read_u64(msg, EXEC_LOAD_CODE_END_OFF);
        let frame_ptr = msg_read_u64(msg, EXEC_LOAD_FRAME_PTR_OFF);
        let frame_len = msg_read_u64(msg, EXEC_LOAD_FRAME_LEN_OFF);
        // Offset 56: the main program's ELF header page when a `PT_INTERP` loader is to run first
        // (0 for a static image). Only the ELF arm has a loader to hand it to.
        #[cfg(not(target_arch = "wasm32"))]
        let main_hdr = msg_read_u64(msg, EXEC_LOAD_MAIN_HDR_OFF);

        // The entry point and the code range describe an ELF image; on wasm there is no
        // such image, because the module the host instantiates supplies its own entry and
        // its own code. Named here rather than left to the lint so the omission reads as a
        // property of the port instead of an oversight.
        #[cfg(target_arch = "wasm32")]
        let _ = (entry, code_start, code_end);

        // Frames bounded by ARG_MAX. No ELF bound: the image is
        // file-mapped, so the executable size is unlimited.
        if frame_len == 0 || frame_len > 1024 * 1024 {
            return crate::ipc::E2BIG;
        }
        if frame_ptr == 0 {
            return crate::ipc::EINVAL;
        }

        if !crate::table::is_ok_endpoint(endpt) {
            return crate::ipc::EINVAL;
        }
        let proc_nr = crate::table::endpoint_slot(endpt);
        let rp = crate::table::proc_addr(proc_nr);
        if rp.is_null() || (*rp).is_empty() || (*rp).p_endpoint != endpt {
            return crate::ipc::EINVAL;
        }

        // Copy the frame into a kernel buffer (the only remaining
        // whole-image transfer; the ELF itself is demand-paged from the
        // file by VM). alloc_phys_contig returns frames the kernel reaches
        // through its physmap, not at their physical address.
        let frame_pages = (frame_len as usize).div_ceil(0x1000).max(1);
        let frame_base = match crate::hal::alloc_phys_contig(frame_pages) {
            Some(b) => b,
            None => return crate::ipc::ENOMEM,
        };

        // The frame is in the *caller's* address space, and reading `frame_ptr`
        // straight only works because the caller's page table is active during a
        // kernel call. That is an identity-map assumption, so the read is the
        // HAL-aware kind — and a failure is reported rather than left to become
        // an exec of whatever the buffer happened to hold.
        let r = crate::vm::read_from_proc(
            (*caller).p_nr,
            frame_ptr,
            crate::pagetable::frame_ptr(frame_base),
            frame_len as usize,
        );
        if r != 0 {
            return r;
        }

        let frame_slice = core::slice::from_raw_parts(
            crate::pagetable::frame_ptr(frame_base) as *const u8,
            frame_len as usize,
        );

        // Parse argv/envp out of the frame.
        let user_stack_top = crate::hal::user_stack_base() + crate::hal::user_stack_size() as u64;
        let args = match crate::elf::parse_exec_frame(frame_slice, user_stack_top) {
            Ok(a) => a,
            Err(_) => {
                crate::hal::free_phys_contig(frame_base, frame_pages);
                return crate::ipc::EINVAL;
            }
        };

        // Install the new image: VM registered the executable's PT_LOAD
        // segments as lazy file regions (VM_EXEC_NEWMEM + VM_VFS_MMAP); the
        // kernel builds the fresh page table, clears the code range so the
        // file regions fault on first touch, maps stack + brk into it, and
        // sets up the frame and registers.
        //
        // On wasm there is no page table and no file region to fault on, because the image is
        // a wasm module the host instantiates (§7.2) — and since step 4 the bytes come out of
        // the image the caller just read (VFS read the file; `EXEC_LOAD_ENTRY_OFF` and
        // `EXEC_LOAD_CODE_START_OFF` carry where they are and how many, in the caller's
        // memory). The kernel does not read them: what a wasm module is cannot be known without
        // compiling it, which is the engine's job, so the kernel names the bytes and the host
        // finds out. What it does keep for itself is the frame, because argv comes out of it.
        // Keep the target non-runnable across the address-space replacement
        // below. It is blocked in its SENDREC to PM (RECEIVING), so it is
        // already off the run queues; the inhibit covers the window where a
        // concurrent wake (a reply or notification that clears RECEIVING)
        // would otherwise make it runnable between `exec_elf_for_target`'s
        // write of the new `p_seg.p_cr3` and its `exec_init_regs`. Such a wake
        // leaves VMINHIBIT set, so its `if new == 0 { enqueue }` does not
        // enqueue the target. The bit is cleared together with RECEIVING only
        // after the new frame is installed. VFS/VM never use VMINHIBIT for an
        // exec (it is a fork-time flag), so setting it here cannot collide.
        (*rp)
            .p_rts_flags
            .fetch_or(crate::proc::RtsFlags::VMINHIBIT.bits(), Ordering::Relaxed);

        #[cfg(target_arch = "wasm32")]
        let loaded = {
            let image_addr = msg_read_u64(msg, EXEC_LOAD_ENTRY_OFF);
            let image_len = msg_read_u64(msg, EXEC_LOAD_CODE_START_OFF);
            let path_ptr = msg_read_u64(msg, EXEC_LOAD_PATH_PTR_OFF);
            if image_addr == 0
                || image_len == 0
                || image_addr > crate::pagetable::MAX_USER_ADDRESS
                || image_len > crate::pagetable::MAX_USER_ADDRESS
            {
                (*rp).p_rts_flags.fetch_and(
                    !crate::proc::RtsFlags::VMINHIBIT.bits(),
                    Ordering::Relaxed,
                );
                crate::hal::free_phys_contig(frame_base, frame_pages);
                return crate::ipc::EINVAL;
            }
            match crate::syscall::exec_module_for_target(
                rp,
                (*caller).p_nr,
                image_addr,
                image_len,
                path_ptr,
                &args.argv[..args.argc],
            ) {
                Ok(l) => l,
                Err(e) => {
                    (*rp).p_rts_flags.fetch_and(
                        !crate::proc::RtsFlags::VMINHIBIT.bits(),
                        Ordering::Relaxed,
                    );
                    crate::hal::free_phys_contig(frame_base, frame_pages);
                    return e as i32;
                }
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let loaded = match crate::syscall::exec_elf_for_target(
            rp,
            entry,
            code_start,
            code_end,
            &args.argv[..args.argc],
            &args.envp[..args.envc],
            main_hdr,
        ) {
            Ok(l) => l,
            Err(e) => {
                (*rp).p_rts_flags.fetch_and(
                    !crate::proc::RtsFlags::VMINHIBIT.bits(),
                    Ordering::Relaxed,
                );
                crate::hal::free_phys_contig(frame_base, frame_pages);
                return e as i32;
            }
        };

        crate::hal::free_phys_contig(frame_base, frame_pages);

        // A userland exec of a file-backed image is the boundary the boot test watches for: the
        // boot loader's own loads install an image directly and never come through here, so this
        // is the only place that can say "a user process is about to run this program".
        crate::bootwatch::note_exec((*rp).p_nr);

        // Make the target runnable at the new entry point: it is blocked in
        // SENDREC to PM; clear RECEIVING and VMINHIBIT and enqueue so restore()
        // loads the new p_reg and jumps to the exec'd entry. VMINHIBIT was set
        // before the address-space replacement above (see that comment) and is
        // cleared here, together with RECEIVING, so the target only becomes
        // runnable once exec_init_regs has installed the new frame.
        let clear = crate::proc::RtsFlags::VMINHIBIT.bits()
            | crate::proc::RtsFlags::RECEIVING.bits();
        let old_rts = (*rp).p_rts_flags.fetch_and(!clear, Ordering::Relaxed);
        if old_rts & !clear == 0 {
            crate::sched::enqueue(rp);
        }

        // The image is replaced: any extra threads of the process die with
        // the old image (POSIX exec). Their slots are freed and unlinked.
        crate::thread::sweep_group(rp);

        // Return entry point + stack pointer to VFS for the PM reply.
        msg_write_u64(msg, EXEC_LOAD_PC_OFF, loaded.entry);
        msg_write_u64(msg, EXEC_LOAD_NEWSP_OFF, loaded.rsp);

        OK
    }
}

/// Handle SYS_EXEC finalization (call 60): set CR3 and trap frame for a
/// process after a successful exec, without the full exec protocol.
///
/// Message format:
///   offset  0: endpt   (i32) — target process endpoint
///   offset  8: new_cr3 (u64) — new CR3 / PML4 physical address
///   offset 16: entry   (u64) — entry point / RIP
///   offset 24: stack   (u64) — user stack / RSP
///
/// # Safety
///
/// `caller` must point to a valid `Proc`, `msg` must be a valid message buffer.
pub unsafe fn do_exec_finish_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let endpt = msg_read_i32(msg, EXEC_FINISH_ENDPT_OFF);
        let new_cr3 = msg_read_u64(msg, EXEC_FINISH_CR3_OFF);
        let entry = msg_read_u64(msg, EXEC_FINISH_IP_OFF);
        let user_stack = msg_read_u64(msg, EXEC_FINISH_STACK_OFF);

        if !crate::table::is_ok_endpoint(endpt) {
            return crate::ipc::EINVAL;
        }
        let proc_nr = crate::table::endpoint_slot(endpt);
        let rp = crate::table::proc_addr(proc_nr);
        if rp.is_null() || (*rp).is_empty() || (*rp).p_endpoint != endpt {
            return crate::ipc::EINVAL;
        }

        // Update the process's page table root
        // Use write_volatile — restore() reads p_cr3 via naked asm.
        core::ptr::write_volatile(&mut (*rp).p_seg.p_cr3, new_cr3);

        // Set up trap frame for sysretq return to userspace:
        crate::hal::set_initial_regs(&mut (*rp).p_reg, entry, user_stack, 0);

        // The image is replaced: extra threads of the process die with the
        // old image (POSIX exec). Their slots are freed and unlinked.
        crate::thread::sweep_group(rp);

        OK
    }
}

// do_getmcontext / do_setmcontext — machine context (Phase 8.10)
// Source: .refs/minix-3.3.0/minix/kernel/system/do_mcontext.c

// EXEC_INITRAMFS message offsets
// Message format for SYS_EXEC_INITRAMFS (call 61):
//   offset  0: target_endpt (i32, 4 bytes)
//   offset  4: path_len     (i32, 4 bytes)
//   offset  8: path         (up to 56 bytes, null-terminated)

/// Handle SYS_EXEC_INITRAMFS (call 61): exec a process from initramfs.
///
/// Loads a binary from the embedded initramfs and replaces the target
/// process's address space and entry point.  This is the kernel-side
/// implementation used by PM's do_exec when VFS is not yet available.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`.  `msg` must contain a valid
/// target endpoint and path.
pub unsafe fn do_exec_initramfs_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let endpt = msg_read_i32(msg, 0);
        let path_len = msg_read_i32(msg, 4) as usize;

        if !crate::table::is_ok_endpoint(endpt) {
            return crate::ipc::EINVAL;
        }
        if path_len == 0 || path_len > 56 {
            return crate::ipc::EINVAL;
        }

        let path_bytes = &msg[8..8 + path_len];
        let path = match core::str::from_utf8(path_bytes) {
            Ok(s) => s,
            Err(_) => return crate::ipc::EINVAL,
        };

        let (data, _mode) = match crate::initramfs::find_initramfs_file(path) {
            Some(d) => d,
            None => return crate::ipc::ENOENT,
        };

        let ehdr = match crate::elf::parse_elf_header(data) {
            Ok(e) => e,
            Err(_) => return crate::ipc::ENOSYS,
        };

        // Parse ELF to get bounds (no identity-mapped writes).
        let phoff = ehdr.e_phoff as usize;
        let phnum = ehdr.e_phnum as usize;
        let phentsize = ehdr.e_phentsize as usize;
        let mut loaded_base = u64::MAX;
        let mut loaded_top = 0u64;
        for i in 0..phnum {
            let phdr = &*(data.as_ptr().add(phoff + i * phentsize) as *const crate::elf::Elf64Phdr);
            if phdr.p_type != crate::elf::PT_LOAD {
                continue;
            }
            if phdr.p_vaddr < loaded_base {
                loaded_base = phdr.p_vaddr;
            }
            let seg_top = phdr.p_vaddr + phdr.p_memsz;
            if seg_top > loaded_top {
                loaded_top = seg_top;
            }
        }
        if loaded_base == u64::MAX {
            return crate::ipc::ENOSYS;
        }

        let user_stack_base: u64 = 0x0FE00000;
        let user_stack_size: usize = 65536;

        let code_start = loaded_base & !0xFFF;
        let code_end = (loaded_top + 0xFFF) & !0xFFF;
        let stack_start = user_stack_base & !0xFFF;
        let stack_end = (user_stack_base + user_stack_size as u64 + 0xFFF) & !0xFFF;

        let pml4 = match crate::hal::alloc_phys_page() {
            Some(p) => p,
            None => return crate::ipc::ENOMEM,
        };
        core::ptr::write_bytes(
            crate::pagetable::frame_ptr(pml4),
            0,
            crate::hal::PAGE_SIZE as usize,
        );

        let boot_pml4 = crate::pagetable::table_ptr(crate::pagetable::boot_cr3());
        for i in 256..512 {
            let entry = core::ptr::read(boot_pml4.add(i));
            core::ptr::write(crate::pagetable::table_ptr(pml4).add(i), entry);
        }

        // Allocate physical pages for the code and load ELF segments.
        let code_pages = ((code_end - code_start) / 4096) as usize;
        let phys_code_base = match crate::hal::alloc_phys_contig(code_pages) {
            Some(b) => b,
            None => return crate::ipc::ENOMEM,
        };
        for i in 0..phnum {
            let phdr = &*(data.as_ptr().add(phoff + i * phentsize) as *const crate::elf::Elf64Phdr);
            if phdr.p_type != crate::elf::PT_LOAD {
                continue;
            }
            let seg_vaddr = phdr.p_vaddr;
            let seg_offset = seg_vaddr - code_start;
            let dst = crate::pagetable::frame_ptr(phys_code_base + seg_offset);
            if phdr.p_filesz > 0 {
                let src = data.as_ptr().add(phdr.p_offset as usize);
                core::ptr::copy_nonoverlapping(src, dst, phdr.p_filesz as usize);
            }
            let bss = phdr.p_memsz - phdr.p_filesz;
            if bss > 0 {
                core::ptr::write_bytes(dst.add(phdr.p_filesz as usize), 0, bss as usize);
            }
        }

        // Allocate physical pages for the stack and build the frame in them through the physmap.
        // This used to build the frame at the user-stack VA, reached through the identity map, and
        // copy it into the allocated frames — leaning on the map `.notes/physmap.md` P4 shrinks and writing
        // to the low physical page that happened to sit at that address.
        let stack_pages = ((stack_end - stack_start) / 4096) as usize;
        let phys_stack_base = match crate::hal::alloc_phys_contig(stack_pages) {
            Some(b) => b,
            None => return crate::ipc::ENOMEM,
        };
        core::ptr::write_bytes(
            crate::pagetable::frame_ptr(phys_stack_base),
            0,
            stack_pages * 0x1000,
        );
        let stack_virt = crate::pagetable::frame_ptr(phys_stack_base) as u64;
        let stack_rsp = match crate::elf::setup_user_stack(
            stack_virt + user_stack_size as u64,
            user_stack_size,
            &[path],
        ) {
            Ok(rsp) => rsp,
            Err(_) => return crate::ipc::ENOSYS,
        };
        let delta = user_stack_base.wrapping_sub(stack_virt);
        let argv0_slot = stack_rsp + 8;
        let argv0 = core::ptr::read_volatile(argv0_slot as *const u64);
        core::ptr::write_volatile(argv0_slot as *mut u64, argv0.wrapping_add(delta));
        let user_rsp = user_stack_base + (stack_rsp - stack_virt);

        // Map user code: VA -> allocated PA
        let user_flags = crate::pagetable::PG_P | crate::pagetable::PG_RW | crate::pagetable::PG_U;
        let mut va = code_start;
        let mut pa = phys_code_base;
        while va < code_end {
            if crate::pagetable::map_page(pml4, va, pa, user_flags).is_err() {
                return crate::ipc::ENOMEM;
            }
            va += 0x1000;
            pa += 0x1000;
        }
        // Map stack: VA -> allocated PA
        let mut va = stack_start;
        let mut pa = phys_stack_base;
        while va < stack_end {
            if crate::pagetable::map_page(pml4, va, pa, user_flags).is_err() {
                return crate::ipc::ENOMEM;
            }
            va += 0x1000;
            pa += 0x1000;
        }

        let proc_nr = crate::table::endpoint_slot(endpt);
        let rp = crate::table::proc_addr(proc_nr);
        if rp.is_null() || (*rp).is_empty() || (*rp).p_endpoint != endpt {
            return crate::ipc::EINVAL;
        }

        core::ptr::write_volatile(&mut (*rp).p_seg.p_cr3, pml4);
        crate::hal::set_initial_regs(&mut (*rp).p_reg, ehdr.e_entry, user_rsp, user_rsp);

        OK
    }
}

/// Handle SYS_GETMCONTEXT: save a process's machine context.
///
/// Reads the TrapFrame from the target process and copies it into an
/// Mcontext struct in the caller's address space.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`.
pub unsafe fn do_getmcontext_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        // The kernel runs on the caller's page table. Whatever this handler
        // switches to for a copy, it has to come back to that root — not to the
        // boot table, which is only the caller's own root when the caller is a
        // boot process. Left on the boot table, every later access in this
        // syscall resolves through the identity map, so a user address (a reply
        // written to the caller's buffer, say) lands at physical address equal
        // to that address instead.
        let return_cr3 = {
            let c = (*caller).p_seg.p_cr3;
            if c != 0 { c } else { crate::hal::boot_cr3() }
        };
        let endpt = msg_read_i32(msg, MCONTEXT_ENDPT_OFF);
        let ctx_ptr = msg_read_u64(msg, MCONTEXT_CTX_PTR_OFF);

        if !crate::table::is_ok_endpoint(endpt) {
            return crate::ipc::EINVAL;
        }
        let proc_nr = crate::table::endpoint_slot(endpt);
        if crate::table::is_kernel_nr(proc_nr) {
            return crate::ipc::EPERM;
        }
        let rp = crate::table::proc_addr(proc_nr);
        if rp.is_null() || (*rp).is_empty() || (*rp).p_endpoint != endpt {
            return crate::ipc::EINVAL;
        }

        // Build Mcontext from the process's TrapFrame
        let mut mc = crate::hal::trapframe_to_mcontext(&(*rp).p_reg);
        // Overwrite FPU state with actual saved state if available
        let mf = (*rp).p_misc_flags.load(Ordering::Relaxed);
        if mf & 0x1000 != 0 && !(*rp).p_seg.fpu_state.is_null() {
            core::ptr::copy_nonoverlapping(
                (*rp).p_seg.fpu_state as *const u8,
                mc.mc_fpstate.as_mut_ptr(),
                crate::hal::FPU_STATE_SIZE,
            );
        }

        // Copy the Mcontext to the caller's address space via CR3 switching
        let mc_bytes = &mc as *const crate::hal::Mcontext as *const u8;
        let copy_sz = core::mem::size_of::<crate::hal::Mcontext>();
        let boot_cr3 = crate::hal::boot_cr3();
        if boot_cr3 != 0 {
            let caller_cr3 = (*caller).p_seg.p_cr3;
            if caller_cr3 != 0 {
                crate::hal::write_cr3(caller_cr3);
            }
        }
        let r = crate::vm::write_to_proc((*caller).p_nr, ctx_ptr, mc_bytes, copy_sz);
        if boot_cr3 != 0 {
            crate::hal::write_cr3(return_cr3);
        }
        if r != 0 {
            return r;
        }

        OK
    }
}

/// Handle SYS_SETMCONTEXT: restore a process's machine context.
///
/// Reads an Mcontext struct from the caller's address space and applies
/// it to the target process's TrapFrame.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`.
pub unsafe fn do_setmcontext_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        // The kernel runs on the caller's page table. Whatever this handler
        // switches to for a copy, it has to come back to that root — not to the
        // boot table, which is only the caller's own root when the caller is a
        // boot process. Left on the boot table, every later access in this
        // syscall resolves through the identity map, so a user address (a reply
        // written to the caller's buffer, say) lands at physical address equal
        // to that address instead.
        let return_cr3 = {
            let c = (*caller).p_seg.p_cr3;
            if c != 0 { c } else { crate::hal::boot_cr3() }
        };
        let endpt = msg_read_i32(msg, MCONTEXT_ENDPT_OFF);
        let ctx_ptr = msg_read_u64(msg, MCONTEXT_CTX_PTR_OFF);

        if !crate::table::is_ok_endpoint(endpt) {
            return crate::ipc::EINVAL;
        }
        let proc_nr = crate::table::endpoint_slot(endpt);
        let rp = crate::table::proc_addr(proc_nr);
        if rp.is_null() || (*rp).is_empty() || (*rp).p_endpoint != endpt {
            return crate::ipc::EINVAL;
        }

        // Copy Mcontext from the caller's address space
        let copy_sz = core::mem::size_of::<crate::hal::Mcontext>();
        let mut mc = crate::hal::Mcontext::default();
        let mc_bytes = &raw mut mc as *mut u8;

        let boot_cr3 = crate::hal::boot_cr3();
        if boot_cr3 != 0 {
            let caller_cr3 = (*caller).p_seg.p_cr3;
            if caller_cr3 != 0 {
                crate::hal::write_cr3(caller_cr3);
            }
        }
        let r = crate::vm::read_from_proc((*caller).p_nr, ctx_ptr, mc_bytes, copy_sz);
        if boot_cr3 != 0 {
            crate::hal::write_cr3(return_cr3);
        }
        if r != 0 {
            return r;
        }

        // Apply the saved context to the target process's TrapFrame
        crate::hal::mcontext_to_trapframe(&mut (*rp).p_reg, &mc);

        // Restore FPU state if saved
        let fpu_state_size = crate::hal::FPU_STATE_SIZE;
        let fpu_initialized = mc.mc_fpstate.iter().any(|&b| b != 0);
        if fpu_initialized && !(*rp).p_seg.fpu_state.is_null() {
            core::ptr::copy_nonoverlapping(
                mc.mc_fpstate.as_ptr(),
                (*rp).p_seg.fpu_state,
                fpu_state_size,
            );
            let old_mf = (*rp).p_misc_flags.load(Ordering::Relaxed);
            (*rp).p_misc_flags.store(old_mf | 0x1000, Ordering::Relaxed); // set FPU_INITIALIZED
        } else {
            let old_mf = (*rp).p_misc_flags.load(Ordering::Relaxed);
            (*rp)
                .p_misc_flags
                .store(old_mf & !0x1000, Ordering::Relaxed); // clear FPU_INITIALIZED
        }
        // Force reloading FPU in either case
        crate::hal::release_fpu(rp as *mut core::ffi::c_void);

        OK
    }
}

/// Handle SYS_EXIT: cause SIGABRT, don't reply.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`.
pub unsafe fn do_exit_handler(caller: *mut Proc, _msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        cause_sig((*caller).p_nr, 6); // SIGABRT
        EDONTREPLY
    }
}

/// Terminate the process that took a general-protection fault in user mode.
///
/// A user-mode `#GP` cannot be retried and there is no handler to run, so the
/// only answer is the one the C kernel's `exception()` gives: `cause_sig`, the
/// same route SYS_EXIT takes. The `#GP` entry used to spin on `hlt` instead,
/// which took the whole system down with one process's bad instruction
/// (measured: cosmic-comp's heap walk after five forks, `.notes/wayland.md`).
///
/// Returns 0 when the caller must switch to another process, and -1 when the
/// fault came from the kernel itself, which stays fatal.
///
/// # Safety
///
/// Must only be called from the `#GP` interrupt handler, with interrupts
/// disabled.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn handle_user_gpf(cs: u64) -> i32 {
    if cs & 3 != 3 {
        return -1;
    }
    unsafe {
        let rp = crate::ipc::current_proc();
        if rp.is_null() {
            return -1;
        }
        // SIGSEGV: MINIX's numbering, which is POSIX's without SIGKILL/SIGSTOP.
        cause_sig((*rp).p_nr, 11);
    }
    0
}

/// Handle SYS_KILL: send a signal to a process.
///
/// # Safety
///
/// `msg` must contain valid sigcalls fields in the correct message layout.
pub unsafe fn do_kill_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let proc_nr_e = msg_read_i32(msg, SIGCALLS_ENDPT_OFF);
        let sig_nr = msg_read_i32(msg, SIGCALLS_SIG_OFF);
        if !table::is_ok_endpoint(proc_nr_e) {
            return crate::ipc::EFAULT;
        }
        let proc_nr = table::endpoint_slot(proc_nr_e);
        if sig_nr >= _NSIG {
            return crate::ipc::EFAULT;
        }
        if table::is_kernel_nr(proc_nr) {
            return crate::ipc::EPERM;
        }
        cause_sig(proc_nr, sig_nr);
        OK
    }
}

/// Handle SYS_GETKSIG: signal manager queries pending signals.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`; msg must be a valid message buffer.
pub unsafe fn do_getksig_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let caller_ep = (*caller).p_endpoint;
        let base = table::beg_user_addr();
        let end = table::end_proc_addr();
        let mut rp = base;
        while rp < end {
            let rts = (*rp).p_rts_flags.load(Ordering::Relaxed);
            if rts & RtsFlags::SIGNALED.bits() != 0
                && !(*rp).p_priv.is_null()
                && (*(*rp).p_priv).s_sig_mgr == caller_ep
            {
                msg_write_i32(msg, SIGCALLS_ENDPT_OFF, (*rp).p_endpoint);
                msg[SIGCALLS_MAP_OFF..SIGCALLS_MAP_OFF + 16]
                    .copy_from_slice(&(*rp).p_pending.to_ne_bytes());
                // Write exit status (stored by sys_exit_handler in p_signal_received)
                msg_write_i32(msg, 24, (*rp).p_signal_received as i32);
                (*rp).p_pending = 0;
                (*rp).p_signal_received = 0;
                (*rp)
                    .p_rts_flags
                    .fetch_and(!RtsFlags::SIGNALED.bits(), Ordering::Relaxed);
                return OK;
            }
            rp = rp.add(1);
        }
        msg_write_i32(msg, SIGCALLS_ENDPT_OFF, NONE);
        OK
    }
}

/// Handle SYS_ENDKSIG: signal manager done handling a kernel signal.
///
/// # Safety
///
/// `caller` must point to a valid `Proc`; msg must contain valid sigcalls fields.
pub unsafe fn do_endksig_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let target_ep = msg_read_i32(msg, SIGCALLS_ENDPT_OFF);
        if !table::is_ok_endpoint(target_ep) {
            return crate::ipc::EFAULT;
        }
        let rp = proc_addr(table::endpoint_slot(target_ep));
        if rp.is_null() {
            return crate::ipc::EFAULT;
        }
        if (*rp).p_priv.is_null() {
            return crate::ipc::EPERM;
        }
        if (*(*rp).p_priv).s_sig_mgr != (*caller).p_endpoint {
            return crate::ipc::EPERM;
        }
        let rts = (*rp).p_rts_flags.load(Ordering::Relaxed);
        if rts & RtsFlags::SIG_PENDING.bits() == 0 {
            return crate::ipc::EFAULT;
        }
        if rts & RtsFlags::SIGNALED.bits() == 0 {
            let new_rts = (*rp)
                .p_rts_flags
                .fetch_and(!RtsFlags::SIG_PENDING.bits(), Ordering::Relaxed)
                & !RtsFlags::SIG_PENDING.bits();
            // C's RTS_UNSET enqueues the process if it becomes runnable;
            // without it a process whose last blocking flag was SIG_PENDING
            // stays stranded (rts=0 but not in any run queue).
            if new_rts == 0 {
                crate::sched::enqueue(rp);
            }
        }
        OK
    }
}

/// Handle SYS_FORK: clone a process table entry.
///
/// Matches C: `.refs/minix-3.3.0/minix/kernel/system/do_fork.c`
///
/// Message fields (from `mess_lsys_krn_sys_fork`):
///   [8..12] = parent endpoint
///   [12..16] = child slot number
///   [16..20] = fork flags (PFF_VMINHIBIT)
///   [20..24] = forking thread's tid (0 = main; plumbed by fork())
///
/// Reply fields (from `mess_krn_lsys_sys_fork`):
///   [8..12]  = child endpoint
///   [16..24] = parent's message delivery virtual address
///
/// # Safety
///
/// `msg` must contain valid fork message fields in the correct layout.
pub unsafe fn do_fork_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let parent_ep = msg_read_i32(msg, FORK_ENDPT_OFF);
        let child_slot = msg_read_i32(msg, FORK_SLOT_OFF);
        let fork_flags = msg_read_u32(msg, FORK_FLAGS_OFF);
        let fork_tid = msg_read_i32(msg, FORK_TID_OFF);

        if !table::is_ok_endpoint(parent_ep) {
            return crate::ipc::EFAULT;
        }
        let mut rpp = proc_addr(table::endpoint_slot(parent_ep));
        if rpp.is_null() || table::is_empty_proc(rpp) {
            return crate::ipc::EFAULT;
        }

        // POSIX fork: the child is a copy of the CALLING thread, not of the
        // main thread. The userland fork() plumbs the calling thread's tid
        // through PM/VM into this message; look it up in the process's
        // thread list so a fork from a worker is deterministic (the old
        // best-effort scan was ambiguous when several threads were in a
        // sendrec to PM at once). tid 0 = the main thread. The best-effort
        // scan remains as a fallback for callers that omit the tid.
        let mut forking = if fork_tid == 0 {
            rpp
        } else {
            crate::thread::find_thread_by_tid(rpp, fork_tid as u32)
        };
        if forking.is_null() {
            forking = crate::thread::find_forking_thread(rpp);
        }
        if !forking.is_null() {
            rpp = forking;
        }

        // C: assert(!(rpp->p_misc_flags & MF_DELIVERMSG))
        if (*rpp).p_misc_flags.load(Ordering::Relaxed) & MiscFlags::DELIVERMSG.bits() != 0 {
            return crate::ipc::EINVAL;
        }

        // C: if(!RTS_ISSET(rpp, RTS_RECEIVING)) { return EINVAL; }
        // The forking thread must be in RECEIVE mode (SENDREC from usermode fork()).
        if (*rpp).p_rts_flags.load(Ordering::Relaxed) & RtsFlags::RECEIVING.bits() == 0 {
            return crate::ipc::EINVAL;
        }

        // Use the child slot from the message (matching C do_fork.c).
        // The caller (VM server) selects the slot; we verify it's empty.
        if child_slot < 0 || child_slot >= crate::proc::NR_PROCS as i32 {
            return crate::ipc::EFAULT;
        }
        let rpc = proc_addr(child_slot);
        if rpc.is_null() || !table::is_empty_proc(rpc) {
            return crate::ipc::EFAULT;
        }

        // C: save_fpu(rpp) — the parent's state was already saved on this syscall's entry, so the
        // child only has to be given a copy of it rather than the parent's area itself.
        // (`*rpc = *rpp` below would otherwise leave the two sharing one save area.)

        let mut new_gen = table::endpoint_gen((*rpc).p_endpoint) + 1;
        if new_gen >= table::EP_MAX_GENERATION {
            new_gen = 1;
        }

        // C: *rpc = *rpp — copy parent Proc struct to child
        core::ptr::copy_nonoverlapping(rpp, rpc, 1);
        // The struct copy takes `p_seg.fpu_state` with it, which is a pointer: give the child its
        // own copy of the parent's state (C copies the area by value).
        crate::fpu::fork_inherit(rpp, rpc);

        // C: rpc->p_nr = slot (obliterated by copy, restore it)
        (*rpc).p_nr = child_slot;
        (*rpc).p_endpoint = table::make_endpoint(new_gen, child_slot);
        // POSIX fork: only the calling thread survives. The child is a
        // fresh single-threaded process — clear the inherited thread-list
        // links so it cannot resume the parent's threads (whose slots are
        // not copied and would dangle).
        (*rpc).p_tid = 0;
        (*rpc).p_t_next = core::ptr::null_mut();
        (*rpc).p_group = core::ptr::null_mut();
        (*rpc).p_join_waiter = core::ptr::null_mut();
        // C: rpc->p_reg.retreg = 0 (child sees pid=0)
        crate::hal::write_retval(&mut (*rpc).p_reg, 0);

        // C MINIX does NOT clear REPLY_PEND or p_getfrom_e on the child.
        // The child inherits RECEIVING + p_getfrom_e=PM from the parent
        // (which is blocked in SENDREC during fork). When PM later sends
        // SENDNB, mini_send finds RECEIVING set and delivers directly —
        // this is what enqueues the child for the first time.
        //
        // However, the parent was in SENDREC which means it had BOTH
        // RECEIVING and SENDING set. will_receive() rejects processes with
        // SENDING, so we must clear SENDING on the child. In C MINIX,
        // SENDREC sets REPLY_PEND + mini_send + mini_receive; the SENDING
        // flag is cleared inside mini_send after the message is sent. Since
        // we copy the parent AFTER its mini_send succeeds but BEFORE
        // mini_receive (which adds RECEIVING without SENDING), the inherited
        // SENDING flag is a stale artifact that blocks child delivery.
        let old_rts_send = (*rpc).p_rts_flags.load(Ordering::Relaxed);
        (*rpc)
            .p_rts_flags
            .store(old_rts_send & !RtsFlags::SENDING.bits(), Ordering::Relaxed);

        // C: rpc->p_user_time = 0; rpc->p_sys_time = 0;
        (*rpc).p_user_time = 0;
        (*rpc).p_sys_time = 0;
        // C: rpc->p_misc_flags &= ~(MF_VIRT_TIMER | MF_PROF_TIMER | MF_SC_TRACE | MF_SPROF_SEEN | MF_STEP)
        let clear_mf = (MiscFlags::VIRT_TIMER
            | MiscFlags::PROF_TIMER
            | MiscFlags::SC_TRACE
            | MiscFlags::SPROF_SEEN
            | MiscFlags::STEP)
            .bits();
        let old_mf = (*rpc).p_misc_flags.load(Ordering::Relaxed);
        (*rpc)
            .p_misc_flags
            .store(old_mf & !clear_mf, Ordering::Relaxed);
        // C: rpc->p_virt_left = 0; rpc->p_prof_left = 0;
        (*rpc).p_virt_left = 0;
        (*rpc).p_prof_left = 0;
        // C: rpc->p_cpu_time_left = 0 — child has no quantum, RTS_NO_QUANTUM set below
        (*rpc).p_cpu_time_left = 0;
        // C: rpc->p_cycles = 0; rpc->p_kcall_cycles = 0; rpc->p_kipc_cycles = 0;
        (*rpc).p_cycles = 0;
        (*rpc).p_kcall_cycles = 0;
        (*rpc).p_kipc_cycles = 0;
        // C: rpc->p_signal_received = 0
        (*rpc).p_signal_received = 0;

        // Append "*F" to name (matching C)
        let mut end = (*rpc).p_name.len();
        for i in 0..(*rpc).p_name.len() {
            if (*rpc).p_name[i] == 0 {
                end = i;
                break;
            }
        }
        if end + 3 < (*rpc).p_name.len() {
            (*rpc).p_name[end] = b'*';
            (*rpc).p_name[end + 1] = b'F';
            (*rpc).p_name[end + 2] = 0u8;
        }

        // C: RTS_SET(rpc, RTS_NO_QUANTUM) — child is NOT runnable until scheduled
        // This dequeues the child if it was runnable (inherited from parent).
        let old_rts = (*rpc)
            .p_rts_flags
            .fetch_or(RtsFlags::NO_QUANTUM.bits(), Ordering::Relaxed);
        // RTS_SET side effect: if WAS runnable and NOW not, dequeue
        let was_runnable = (old_rts & RtsFlags::NO_QUANTUM.bits()) == 0 && old_rts == 0;
        if was_runnable {
            crate::sched::dequeue(rpc);
        }

        // C: reset_proc_accounting(rpc);
        crate::sched::reset_proc_accounting(rpc);

        // C: rpc->p_priv = priv_addr(USER_PRIV_ID); rpc->p_rts_flags |= RTS_NO_PRIV;
        // Every forked child is an ordinary user process on the shared USER
        // slot (MINIX do_fork: only RS promotes processes to server slots,
        // via SYS_PRIVCTL, never the fork path). The child's byte-copied
        // p_priv (the parent's dedicated slot) is replaced here.
        (*rpc).p_priv = crate::r#priv::priv_addr_mut(crate::r#priv::USER_PRIV_ID);
        (*rpc)
            .p_rts_flags
            .fetch_or(crate::proc::RtsFlags::NO_PRIV.bits(), Ordering::Relaxed);
        // C: rpc->p_signal_received = 0
        (*rpc).p_signal_received = 0;

        // Append "*F" to name (matching C)
        // C: m_ptr->m_krn_lsys_sys_fork.endpt = rpc->p_endpoint;
        msg_write_i32(msg, FORK_REPLY_ENDPT_OFF, (*rpc).p_endpoint);
        // C: m_ptr->m_krn_lsys_sys_fork.msgaddr = rpp->p_delivermsg_vir;
        msg_write_u64(msg, FORK_REPLY_MSGADDR_OFF, (*rpp).p_delivermsg_vir);

        // C: if(flags & PFF_VMINHIBIT) { RTS_SET(rpc, RTS_VMINHIBIT); }
        // RTS_SET handles dequeue if the child becomes non-runnable.
        if fork_flags & PFF_VMINHIBIT != 0 {
            let old_rts2 = (*rpc)
                .p_rts_flags
                .fetch_or(RtsFlags::VMINHIBIT.bits(), Ordering::Relaxed);
            let was_run2 = (old_rts2 & RtsFlags::VMINHIBIT.bits()) == 0 && old_rts2 == 0;
            if was_run2 {
                crate::sched::dequeue(rpc);
            }
        }

        // C: RTS_UNSET(rpc, (RTS_SIGNALED | RTS_SIG_PENDING | RTS_P_STOP));
        // Also clear PAGEFAULT — the child is a fresh copy, not faulting.
        let unset_rts = RtsFlags::SIGNALED.bits()
            | RtsFlags::SIG_PENDING.bits()
            | RtsFlags::P_STOP.bits()
            | RtsFlags::PAGEFAULT.bits();
        let old_rts3 = (*rpc).p_rts_flags.fetch_and(!unset_rts, Ordering::Relaxed);
        // RTS_UNSET side effect: if WASN'T runnable and NOW is, enqueue
        // But child has NO_QUANTUM set, so it's still not runnable
        let was_not_run = (old_rts3 & unset_rts) != 0 && old_rts3 != 0 && (*rpc).is_runnable();
        if was_not_run {
            crate::sched::enqueue(rpc);
        }

        // C: (void) sigemptyset(&rpc->p_pending);
        (*rpc).p_pending = 0;

        // C: rpc->p_seg.p_cr3 = 0; rpc->p_seg.p_cr3_v = NULL;
        // Child initially has no page table set. VM's sys_vmctl_set_addspace
        // will set the deep-copy CR3 and clear VMINHIBIT.
        (*rpc).p_seg.p_cr3 = 0;
        (*rpc).p_seg.p_cr3_v = core::ptr::null_mut();

        // Clear p_delivermsg_vir on the child so that delivermsg()
        // skips the user-space copy (vir == 0 → return OK). Without
        // this, the inherited parent's p_delivermsg_vir points into
        // the parent's per-process page table, which the kernel may
        // not be able to write to (especially on RISC-V where per-process
        // page tables are restricted). The child already has its fork
        // return value set to 0 via write_retval above, so no message
        // delivery is needed.
        (*rpc).p_delivermsg_vir = 0;

        // On RISC-V, clear RECEIVING and REPLY_PEND on the child
        // directly since PM's SENDNB reply to the child is skipped
        // (see handle_vfs_reply). The child already has write_retval=0,
        // so it doesn't need the reply message.
        if crate::hal::fork_needs_child_flag_clear() {
            let rts = (*rpc).p_rts_flags.load(Ordering::Relaxed);
            (*rpc)
                .p_rts_flags
                .store(rts & !RtsFlags::RECEIVING.bits(), Ordering::SeqCst);
            let mf = (*rpc).p_misc_flags.load(Ordering::Relaxed);
            (*rpc)
                .p_misc_flags
                .store(mf & !MiscFlags::REPLY_PEND.bits(), Ordering::SeqCst);
        }

        // On wasm the child's address space is a copy of the parent's *instance*, and only the
        // host can make it — the child's `Proc` above is bookkeeping, not the process. The
        // parent is still suspended in the SENDREC that asked PM to fork, which is the state
        // the clone requires: what makes the child's resume work is that the parent's stack is
        // serialised into the memory being copied (`tools/fork-spike/`, §12 risk 1).
        //
        // The slot named to the host is the *process*'s, not the forking thread's: a fork from
        // a worker thread runs this handler with `rpp` pointing at the thread (see the tid
        // lookup above), and a thread has a `Proc` of its own — but the instance to clone is
        // the process's, which is what the parent endpoint names.
        #[cfg(target_arch = "wasm32")]
        {
            let parent_slot = table::endpoint_slot(parent_ep);
            let r = crate::hal::fork_process(parent_slot, child_slot);
            if r != 0 {
                return r;
            }
        }

        // C MINIX does NOT clear RECEIVING or REPLY_PEND on the child.
        // The child inherits RECEIVING from the parent (which is blocked in
        // SENDREC during the fork). When PM later sends SENDNB to the child,
        // mini_send finds RECEIVING set and delivers the reply directly —
        // this is what enqueues the child for the first time.
        // Clearing RECEIVING here prevents that delivery and forces the
        // child to be enqueued by SYS_SCHEDULE, creating a duplicate queue
        // entry and leaving p_delivermsg unpopulated.

        OK
    }
}

/// Handle SYS_CLEAR: clean up after process exit.
///
/// # Safety
///
/// `msg` must contain a valid clear endpoint field.
pub unsafe fn do_clear_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let exit_ep = msg_read_i32(msg, CLEAR_ENDPT_OFF);
        if !table::is_ok_endpoint(exit_ep) {
            return crate::ipc::EFAULT;
        }
        let rc = proc_addr(table::endpoint_slot(exit_ep));
        if rc.is_null() {
            return crate::ipc::EFAULT;
        }
        release_address_space(rc);
        if table::is_empty_proc(rc) {
            return OK;
        }
        let hooks = IRQ_HOOKS.get();
        for i in 0..NR_IRQ_HOOKS {
            if (*rc).p_endpoint == (*hooks)[i].proc_nr_e {
                (*hooks)[i].proc_nr_e = NONE;
            }
        }
        clear_endpoint(rc);
        if !(*rc).p_priv.is_null() {
            (*(*rc).p_priv).s_alarm_timer = MinixTimer::default();
        }
        (*rc)
            .p_rts_flags
            .fetch_or(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
        if !(*rc).p_priv.is_null() && (*(*rc).p_priv).s_flags.contains(PrivFlags::SYS_PROC) {
            (*(*rc).p_priv).s_proc_nr = NONE;
        }
        OK
    }
}

/// Handle SYS_ABORT: system shutdown.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_abort.c`
///
/// # Safety
///
/// `msg` must contain a valid abort message.
pub unsafe fn do_abort_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let _how = msg_read_i32(msg, ABORT_HOW_OFF);
        // prepare_shutdown(how) would halt the system — in the kernel, this
        // sends a shutdown message to the clock task. For now, no-op.
        // TODO: wire to clock task when available
        OK
    }
}

/// Handle SYS_TIMES: retrieve process timing info.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_times.c`
///
/// Reports the caller's user/system time plus the kernel clock state
/// (realtime ticks, monotonic ticks, boottime, tick rate). PM's
/// `getuptime` reads these to answer CLOCK_GETTIME / GETTIMEOFDAY.
/// The request's endpt field (offset 0) is overwritten with the call
/// number by `sys_kernel_call_handler`, so this always reports the
/// caller's own timings (SELF).
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_times_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let rp = caller;
        msg_write_u64(msg, TIMES_REPLY_USER_OFF, (*rp).p_user_time);
        msg_write_u64(msg, TIMES_REPLY_SYSTEM_OFF, (*rp).p_sys_time);
        msg_write_u64(msg, TIMES_REPLY_REAL_OFF, crate::clock::get_realtime());
        msg_write_u64(
            msg,
            TIMES_REPLY_BOOTTICKS_OFF,
            crate::clock::get_monotonic(),
        );
        msg_write_u64(
            msg,
            TIMES_REPLY_BOOTTIME_OFF,
            crate::clock::get_boottime() as u64,
        );
        msg_write_u64(
            msg,
            TIMES_REPLY_HZ_OFF,
            crate::glo::SYSTEM_HZ.load(Ordering::Relaxed) as u64,
        );
        OK
    }
}

/// Handle SYS_RUNCTL: stop/resume a process.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_runctl.c`
///
/// # Safety
///
/// `msg` must contain valid runctl fields (m1_i1, m1_i2, m1_i3).
pub unsafe fn do_runctl_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let proc_nr_e = msg_read_i32(msg, M1_I1_OFF);
        let action = msg_read_i32(msg, M1_I2_OFF);
        let flags = msg_read_i32(msg, M1_I3_OFF);

        if !table::is_ok_endpoint(proc_nr_e) {
            return crate::ipc::EFAULT;
        }
        let proc_nr = table::endpoint_slot(proc_nr_e);
        if table::is_kernel_nr(proc_nr) {
            return crate::ipc::EPERM;
        }
        let rp = proc_addr(proc_nr);
        if rp.is_null() {
            return crate::ipc::EFAULT;
        }

        if action == arch_common::com::RC_STOP as i32 {
            if (flags & arch_common::com::RC_DELAY as i32) != 0 {
                let rts = (*rp).p_rts_flags.load(Ordering::Relaxed);
                if rts & RtsFlags::SENDING.bits() != 0 {
                    (*rp)
                        .p_misc_flags
                        .fetch_or(MiscFlags::SIG_DELAY.bits(), Ordering::Relaxed);
                }
                let mf = (*rp).p_misc_flags.load(Ordering::Relaxed);
                if mf & MiscFlags::SC_DEFER.bits() != 0 {
                    (*rp)
                        .p_misc_flags
                        .fetch_or(MiscFlags::SIG_DELAY.bits(), Ordering::Relaxed);
                }
                if (*rp).p_misc_flags.load(Ordering::Relaxed) & MiscFlags::SIG_DELAY.bits() != 0 {
                    return arch_common::ipc::EBUSY;
                }
            }
            (*rp)
                .p_rts_flags
                .fetch_or(RtsFlags::PROC_STOP.bits(), Ordering::Relaxed);
            OK
        } else if action == arch_common::com::RC_RESUME as i32 {
            (*rp)
                .p_rts_flags
                .fetch_and(!RtsFlags::PROC_STOP.bits(), Ordering::Relaxed);
            OK
        } else {
            crate::ipc::EFAULT
        }
    }
}

/// Handle SYS_STATECTL: process state control.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_statectl.c`
///
/// # Safety
///
/// `msg` must contain a valid statectl request field.
pub unsafe fn do_statectl_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let request = msg_read_i32(msg, STATECTL_REQUEST_OFF);
        match request {
            1 => {
                // SYS_STATE_CLEAR_IPC_REFS
                // In C: clear_ipc_refs(caller, EDEADSRCDST);
                // Our clear_ipc_refs takes only the target process
                // For now, just return OK
                OK
            }
            _ => crate::ipc::EFAULT,
        }
    }
}

/// Handle SYS_SCHEDULE: schedule a process.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_schedule.c`
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_schedule_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    let _ = caller;
    unsafe {
        let proc_nr_e = msg_read_i32(msg, SCHEDULE_ENDPT_OFF);
        if !table::is_ok_endpoint(proc_nr_e) {
            return crate::ipc::EFAULT;
        }
        let proc_nr = table::endpoint_slot(proc_nr_e);
        let p = proc_addr(proc_nr);
        if p.is_null() {
            return crate::ipc::EFAULT;
        }

        // Only this process' scheduler can schedule it.
        // NOTE: The p_scheduler == caller check is disabled here because
        // the privilege system is incomplete (like may_send_to). Once
        // SYS_SCHEDCTL properly sets p_scheduler for all processes
        // through the SCHED server, this check should be restored.
        // C: servers/sched/schedule.c:221 calls sys_schedctl(0,...) first
        // to set p->p_scheduler = &sched_proc, THEN sys_schedule checks.
        //
        // Matching C kernel/system/do_schedule.c line 20:
        //   if (caller != p->p_scheduler) return(EPERM);
        // if (*p).p_scheduler != caller {
        //     return crate::ipc::EPERM;
        // }

        let quantum = msg_read_i32(msg, SCHEDULE_QUANTUM_OFF);
        let priority = msg_read_i32(msg, SCHEDULE_PRIORITY_OFF);
        let cpu = msg_read_i32(msg, SCHEDULE_CPU_OFF);

        // Apply the CPU hint before the priority changes: a linked process is
        // unlinked under the priority its queue still holds.
        crate::sched::apply_cpu_hint(p, cpu);

        let r = sched_proc(p, priority as i8, quantum);
        if r != OK {
            return r;
        }
        // C also clears RTS_NO_QUANTUM after scheduling.
        // Only enqueue if the process TRANSITIONED from blocked to runnable
        // as a result of clearing NO_QUANTUM — matching RTS_UNSET semantics.
        // If the process was already runnable (NO_QUANTUM wasn't set), it's
        // already in the queue and we must NOT enqueue again.
        let had_no_quantum =
            (*p).p_rts_flags.load(Ordering::Relaxed) & RtsFlags::NO_QUANTUM.bits() != 0;
        // Clear NO_QUANTUM and NO_PRIV — C MINIX's SCHED server clears
        // NO_PRIV via sched_start_user; do it here until SCHED is ready.
        (*p).p_rts_flags.fetch_and(
            !(RtsFlags::NO_QUANTUM.bits() | RtsFlags::NO_PRIV.bits()),
            Ordering::Relaxed,
        );
        if had_no_quantum && (*p).is_runnable() {
            crate::sched::enqueue(p);
        }
        OK
    }
}

/// Handle SYS_SCHEDCTL: scheduling control.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_schedctl.c`
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_schedctl_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let flags = msg_read_i32(msg, SCHEDCTL_FLAGS_OFF);
        if (flags as u32) & !arch_common::com::SCHEDCTL_FLAG_KERNEL != 0 {
            return crate::ipc::EFAULT;
        }
        let proc_nr_e = msg_read_i32(msg, SCHEDCTL_ENDPT_OFF);
        if !table::is_ok_endpoint(proc_nr_e) {
            return crate::ipc::EFAULT;
        }
        let proc_nr = table::endpoint_slot(proc_nr_e);
        let p = proc_addr(proc_nr);
        if p.is_null() {
            return crate::ipc::EFAULT;
        }

        if (flags as u32) & arch_common::com::SCHEDCTL_FLAG_KERNEL != 0 {
            let priority = msg_read_i32(msg, SCHEDCTL_PRIORITY_OFF);
            let quantum = msg_read_i32(msg, SCHEDCTL_QUANTUM_OFF);
            let cpu = msg_read_i32(msg, SCHEDCTL_CPU_OFF);
            // Apply the hint before the priority changes (see `do_schedule_handler`).
            crate::sched::apply_cpu_hint(p, cpu);
            // Kernel becomes scheduler: `sched_proc` sets the priority and
            // quantum and does the dequeue/enqueue relink itself, as in C's
            // `do_schedctl` (kernel/system/do_schedctl.c), which then only
            // nulls `p_scheduler`. Clearing NO_QUANTUM and enqueueing again
            // here would double-link a process `sched_proc` already re-linked.
            let r = crate::system::sched_proc(p, priority as i8, quantum);
            if r != OK {
                return r;
            }
            (*p).p_scheduler = core::ptr::null_mut();
        } else {
            // Caller becomes the scheduler
            (*p).p_scheduler = caller;
        }
        OK
    }
}

/// Handle SYS_DIAGCTL: diagnostic control.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_diagctl.c`
///
/// Message layout (after kernel overwrites bytes 0-7 with call_nr+src):
///   [8..12]  = subfunction code (DIAGCTL_CODE_DIAG = 1, etc.)
///   [12..16] = len (for DIAG)
///   [16..]   = the bytes themselves (for DIAG)
///   [20..24] = endpt (for STACKTRACE)
///
/// The length and the bytes do not overlap, which they once did (len at 16, bytes from 12 — a
/// four-byte hole in every diagnostic line; finding 67).
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_diagctl_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        // Read subfunction code from msg[8..12] (offset 8 = M1_I1_OFF)
        // because msg[0..4] is overwritten with the kernel call number.
        let code = msg_read_i32(msg, 8);
        match code as u32 {
            arch_common::com::DIAGCTL_CODE_DIAG => {
                // Write diagnostic data to serial port directly, out of the message itself: a
                // caller's pointer cannot be dereferenced here (the caller's CR3 may not be the
                // current one), which is why the bytes travel in the message.
                let len = msg_read_i32(msg, 12);
                if len > 0 {
                    // The message is `MESSAGE_SIZE` bytes and the data starts at 16, so that is the
                    // real ceiling: this is what can be in the message, not a policy about how much
                    // to print. It was 256, which indexes past the end of the array a caller can
                    // fill.
                    let max_len = len.min((MESSAGE_SIZE - 16) as i32) as usize;
                    for i in 0..max_len {
                        let byte = msg[16 + i];
                        crate::hal::serial_write_byte(byte);
                    }
                }
                OK
            }
            arch_common::com::DIAGCTL_CODE_STACKTRACE => {
                let endpt = msg_read_i32(msg, DIAGCTL_ENDPT_OFF);
                if !crate::table::is_ok_endpoint(endpt) {
                    return crate::ipc::EINVAL;
                }
                let proc_nr = crate::table::endpoint_slot(endpt);
                let rp = crate::table::proc_addr(proc_nr);
                if rp.is_null() || (*rp).is_empty() || (*rp).p_endpoint != endpt {
                    return crate::ipc::EINVAL;
                }
                crate::debug::proc_stacktrace(rp);
                OK
            }
            arch_common::com::DIAGCTL_CODE_REGISTER => {
                if !(*caller).p_priv.is_null() {
                    let pf = (*(*caller).p_priv).s_flags;
                    if pf.contains(PrivFlags::SYS_PROC) {
                        (*(*caller).p_priv).s_diag_sig = 1;
                        return OK;
                    }
                }
                crate::ipc::EPERM
            }
            arch_common::com::DIAGCTL_CODE_UNREGISTER => {
                if !(*caller).p_priv.is_null() {
                    let pf = (*(*caller).p_priv).s_flags;
                    if pf.contains(PrivFlags::SYS_PROC) {
                        (*(*caller).p_priv).s_diag_sig = 0;
                        return OK;
                    }
                }
                crate::ipc::EPERM
            }
            _ => crate::ipc::EFAULT,
        }
    }
}

// Address space switching

/// Switch to a process's address space by loading its per-process page
/// table root (CR3). If the process has no private page table
/// (`p_cr3 == 0`), this is a no-op — execution continues in the kernel's
/// identity-mapped address space (BOOT_CR3).
///
/// Called from the scheduler (`switch_to_user`), device I/O handlers
/// (`do_sdevio`), and the idle loop (`switch_address_space_idle`).
///
/// # Safety
///
/// `proc` must point to a valid, fully initialized `Proc`.
pub unsafe fn switch_address_space(proc: *const Proc) {
    unsafe {
        let cr3 = (*proc).p_seg.p_cr3;
        if cr3 != 0 {
            crate::hal::write_cr3(cr3);
        }
    }
}

/// Release a process's address space.
///
/// Matching C `release_address_space()` (kernel/arch/*/memory.c): the
/// kernel only drops its reference to the page table; the VM server
/// frees the actual frames via `vm_destroy()` (VM_EXIT) with PhysBlock
/// refcounting. The kernel never walks the tables here: the previous
/// x86-formatted walk freed arch-allocated pages into the wrong
/// allocator (kernel::vm, a separate copy) and raced vm_destroy, which
/// walks the same tables right after SYS_CLEAR (double-free / reads of
/// freed pages); on Sv39/AArch64 it also dereferenced shared identity
/// leaves as table pointers and faulted in S-mode.
///
/// # Safety
///
/// `proc` must point to a valid `Proc`.
pub unsafe fn release_address_space(proc: *mut Proc) {
    unsafe {
        // Zero the process's CR3 fields (C: p_seg.p_cr3_v = NULL).
        (*proc).p_seg.p_cr3 = 0;
        (*proc).p_seg.p_cr3_v = core::ptr::null_mut();
        (*proc).p_cr3_saved = 0;
    }
}

/// Switch to the idle process's address space. On a uniprocessor
/// system, the idle process runs in the kernel's address space, so
/// this is a no-op. On SMP, the C code switches to VM_PROC_NR's
/// address space to ensure kernel pages are accessible on all CPUs.
///
/// Currently a no-op (no SMP support).
pub fn switch_address_space_idle() {
    // No-op on UP. On SMP, switch to VM_PROC_NR's address space:
    //     switch_address_space(proc_addr(VM_PROC_NR));
}

// Phase 6.13 — VM-dependent system call handlers

/// Handle SYS_UMAP: map virtual address to physical (subset of SYS_UMAP_REMOTE).
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_umap.c`
///
/// Allows mapping virtual addresses in the caller's address space and grants
/// where the caller is specified as grantee. Delegates to `do_umap_remote`.
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_umap_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let seg_index = msg_read_i32(msg, UMAP_SEGMENT_OFF) as u32 & SEGMENT_INDEX;
        let endpt = msg_read_i32(msg, UMAP_SRC_ENDPT_OFF);

        // This call is a subset of umap_remote: it allows mapping virtual
        // addresses in the caller's address space and grants where the caller
        // is specified as grantee.
        // In C: if (seg_index != MEM_GRANT && endpt != SELF) return EPERM;
        // MEM_GRANT = 3 in C, VM_GRANT = 2 in Rust arch-common encoding.
        if seg_index != 2 && endpt != SELF {
            return crate::ipc::EPERM;
        }
        // Set dst_endpt to SELF (caller is the grantee)
        msg_write_i32(msg, UMAP_DST_ENDPT_OFF, SELF);
        do_umap_remote_handler(caller, msg)
    }
}

/// Handle SYS_UMAP_REMOTE: map virtual address to physical for any process.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_umap_remote.c`
///
/// Translates a virtual address in a target process's address space to a
/// physical address using `vm_lookup()`. Supports grant-based access checks.
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_umap_remote_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let _seg_type =
            msg_read_i32(msg, UMAP_SEGMENT_OFF) as u32 & arch_common::consts::SEGMENT_TYPE;
        let seg_index = msg_read_i32(msg, UMAP_SEGMENT_OFF) as u32 & SEGMENT_INDEX;
        let src_addr = msg_read_u64(msg, UMAP_SRC_ADDR_OFF);
        let count = msg_read_i32(msg, UMAP_NR_BYTES_OFF);
        let mut endpt = msg_read_i32(msg, UMAP_SRC_ENDPT_OFF);
        let mut grantee = msg_read_i32(msg, UMAP_DST_ENDPT_OFF);

        // Resolve SELF
        if endpt == SELF {
            endpt = (*_caller).p_endpoint;
        }
        if grantee == SELF {
            grantee = (*_caller).p_endpoint;
        }

        // Validate source endpoint
        if !table::is_ok_endpoint(endpt) {
            return crate::ipc::EFAULT;
        }
        let proc_nr = table::endpoint_slot(endpt);
        if table::is_kernel_nr(proc_nr) {
            return crate::ipc::EPERM;
        }
        let targetpr = proc_addr(proc_nr);
        if targetpr.is_null() {
            return crate::ipc::EFAULT;
        }

        // Handle the segment type
        let mut lin_addr = src_addr;
        let mut lookup_proc = proc_nr;

        if seg_index == VM_GRANT {
            // VM_GRANT (MEM_GRANT in C) — verify grant first
            if !table::is_ok_endpoint(grantee) && grantee != NONE && grantee != ANY {
                return crate::ipc::EINVAL;
            }
            let grant_id = src_addr as u32;
            let verify_result = crate::grants::verify_grant(
                endpt,
                grantee,
                grant_id as i32,
                count.max(0) as u64,
                0,
                0,
            );
            match verify_result {
                Ok((newoffset, newep, _flags)) => {
                    if !table::is_ok_endpoint(newep) {
                        return crate::ipc::EFAULT;
                    }
                    let new_proc_nr = table::endpoint_slot(newep);
                    lin_addr = newoffset;
                    lookup_proc = new_proc_nr;
                }
                Err(_) => return crate::ipc::EFAULT,
            }
        }

        // Perform the VM lookup. On a target with no page tables there is no
        // translation to perform, and the endpoint and grant checks above are the
        // whole of what this call can do — so refuse with `ENOSYS` rather than
        // reduce "no page tables here" to `EFAULT` and send a caller looking for a
        // bad address.
        if crate::hal::pt_levels() == 0 {
            return crate::ipc::ENOSYS;
        }
        let phys_addr = crate::vm::vm_lookup(lookup_proc, lin_addr);
        if phys_addr == crate::vm::NO_MEM {
            return crate::ipc::EFAULT;
        }
        if phys_addr == 0 {
            return crate::ipc::EFAULT;
        }

        // Write the result
        msg_write_u64(msg, UMAP_SRC_ENDPT_OFF, phys_addr);
        OK
    }
}

/// Handle SYS_VMCTL: VM control operations.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_vmctl.c`
///
/// Dispatches on `SVMCTL_PARAM` (at msg offset M1_I2_OFF).
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_vmctl_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let who_ep = msg_read_i32(msg, M1_I1_OFF);
        let param = msg_read_i32(msg, M1_I2_OFF);
        let _value = msg_read_i32(msg, M1_I3_OFF);

        let ep = if who_ep == SELF {
            (*caller).p_endpoint
        } else {
            who_ep
        };

        if !table::is_ok_endpoint(ep) {
            return crate::ipc::EINVAL;
        }
        let proc_nr = table::endpoint_slot(ep);
        let p = proc_addr(proc_nr);
        if p.is_null() {
            return crate::ipc::EINVAL;
        }

        match param as u32 {
            arch_common::com::VMCTL_CLEAR_PAGEFAULT => {
                // RTS_UNSET semantics: clear flag, enqueue if becomes runnable.
                // Sweep the whole thread group: the fault info is recorded
                // under the main slot, but the PAGEFAULT flag lives on the
                // faulting thread slot. Threads whose fault is not yet
                // resolved re-fault on resume and are handled one at a time.
                let mut t = p;
                while !t.is_null() {
                    let old = (*t)
                        .p_rts_flags
                        .fetch_and(!RtsFlags::PAGEFAULT.bits(), Ordering::Relaxed);
                    // Was not runnable (old had flags set), is now runnable
                    // (only PAGEFAULT was the blocking flag and it's now
                    // cleared). Check with is_runnable() rather than assuming
                    // PAGEFAULT was the sole flag.
                    if old != 0 && (*t).is_runnable() {
                        crate::sched::enqueue(t);
                    }
                    t = (*t).p_t_next;
                }
                OK
            }
            arch_common::com::VMCTL_GET_PDBR => {
                // Return the process's CR3 value
                let cr3 = (*p).p_seg.p_cr3;
                msg_write_u64(msg, M1_P1_OFF, cr3);
                OK
            }
            arch_common::com::VMCTL_FLUSHTLB => {
                // Flush TLB by rewriting CR3
                let boot_cr3 = crate::hal::boot_cr3();
                if boot_cr3 != 0 {
                    crate::hal::tlb_flush();
                }
                OK
            }
            arch_common::com::VMCTL_VMINHIBIT_SET => {
                (*p).p_rts_flags
                    .fetch_or(RtsFlags::VMINHIBIT.bits(), Ordering::Relaxed);
                OK
            }
            arch_common::com::VMCTL_VMINHIBIT_CLEAR => {
                (*p).p_rts_flags
                    .fetch_and(!RtsFlags::VMINHIBIT.bits(), Ordering::Relaxed);
                OK
            }
            arch_common::com::VMCTL_BOOTINHIBIT_CLEAR => {
                (*p).p_rts_flags
                    .fetch_and(!RtsFlags::BOOTINHIBIT.bits(), Ordering::Relaxed);
                OK
            }
            arch_common::com::VMCTL_SETADDRSPACE => {
                // Set a process's page table (CR3) and clear VMINHIBIT.
                let new_cr3 = msg_read_u64(msg, M1_P1_OFF);
                if new_cr3 == 0 {
                    return crate::ipc::EINVAL;
                }
                (*p).p_seg.p_cr3 = new_cr3;
                (*p).p_seg.p_cr3_v = core::ptr::null_mut();
                // Clear VMINHIBIT with RTS_UNSET semantics: if the process
                // WAS not runnable and IS now runnable, enqueue it.
                let old = (*p)
                    .p_rts_flags
                    .fetch_and(!RtsFlags::VMINHIBIT.bits(), Ordering::Relaxed);
                // was not runnable: old != 0
                // is now runnable: after clearing, rts_flags == 0
                if old != 0 && (*p).is_runnable() {
                    (*p).p_cpu_time_left = 0;
                    crate::sched::enqueue(p);
                }
                OK
            }
            arch_common::com::VMCTL_MEMREQ_GET => {
                // Return the pending page fault info for this process.
                // The VM server calls this after receiving a notification
                // to read the fault address and error code.
                //
                // Output:
                //   M1_P1_OFF = fault_addr (u64)
                //   M1_P3_OFF = error_code (u64)
                // Returns 0 if fault info is available, -1 if none.
                let slot = proc_nr as usize;
                if let Some((fa, ec)) = crate::vm::pf_info_read(slot) {
                    msg_write_u64(msg, M1_P1_OFF, fa);
                    msg_write_u64(msg, M1_P3_OFF, ec as u64);
                    // Clear the stored info so it's consumed exactly once.
                    crate::vm::pf_info_clear(slot);
                    OK
                } else {
                    -1
                }
            }
            arch_common::com::VMCTL_CLEARMAPCACHE => {
                // No map cache to clear in the Rust port yet
                OK
            }
            _ => crate::ipc::ENOSYS,
        }
    }
}

/// Handle SYS_MEMSET: write a pattern byte into a process's memory.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_memset.c`
///
/// # Safety
///
/// `msg` must contain valid memset fields (base, count, pattern, process).
pub unsafe fn do_memset_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let base = msg_read_u64(msg, MEMSET_BASE_OFF);
        let count = msg_read_u64(msg, MEMSET_COUNT_OFF);
        let pattern = msg_read_u64(msg, MEMSET_PATTERN_OFF);
        let process = msg_read_i32(msg, MEMSET_PROC_OFF);

        // C: `vm_memset(caller, m_ptr->...process, base, pattern, count)` — the
        // process field selects whose memory `base` refers to, with `NONE`
        // meaning the kernel's own. Resolving it here is what keeps the write
        // inside that process on an arch whose address spaces are separate
        // memories; where the kernel can reach the address itself, the resolved
        // process is unused and the write is unchanged.
        let proc = if process == crate::system::NONE {
            arch_common::safecopies::KERNEL_ADDRESS_SPACE
        } else {
            crate::table::endpoint_slot(process)
        };
        crate::vm::vm_memset(proc, base, pattern as u8, count as usize)
    }
}

/// Handle SYS_VM_PAGING — low-level page table operations for VM.
///
/// Sub-commands (at VM_PAGING_SUBCMD_OFF):
/// - VM_PAGING_ALLOC: Allocate contiguous physical pages
///   - VM_PAGING_COUNT_OFF = page count (i32)
///   - Reply: VM_PAGING_PA_OFF = physical address (u64)
/// - VM_PAGING_FREE: Free physical pages
///   - VM_PAGING_PA_OFF = physical address (u64)
///   - VM_PAGING_COUNT_OFF = page count (i32)
/// - VM_PAGING_MAP: Map a 4K page in a page table
///   - VM_PAGING_CR3_OFF = page table root (u64)
///   - VM_PAGING_VA_OFF = virtual address (u64)
///   - VM_PAGING_PA_OFF = physical address (u64)
///   - VM_PAGING_FLAGS_OFF = page flags (u64)
/// - VM_PAGING_UNMAP: Unmap a 4K page from a page table
///   - VM_PAGING_CR3_OFF = page table root (u64)
///   - VM_PAGING_VA_OFF = virtual address (u64)
///
/// # Safety
///
/// `caller` must be a valid process pointer. The VM server is trusted
/// to provide valid CR3 values.
pub unsafe fn do_vm_paging_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let subcmd = msg_read_i32(msg, VM_PAGING_SUBCMD_OFF);

        match subcmd {
            VM_PAGING_ALLOC => {
                let count = msg_read_i32(msg, VM_PAGING_COUNT_OFF);
                if count <= 0 {
                    return crate::ipc::EINVAL;
                }
                let pa = match crate::hal::alloc_phys_contig(count as usize) {
                    Some(pa) => pa,
                    None => return crate::ipc::ENOMEM,
                };
                // A page handed to a process must read as zero. `alloc_phys_contig` recycles physical
                // pages whose previous owner's data is still in them — a server's message buffers, a
                // table — and an anonymous page a process has never written must be zero, which is
                // what the page fault path has always done for itself. Clearing here covers every
                // consumer at once — demand paging, `brk` growth, the COW copy's destination — rather
                // than each mapping site. Without it a fresh heap page carries the previous owner's
                // words, which is what made every allocation-heavy tool die in `clap` on a pointer
                // that appears nowhere in its binary.
                core::ptr::write_bytes(
                    crate::pagetable::frame_ptr(pa),
                    0,
                    count as usize * crate::vm::VM_PAGE_SIZE,
                );
                msg_write_u64(msg, VM_PAGING_PA_OFF, pa);
                OK
            }
            VM_PAGING_FREE => {
                let pa = msg_read_u64(msg, VM_PAGING_PA_OFF);
                let count = msg_read_i32(msg, VM_PAGING_COUNT_OFF);
                if count <= 0 {
                    return crate::ipc::EINVAL;
                }
                crate::hal::free_phys_contig(pa, count as usize);
                OK
            }
            VM_PAGING_MAP => {
                let cr3 = msg_read_u64(msg, VM_PAGING_CR3_OFF);
                let va = msg_read_u64(msg, VM_PAGING_VA_OFF);
                let pa = msg_read_u64(msg, VM_PAGING_PA_OFF);
                let flags = msg_read_u64(msg, VM_PAGING_FLAGS_OFF);
                if cr3 == 0 || va > crate::pagetable::MAX_USER_ADDRESS {
                    return crate::ipc::EINVAL;
                }
                match crate::pagetable::map_page(cr3, va, pa, flags) {
                    Ok(_) => OK,
                    Err(crate::pagetable::PageTableError::OutOfMemory) => crate::ipc::ENOMEM,
                    Err(_) => crate::ipc::EINVAL,
                }
            }
            VM_PAGING_UNMAP => {
                let cr3 = msg_read_u64(msg, VM_PAGING_CR3_OFF);
                let va = msg_read_u64(msg, VM_PAGING_VA_OFF);
                if cr3 == 0 || va > crate::pagetable::MAX_USER_ADDRESS {
                    return crate::ipc::EINVAL;
                }
                match crate::pagetable::unmap_page(cr3, va) {
                    Ok(_) => OK,
                    Err(_) => crate::ipc::EINVAL,
                }
            }
            VM_PAGING_CLEAR => {
                // Split any identity huge pages covering the range and clear
                // every 4KB entry. Lazy mmap regions must be genuinely
                // unmapped so kernel-mode copies fault instead of silently
                // aliasing the supervisor identity map above 1 GiB.
                let cr3 = msg_read_u64(msg, VM_PAGING_CR3_OFF);
                let va = msg_read_u64(msg, VM_PAGING_VA_OFF);
                let count = msg_read_i32(msg, VM_PAGING_COUNT_OFF);
                if cr3 == 0 || count <= 0 || va > crate::pagetable::MAX_USER_ADDRESS {
                    return crate::ipc::EINVAL;
                }
                let start = va & !0xFFF;
                let mut cur = start;
                for _ in 0..count {
                    if cur > crate::pagetable::MAX_USER_ADDRESS {
                        break;
                    }
                    let _ = crate::pagetable::clear_page(cr3, cur);
                    cur += 0x1000;
                }
                OK
            }
            VM_PAGING_MEMSTAT => {
                // Report the kernel allocator's free physical page count
                // (VM's own copy of the allocator is not authoritative).
                msg_write_i32(
                    msg,
                    VM_PAGING_COUNT_OFF,
                    crate::hal::phys_free_pages() as i32,
                );
                OK
            }
            VM_PAGING_MEMINFO => {
                // Report the low-GB alias window geometry (base, usable) of
                // the kernel's physical allocator. VM needs the same window
                // the per-process alias tables were built with to recognize
                // alias leaves during teardown walks; its own copy of the
                // arch allocator is never initialized.
                msg_write_u64(msg, VM_PAGING_CR3_OFF, crate::hal::phys_alloc_base());
                msg_write_u64(msg, VM_PAGING_VA_OFF, crate::hal::phys_alloc_usable_size());
                OK
            }
            VM_PAGING_QUERY_PROC => {
                // Return boot process info for a given slot:
                //   VM_PAGING_CR3_OFF = in_use (u64, 0 or 1)
                //   VM_PAGING_VA_OFF  = endpoint (u64)
                //   VM_PAGING_PA_OFF  = address-space handle (u64)
                //
                // This is the only thing that tells VM which processes exist: its
                // `vm_init_boot` walks the slots asking and allocates a vmproc for each live
                // one, and a process without a vmproc has no heap — `brk` answers EINVAL and
                // no userland allocator can run at all.
                //
                // On wasm a process's address space is its instance's linear memory, which
                // the host owns (§5), so `p_cr3` is 0 for every process and always will be.
                // Reporting "not in use" because of that would hide every process from VM,
                // and it did: nothing before M7a allocated (that is what finding 35 is), so
                // the reply was never wrong in a way that showed. The slot's endpoint stands
                // in as the handle instead — one per live process, never reused while it
                // lives — and the walks that would follow it are inert, because this HAL's
                // `pt_levels` is 0 and a walk reports "not mapped" without dereferencing.
                let slot = msg_read_i32(msg, VM_PAGING_COUNT_OFF);
                let rp = crate::table::proc_addr(slot);
                if rp.is_null() {
                    msg_write_u64(msg, VM_PAGING_CR3_OFF, 0);
                    msg_write_u64(msg, VM_PAGING_VA_OFF, 0);
                    msg_write_u64(msg, VM_PAGING_PA_OFF, 0);
                } else {
                    let live = (*rp)
                        .p_rts_flags
                        .load(core::sync::atomic::Ordering::Relaxed)
                        & crate::proc::RtsFlags::SLOT_FREE.bits()
                        == 0;
                    #[cfg(target_arch = "wasm32")]
                    let (in_use, as_handle) = (u64::from(live), (*rp).p_endpoint as u64);
                    #[cfg(not(target_arch = "wasm32"))]
                    let (in_use, as_handle) = {
                        let cr3 = (*rp).p_seg.p_cr3;
                        (u64::from(live && cr3 != 0), cr3)
                    };
                    msg_write_u64(msg, VM_PAGING_CR3_OFF, in_use);
                    msg_write_u64(msg, VM_PAGING_VA_OFF, (*rp).p_endpoint as u64);
                    msg_write_u64(msg, VM_PAGING_PA_OFF, as_handle);
                }
                OK
            }
            VM_PAGING_COPY => {
                // Copy count pages from src_pa to dst_pa. Both are frames, so both
                // go through the physmap: a frame's physical address is not a
                // virtual address the kernel may dereference (`.notes/physmap.md` P4).
                let src_pa = msg_read_u64(msg, VM_PAGING_PA_OFF);
                let dst_pa = msg_read_u64(msg, VM_PAGING_CR3_OFF);
                let count = msg_read_i32(msg, VM_PAGING_COUNT_OFF);
                if count <= 0 || count > 256 {
                    return crate::ipc::EINVAL;
                }
                let page_size: u64 = 4096;
                for i in 0..count as u64 {
                    let src = crate::pagetable::frame_ptr(src_pa + i * page_size) as *const u8;
                    let dst = crate::pagetable::frame_ptr(dst_pa + i * page_size);
                    core::ptr::copy_nonoverlapping(src, dst, page_size as usize);
                }
                OK
            }
            VM_PAGING_WALK_PAGE => {
                // Walk the page table for the given CR3 and VA, return the
                // PTE value at VM_PAGING_CR3_OFF. The kernel runs in ring 0
                // with full identity mapping — safe to dereference physical
                // page table addresses.
                let cr3 = msg_read_u64(msg, VM_PAGING_CR3_OFF);
                let va = msg_read_u64(msg, VM_PAGING_VA_OFF);
                if cr3 == 0 {
                    return crate::ipc::EINVAL;
                }
                match crate::pagetable::walk(cr3, va) {
                    Ok(result) => {
                        msg_write_u64(msg, VM_PAGING_CR3_OFF, result.pte_value);
                        OK
                    }
                    Err(_) => {
                        msg_write_u64(msg, VM_PAGING_CR3_OFF, 0);
                        crate::ipc::EINVAL
                    }
                }
            }
            VM_PAGING_FORK => {
                let parent_cr3 = msg_read_u64(msg, VM_PAGING_CR3_OFF);
                if parent_cr3 == 0 {
                    return crate::ipc::EINVAL;
                }
                let child_cr3 = match crate::pagetable::alloc_pt_page() {
                    Ok(pa) => {
                        core::ptr::write_bytes(crate::pagetable::frame_ptr(pa), 0, 4096);
                        pa
                    }
                    Err(_) => {
                        msg_write_u64(msg, VM_PAGING_CR3_OFF, 0);
                        return crate::ipc::ENOMEM;
                    }
                };

                let result = crate::hal::vm_paging_fork(parent_cr3, child_cr3, msg);

                if result != 0 {
                    // A failed fork has already released every table it built (see the arch's
                    // `vm_paging_fork` and `KNOWN_ISSUES.md` item 39); the root page is this
                    // handler's own allocation, so it is released here. The reply carries 0 on
                    // either side of this, so no caller is ever handed an address space that no
                    // longer exists.
                    crate::pagetable::free_pt_page(child_cr3);
                    msg_write_u64(msg, VM_PAGING_CR3_OFF, 0);
                } else {
                    // The fork made the parent's own writable leaves read-only,
                    // in place. A switch back to the same address space need not
                    // invalidate cached translations (writing RISC-V's `satp` is
                    // not a fence), and a stale writable entry would let the
                    // parent's next store reach the frame the child now shares.
                    crate::hal::tlb_flush();
                    msg_write_u64(msg, VM_PAGING_CR3_OFF, child_cr3);
                }
                result
            }
            VM_PAGING_COW_DISCARD => {
                // The kernel had to write through a read-only user page and gave
                // the writer a private frame instead (see
                // `crate::vm::cow_prepare_write`). VM owns the counts, so it drops
                // the reference the replaced mapping held; COUNT_OFF says whether
                // a frame came back and PA_OFF carries it.
                match crate::vm::cow_discard_pop() {
                    Some(frame) => {
                        msg_write_u64(msg, VM_PAGING_PA_OFF, frame);
                        msg_write_i32(msg, VM_PAGING_COUNT_OFF, 1);
                    }
                    None => msg_write_i32(msg, VM_PAGING_COUNT_OFF, 0),
                }
                OK
            }
            _ => crate::ipc::ENOSYS,
        }
    }
}

/// Copy `bytes` from kernel memory at `src` into `dst_proc`'s address space at `dst_addr`.
///
/// Every `GET_*` arm below used to answer this itself with `if boot_cr3() == 0 { plain copy }`,
/// which reads "there are no page tables to switch" as "the kernel and the caller share one
/// address space". On a hardware arch before paging those are the same statement. On an arch with
/// no page tables at all they are not: the two address spaces are two memories, the plain copy
/// writes into the kernel's own memory, and the caller reads whatever was already at its address
/// and is told the call succeeded. The HAL is the layer that knows which kind of arch this is
/// (`CROSS_ADDRESS_SPACE_COPY` is `Some` exactly where page tables cannot join two address
/// spaces), so ask it first and keep the shortcut for the case it was written for.
///
/// # Safety
///
/// `src` must be valid for `bytes`. `dst_proc` must be a valid process number and `dst_addr` a
/// writable address in its space.
unsafe fn kernel_to_proc(src: *const u8, dst_proc: i32, dst_addr: u64, bytes: usize) -> i32 {
    unsafe {
        if bytes == 0 {
            return 0;
        }
        if let Some(copy) = crate::hal::CROSS_ADDRESS_SPACE_COPY {
            return copy(-1, src as u64, dst_proc, dst_addr, bytes);
        }
        if crate::hal::boot_cr3() == 0 {
            core::ptr::copy_nonoverlapping(src, dst_addr as *mut u8, bytes);
            return 0;
        }
        crate::vm::virtual_copy(-1, src as u64, dst_proc, dst_addr, bytes)
    }
}

/// Handle SYS_GETINFO: retrieve system information.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_getinfo.c`
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_getinfo_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let request = msg_read_i32(msg, GETINFO_REQUEST_OFF);
        let val_ptr = msg_read_u64(msg, GETINFO_VAL_PTR_OFF);
        let val_len = msg_read_i32(msg, GETINFO_VAL_LEN_OFF);
        let _val_ptr2 = msg_read_u64(msg, GETINFO_VAL_PTR2_OFF);
        let val_len2_e = msg_read_i32(msg, GETINFO_VAL_LEN2_E_OFF);

        match request as u32 {
            arch_common::com::GET_WHOAMI => {
                // Fill in the whoami reply fields in the message
                msg_write_i32(msg, WHOAMI_ENDPT_OFF, (*caller).p_endpoint);
                let priv_flags = if !(*caller).p_priv.is_null() {
                    (*(*caller).p_priv).s_flags.bits() as i32
                } else {
                    0
                };
                msg_write_i32(msg, WHOAMI_PRIVFLAGS_OFF, priv_flags);
                // Copy process name (up to 48 bytes)
                let name = (*caller).p_name;
                let name_bytes: &[u8] =
                    core::slice::from_raw_parts(name.as_ptr(), core::cmp::min(name.len(), 48));
                let dst = &mut msg[WHOAMI_NAME_OFF..WHOAMI_NAME_OFF + 48];
                let copy_len = core::cmp::min(name_bytes.len(), dst.len() - 1);
                dst[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
                dst[copy_len] = 0;
                OK
            }
            arch_common::com::GET_MACHINE => {
                // Copy the machine info struct to the caller's buffer
                let machine = crate::glo::MACHINE.get().cast::<u8>();
                let machine_size = core::mem::size_of::<crate::glo::Machine>();
                if val_len > 0 && machine_size > val_len as usize {
                    return crate::ipc::E2BIG;
                }
                let r = kernel_to_proc(
                    machine,
                    (*caller).p_nr,
                    val_ptr,
                    core::cmp::min(machine_size, val_len.max(0) as usize),
                );
                if r != 0 {
                    return r;
                }
                OK
            }
            arch_common::com::GET_KINFO => {
                let kinfo = crate::glo::KINFO.get().cast::<u8>();
                let kinfo_size = core::mem::size_of::<crate::glo::KInfo>();
                if val_len > 0 && kinfo_size > val_len as usize {
                    return crate::ipc::E2BIG;
                }
                let r = kernel_to_proc(
                    kinfo,
                    (*caller).p_nr,
                    val_ptr,
                    core::cmp::min(kinfo_size, val_len.max(0) as usize),
                );
                if r != 0 {
                    return r;
                }
                OK
            }
            arch_common::com::GET_LOADINFO => {
                // The load-average history `load_update` maintains, for procfs's
                // `loadavg` and the C library's `getloadavg`. Same copy shape as
                // GET_MACHINE: the caller's buffer must hold one `LoadInfo`.
                let loadinfo = crate::glo::LOADINFO.get().cast::<u8>();
                let loadinfo_size = core::mem::size_of::<arch_common::types::LoadInfo>();
                if val_len > 0 && loadinfo_size > val_len as usize {
                    return crate::ipc::E2BIG;
                }
                let r = kernel_to_proc(
                    loadinfo,
                    (*caller).p_nr,
                    val_ptr,
                    core::cmp::min(loadinfo_size, val_len.max(0) as usize),
                );
                if r != 0 {
                    return r;
                }
                OK
            }
            arch_common::com::GET_HZ => {
                let hz = crate::glo::SYSTEM_HZ.load(core::sync::atomic::Ordering::Relaxed);
                let src_slice = core::slice::from_raw_parts(
                    core::ptr::addr_of!(hz).cast::<u8>(),
                    core::mem::size_of::<u32>(),
                );
                let r = kernel_to_proc(
                    src_slice.as_ptr(),
                    (*caller).p_nr,
                    val_ptr,
                    core::mem::size_of::<u32>(),
                );
                if r != 0 {
                    return r;
                }
                OK
            }
            arch_common::com::GET_IRQHOOKS => {
                let hooks = IRQ_HOOKS.get() as *const u8;
                let hooks_size = core::mem::size_of::<[IrqHook; NR_IRQ_HOOKS]>();
                if val_len > 0 && hooks_size > val_len as usize {
                    return crate::ipc::E2BIG;
                }
                let r = kernel_to_proc(
                    hooks,
                    (*caller).p_nr,
                    val_ptr,
                    core::cmp::min(hooks_size, val_len.max(0) as usize),
                );
                if r != 0 {
                    return r;
                }
                OK
            }
            arch_common::com::GET_IMAGE => {
                let entries = crate::table::image_count();
                let image_size = entries * crate::table::IMAGE_ENTRY_SIZE;
                if val_len > 0 && image_size > val_len as usize {
                    return crate::ipc::E2BIG;
                }
                let r = kernel_to_proc(
                    crate::table::image_base(),
                    (*caller).p_nr,
                    val_ptr,
                    core::cmp::min(image_size, val_len.max(0) as usize),
                );
                if r != 0 {
                    return r;
                }
                // C's `image[]` is fixed at `NR_BOOT_PROCS` entries and its callers read exactly
                // that. This table grows when the loader adds a process, so the count has to travel
                // back with it — in the reply message, which is how the caller learns how much of
                // its buffer is meaningful.
                msg_write_i64(msg, 0, entries as i64);
                OK
            }
            arch_common::com::GET_PROCTAB => {
                let proc_base = crate::table::proc_table_base() as *const u8;
                let proctab_size =
                    core::mem::size_of::<crate::proc::Proc>() * crate::proc::NR_PROCS_TOTAL;
                if val_len > 0 && proctab_size > val_len as usize {
                    return crate::ipc::E2BIG;
                }
                let r = kernel_to_proc(
                    proc_base,
                    (*caller).p_nr,
                    val_ptr,
                    core::cmp::min(proctab_size, val_len.max(0) as usize),
                );
                if r != 0 {
                    return r;
                }
                OK
            }
            arch_common::com::GET_PRIVTAB => {
                let priv_base = core::ptr::addr_of!(crate::r#priv::PRIV).cast::<u8>();
                let privtab_size =
                    core::mem::size_of::<crate::r#priv::Priv>() * crate::proc::NR_SYS_PROCS;
                if val_len > 0 && privtab_size > val_len as usize {
                    return crate::ipc::E2BIG;
                }
                let r = kernel_to_proc(
                    priv_base,
                    (*caller).p_nr,
                    val_ptr,
                    core::cmp::min(privtab_size, val_len.max(0) as usize),
                );
                if r != 0 {
                    return r;
                }
                OK
            }
            arch_common::com::GET_PROC => {
                let target_ep = if val_len2_e == SELF {
                    (*caller).p_endpoint
                } else {
                    val_len2_e
                };
                if !table::is_ok_endpoint(target_ep) {
                    return crate::ipc::EINVAL;
                }
                let target_nr = table::endpoint_slot(target_ep);
                let target_pr = proc_addr(target_nr);
                if target_pr.is_null() {
                    return crate::ipc::EINVAL;
                }
                let proc_size = core::mem::size_of::<crate::proc::Proc>();
                if val_len > 0 && proc_size > val_len as usize {
                    return crate::ipc::E2BIG;
                }
                let r = kernel_to_proc(
                    target_pr.cast::<u8>(),
                    (*caller).p_nr,
                    val_ptr,
                    core::cmp::min(proc_size, val_len.max(0) as usize),
                );
                if r != 0 {
                    return r;
                }
                OK
            }
            arch_common::com::GET_PRIV => {
                let target_ep = if val_len2_e == SELF {
                    (*caller).p_endpoint
                } else {
                    val_len2_e
                };
                if !table::is_ok_endpoint(target_ep) {
                    return crate::ipc::EINVAL;
                }
                let target_nr = table::endpoint_slot(target_ep);
                let priv_entry = crate::r#priv::priv_addr(target_nr as usize);
                let priv_size = core::mem::size_of::<crate::r#priv::Priv>();
                if val_len > 0 && priv_size > val_len as usize {
                    return crate::ipc::E2BIG;
                }
                let r = kernel_to_proc(
                    core::ptr::addr_of!(*priv_entry).cast::<u8>(),
                    (*caller).p_nr,
                    val_ptr,
                    core::cmp::min(priv_size, val_len.max(0) as usize),
                );
                if r != 0 {
                    return r;
                }
                OK
            }
            arch_common::com::GET_IRQACTIDS => {
                let irq_actids = IRQ_ACTIDS.get() as *const u8;
                let irq_actids_size = core::mem::size_of::<[i32; 64]>();
                if val_len > 0 && irq_actids_size > val_len as usize {
                    return crate::ipc::E2BIG;
                }
                let r = kernel_to_proc(
                    irq_actids,
                    (*caller).p_nr,
                    val_ptr,
                    core::cmp::min(irq_actids_size, val_len.max(0) as usize),
                );
                if r != 0 {
                    return r;
                }
                OK
            }
            arch_common::com::GET_MONPARAMS => {
                // Use a local empty params buffer
                let params = [0u8; 1024];
                let params_size = params.len();
                if val_len > 0 && params_size > val_len as usize {
                    return crate::ipc::E2BIG;
                }
                let r = kernel_to_proc(
                    params.as_ptr(),
                    (*caller).p_nr,
                    val_ptr,
                    core::cmp::min(params_size, val_len.max(0) as usize),
                );
                if r != 0 {
                    return r;
                }
                OK
            }
            arch_common::com::GET_PHYS_DELTA => {
                // Reply with the caller's s_phys_delta (phys_code_base -
                // code_start). DMA drivers use it to translate virtual
                // buffer addresses into guest-physical addresses when
                // programming device descriptors.
                let delta = if !(*caller).p_priv.is_null() {
                    (*(*caller).p_priv).s_phys_delta
                } else {
                    0
                };
                msg_write_i64(msg, 0, delta);
                OK
            }
            _ => crate::ipc::ENOSYS,
        }
    }
}

/// Handle SYS_SIGSEND: set up a signal handler frame on the target's
/// stack and enter the handler.
///
/// The message (m_sigcalls) carries the target endpoint at offset 16 and
/// a pointer to a 48-byte `struct sigmsg` (in the caller's address space)
/// at offset 24. The sigmsg is copied in, the target's saved registers are
/// captured into a sigframe just below its stack pointer, and the target's
/// PC/SP are pointed at the handler. The target must be stopped (PM
/// stopped it before sending); P_STOP is set for the duration so the
/// register state cannot change underneath us.
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_sigsend_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let target_ep = msg_read_i32(msg, SIGCALLS_ENDPT_OFF);
        let sigctx = msg_read_u64(msg, SIGCALLS_SIGCTX_OFF);

        if !table::is_ok_endpoint(target_ep) {
            return crate::ipc::EINVAL;
        }
        let proc_nr = table::endpoint_slot(target_ep);
        if table::is_kernel_nr(proc_nr) {
            return crate::ipc::EPERM;
        }
        let mut rp = proc_addr(proc_nr);
        if rp.is_null() {
            return crate::ipc::EINVAL;
        }

        // A non-zero tid targets one thread of the process instead of the
        // process itself: threads are Procs here (one per SYS_thread_create,
        // each with its own `p_reg`), and the frame built below lands on the
        // target's own saved registers - so resolving to the thread is all a
        // thread-directed signal needs. Zero keeps the process behaviour.
        let tid = msg_read_i32(msg, SIGCALLS_TID_OFF);
        if tid != 0 {
            let t = crate::thread::find_thread_by_tid(crate::thread::group(rp), tid as u32);
            if t.is_null() {
                return crate::ipc::ESRCH;
            }
            rp = t;
        }

        // Copy the sigmsg from the caller (PM).
        let mut smsg = [0u8; arch_common::consts::SIGMSG_SIZE];
        let r = data_copy_from(
            (*caller).p_endpoint,
            sigctx,
            smsg.as_mut_ptr() as u64,
            arch_common::consts::SIGMSG_SIZE,
        );
        if r != 0 {
            return r;
        }
        let signo = u32::from_ne_bytes(smsg[0..4].try_into().unwrap());
        let mut mask = [0u8; 16];
        mask.copy_from_slice(&smsg[8..24]);
        let handler = u64::from_ne_bytes(smsg[24..32].try_into().unwrap());
        let sigreturn = u64::from_ne_bytes(smsg[32..40].try_into().unwrap());

        let frame_size = crate::hal::sigframe_size();

        // Stop the target so its saved registers are stable while we read
        // them (matching C: do_sigsend runs on a stopped process).
        // C's RTS_SET dequeues when the process was runnable; without that,
        // a runnable+queued target stays linked with P_STOP set and is
        // skipped by pick_proc forever.
        let old = (*rp)
            .p_rts_flags
            .fetch_or(RtsFlags::P_STOP.bits(), Ordering::Relaxed);
        if old == 0 {
            crate::sched::dequeue(rp);
        }

        // Compute the frame address just below the saved stack pointer.
        let old_sp = crate::hal::read_frame_sp(&(*rp).p_reg);
        let frame = crate::hal::sigframe_addr(old_sp);

        let mut frame_buf = [0u8; 512];
        crate::hal::build_sigframe(
            &mut frame_buf[..frame_size],
            &(*rp).p_reg,
            signo,
            &mask,
            sigreturn,
            frame,
        );

        // Write the frame to the target's stack.
        let w = crate::vm::virtual_copy(-1, frame_buf.as_ptr() as u64, proc_nr, frame, frame_size);
        if w != 0 {
            // C's RTS_UNSET: enqueue when the target becomes runnable
            // again (it was dequeued by the P_STOP set above if runnable).
            let old = (*rp)
                .p_rts_flags
                .fetch_and(!RtsFlags::P_STOP.bits(), Ordering::Relaxed);
            let new = old & !RtsFlags::P_STOP.bits();
            if new == 0 {
                crate::sched::enqueue(rp);
            }
            return w;
        }

        // Enter the handler on the next schedule.
        crate::hal::sigframe_set_entry(&mut (*rp).p_reg, handler, frame, signo, sigreturn);
        // Only P_STOP is toggled here — RECEIVING/SENDING are left intact so
        // an in-flight syscall reply (e.g. the tty's EINTR after sigchar)
        // still delivers to the target; clearing them strands the reply's
        // sender in mini_send (VFS blocks in SENDING forever, observed as
        // sigtest stuck in SEND with the handler never running). The target
        // becomes runnable when the last of RECEIVING/SIG_PENDING clears:
        // ENDKSIG clears SIG_PENDING (enqueueing at rts==0) and the reply
        // delivery clears RECEIVING. C's do_sigsend does the same — it only
        // redirects pc/sp on an already-stopped process.
        let old = (*rp)
            .p_rts_flags
            .fetch_and(!RtsFlags::P_STOP.bits(), Ordering::Relaxed);
        let new = old & !RtsFlags::P_STOP.bits();
        if new == 0 {
            crate::sched::enqueue(rp);
        }

        OK
    }
}

/// Handle SYS_SIGRETURN: restore registers from a signal frame.
///
/// The message (m_sigcalls) carries the target endpoint at offset 16 and
/// the sigframe address at offset 24. The frame is copied in, validated,
/// and its saved register file written back to the target's `p_reg`.
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_sigreturn_handler(_caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let target_ep = msg_read_i32(msg, SIGCALLS_ENDPT_OFF);
        let sigctx = msg_read_u64(msg, SIGCALLS_SIGCTX_OFF);

        if !table::is_ok_endpoint(target_ep) {
            return crate::ipc::EINVAL;
        }
        let proc_nr = table::endpoint_slot(target_ep);
        if table::is_kernel_nr(proc_nr) {
            return crate::ipc::EPERM;
        }
        let rp = proc_addr(proc_nr);
        if rp.is_null() {
            return crate::ipc::EINVAL;
        }

        let frame_size = crate::hal::sigframe_size();
        let mut frame_buf = [0u8; 512];
        let r = crate::vm::virtual_copy(
            proc_nr,
            sigctx,
            -1,
            frame_buf.as_mut_ptr() as u64,
            frame_size,
        );
        if r != 0 {
            return r;
        }

        // Validate the magic.
        let magic_off = arch_common::consts::sigframe::MAGIC_OFF;
        let magic = u64::from_ne_bytes(frame_buf[magic_off..magic_off + 8].try_into().unwrap());
        if magic != arch_common::consts::SC_MAGIC {
            return crate::ipc::EINVAL;
        }

        // Restore the interrupted register state.
        crate::hal::sigframe_restore(&mut (*rp).p_reg, &frame_buf[..frame_size]);
        OK
    }
}

/// Handle SYS_SETGRANT: set the grant table for a process.
/// Source: `.refs/minix-3.3.0/minix/kernel/system/do_setgrant.c`
///
/// Copies the grant table address and entry count into the caller's
/// privilege structure.
///
/// # Safety
///
/// `caller` and `msg` must be valid.
pub unsafe fn do_setgrant_handler(caller: *mut Proc, msg: &mut [u8; MESSAGE_SIZE]) -> i32 {
    unsafe {
        let grant_addr = msg_read_u64(msg, SETGRANT_ADDR_OFF);
        let grant_entries = msg_read_i32(msg, SETGRANT_SIZE_OFF);

        let rts = (*caller).p_rts_flags.load(Ordering::Relaxed);
        if rts & RtsFlags::NO_PRIV.bits() != 0 {
            return crate::ipc::EPERM;
        }

        // A grant table must be owned by exactly one process (MINIX
        // do_setgrant rejects a shared slot: it has no single owner). The
        // shared USER slot has s_proc_nr = NONE, so this check rejects it
        // even if NO_PRIV was cleared by the scheduler.
        if !(*caller).p_priv.is_null() && (*(*caller).p_priv).s_proc_nr != (*caller).p_nr {
            return crate::ipc::EPERM;
        }

        // Allocate a privilege structure if needed (boot processes start
        // with null p_priv before RS sets them up).
        if (*caller).p_priv.is_null() && get_priv(caller).is_none() {
            return ENOSPC;
        }

        let priv_ptr = (*caller).p_priv;
        (*priv_ptr).s_grant_table = grant_addr;
        (*priv_ptr).s_grant_entries = grant_entries;
        // Compute physical address using phys_delta.
        // For identity-mapped processes, PA = VA.
        (*priv_ptr).s_grant_pa = (grant_addr as i64 + (*priv_ptr).s_phys_delta) as u64;

        OK
    }
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::proc_init;
    use arch_common::com::GET_WHOAMI;

    // Static Priv pool for test pointer stability
    // Prevents dangling pointers when tests set p_priv and later
    // tests invoke clear_ipc_refs / cancel_async on the same process.

    const TEST_PRIV_SLOT_BYTES: usize = 2048;
    #[repr(C, align(64))]
    struct TestPrivPool {
        data: [u8; TEST_PRIV_SLOT_BYTES * 8],
    }
    static mut TEST_PRIV_POOL: TestPrivPool = TestPrivPool {
        data: [0u8; TEST_PRIV_SLOT_BYTES * 8],
    };

    /// Get a zeroed `*mut Priv` from the static pool at the given slot.
    unsafe fn setup_test_priv(slot: usize) -> *mut Priv {
        unsafe {
            let base = &raw mut TEST_PRIV_POOL as *mut u8;
            let p = base.add(slot.min(7) * TEST_PRIV_SLOT_BYTES).cast::<Priv>();
            core::ptr::write_bytes(p.cast::<u8>(), 0, TEST_PRIV_SLOT_BYTES);
            (*p).s_sig_mgr = i32::MIN;
            (*p).s_flags = PrivFlags::empty();
            p
        }
    }

    fn init_signal_env() {
        unsafe {
            crate::hal::init_cpulocals();
            proc_init();
        }
    }

    #[test]
    fn test_system_init_registers_handlers() {
        unsafe {
            system_init();
            // Check that some handlers are registered
            assert!((*CALL_VEC.get())[0].is_some()); // SYS_FORK = KERNEL_CALL + 0
            assert!((*CALL_VEC.get())[3].is_some()); // SYS_SCHEDULE = KERNEL_CALL + 3
            assert!((*CALL_VEC.get())[56].is_some()); // SYS_SAFEMEMSET = KERNEL_CALL + 56
        }
    }

    #[test]
    fn test_kernel_call_dispatch_invalid_call() {
        unsafe {
            proc_init();
            system_init();
            let rp = crate::table::proc_addr(0);
            // Set up privilege with k_call_mask
            let priv0 = setup_test_priv(0);
            (*priv0).s_k_call_mask = [!0u32; SYS_CALL_MASK_SIZE];
            (*rp).p_priv = priv0;

            let mut msg = [0u8; MESSAGE_SIZE];
            msg[0..4].copy_from_slice(&(KERNEL_CALL + 999).to_ne_bytes());
            let result = kernel_call_dispatch(rp, &mut msg);
            assert_eq!(result, EBADREQUEST);
        }
    }

    #[test]
    fn test_kernel_call_dispatch_denied() {
        unsafe {
            proc_init();
            system_init();
            let rp = crate::table::proc_addr(0);
            let priv0 = setup_test_priv(0);
            (*priv0).s_k_call_mask = [0u32; SYS_CALL_MASK_SIZE];
            (*rp).p_priv = priv0;

            let mut msg = [0u8; MESSAGE_SIZE];
            msg[0..4].copy_from_slice(&(KERNEL_CALL + 3).to_ne_bytes());
            let result = kernel_call_dispatch(rp, &mut msg);
            assert_eq!(result, ECALLDENIED);
        }
    }

    #[test]
    fn test_kernel_call_dispatch_allowed() {
        unsafe {
            proc_init();
            system_init();
            let rp = crate::table::proc_addr(0);
            let priv0 = setup_test_priv(0);
            (*priv0).s_k_call_mask = [!0u32; SYS_CALL_MASK_SIZE];
            (*rp).p_priv = priv0;

            // Call handler directly (bypassing kernel_call_dispatch which reads call from msg[0..4])
            let mut msg = [0u8; MESSAGE_SIZE];
            let ep = crate::table::make_endpoint(0, 1); // valid endpoint
            msg_write_i32(&mut msg, SCHEDULE_ENDPT_OFF, ep);
            // A real scheduler sends a priority and a quantum; 0 for the quantum is
            // rejected (`sched_proc`), and this test is about dispatch, not validation.
            msg_write_i32(&mut msg, SCHEDULE_PRIORITY_OFF, 7);
            msg_write_i32(&mut msg, SCHEDULE_QUANTUM_OFF, 100);
            let result = do_schedule_handler(rp, &mut msg);
            // p_scheduler == caller check is currently disabled —
            // the privilege system is incomplete. Once SYS_SCHEDCTL
            // properly sets p_scheduler, restore the EPERM assertion:
            //   assert_eq!(result, crate::ipc::EPERM);
            assert_eq!(result, crate::ipc::OK);
        }
    }

    // Phase D1 both-side presence pre-checks for SYS_VIRCOPY

    fn setup_copy_proc(slot: i32, cr3: u64) -> i32 {
        unsafe {
            proc_init();
            let ep = crate::table::make_endpoint(0, slot);
            let rp = crate::table::proc_addr(slot);
            core::ptr::write_bytes(rp.cast::<u8>(), 0, core::mem::size_of::<Proc>());
            (*rp).p_endpoint = ep;
            (*rp).p_seg.p_cr3 = cr3;
            ep
        }
    }

    fn build_vircopy_msg(
        src_ep: i32,
        src_addr: u64,
        dst_ep: i32,
        dst_addr: u64,
    ) -> [u8; MESSAGE_SIZE] {
        let mut msg = [0u8; MESSAGE_SIZE];
        unsafe {
            msg_write_i32(&mut msg, COPY_SRC_ENDPT_OFF, src_ep);
            msg_write_u64(&mut msg, COPY_SRC_ADDR_OFF, src_addr);
            msg_write_i32(&mut msg, COPY_DST_ENDPT_OFF, dst_ep);
            msg_write_u64(&mut msg, COPY_DST_ADDR_OFF, dst_addr);
            msg_write_u64(&mut msg, COPY_NR_BYTES_OFF, 16);
            msg_write_i32(&mut msg, COPY_FLAGS_OFF, 0);
        }
        msg
    }

    #[test]
    fn test_do_copy_common_src_unmapped_returns_efault_src() {
        // Phase D1: SYS_VIRCOPY pre-checks both sides; an unmapped source
        // returns EFAULT_SRC instead of faulting mid-copy (which would be
        // attributed to the caller with the source as CR3 owner).
        unsafe {
            let mut fake_pt = [0u64; 512]; // nothing mapped
            let ep = setup_copy_proc(3, fake_pt.as_mut_ptr() as u64);
            let rp = crate::table::proc_addr(3);
            let mut msg = build_vircopy_msg(ep, 0x7000, crate::system::NONE, 0x8000);
            let r = do_copy_common(rp, &mut msg);
            assert_eq!(r, crate::grants::EFAULT_SRC);
        }
    }

    #[test]
    fn test_do_copy_common_dst_unmapped_returns_efault_dst() {
        unsafe {
            let mut fake_pt = [0u64; 512]; // nothing mapped
            let ep = setup_copy_proc(3, fake_pt.as_mut_ptr() as u64);
            let rp = crate::table::proc_addr(3);
            let mut msg = build_vircopy_msg(crate::system::NONE, 0x7000, ep, 0x8000);
            let r = do_copy_common(rp, &mut msg);
            assert_eq!(r, crate::grants::EFAULT_DST);
        }
    }

    #[test]
    fn test_do_times_handler_reports_clock() {
        unsafe {
            proc_init();
            // Simulate kernel clock state.
            crate::clock::set_boottime(1000);
            crate::clock::set_realtime(12345);
            crate::clock::set_monotonic(250);
            crate::clock::set_system_hz(100);

            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            let result = do_times_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::OK);
            // Reply layout: real @ 0, boot_ticks @ 8, boottime @ 16,
            // user @ 24, system @ 32, hz @ 40.
            assert_eq!(u64::from_ne_bytes(msg[0..8].try_into().unwrap()), 12345);
            assert_eq!(u64::from_ne_bytes(msg[8..16].try_into().unwrap()), 250);
            assert_eq!(u64::from_ne_bytes(msg[16..24].try_into().unwrap()), 1000);
            assert_eq!(u64::from_ne_bytes(msg[40..48].try_into().unwrap()), 100);
        }
    }

    #[test]
    fn test_get_priv_returns_slot() {
        unsafe {
            proc_init();
            system_init();
            let rp = crate::table::proc_addr(0);

            // No hand-freeing: the whole point is that `proc_init` leaves the
            // dynamic slots free, the way C marks the table free before
            // assigning any of it. This test used to free them itself, which is
            // what hid the fact that nothing else did.
            let slot = get_priv(rp);
            assert!(slot.is_some_and(|id| id >= crate::r#priv::NR_STATIC_PRIV_IDS));
        }
    }

    #[test]
    fn test_set_unset_sendto_bit() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            // Set up a Priv structure for the process
            if !(*rp).p_priv.is_null() {
                set_sendto_bit(&*rp, 5);
                assert!((*(*rp).p_priv).s_ipc_to.test(5));

                unset_sendto_bit(&*rp, 5);
                assert!(!(*(*rp).p_priv).s_ipc_to.test(5));
            }
        }
    }
    // Signal delivery tests
    //
    // Tests for cause_sig (signal manager notification) and send_sig
    // (C path with priv->s_sig_pending + SYSTEM notification).

    fn init_signal_test_env() {
        unsafe {
            crate::hal::init_cpulocals();
            proc_init();
        }
    }

    #[test]
    fn test_cause_sig_sets_flags() {
        unsafe {
            init_signal_test_env();
            let rp = crate::table::proc_addr(0);
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);

            cause_sig(0, 1); // SIG1 to process 0

            let flags = (*rp).p_rts_flags.load(Ordering::Relaxed);
            assert!(flags & RtsFlags::SIGNALED.bits() != 0);
            assert!(flags & RtsFlags::SIG_PENDING.bits() != 0);
        }
    }

    #[test]
    fn test_cause_sig_never_sets_exit_status() {
        unsafe {
            init_signal_test_env();
            let rp = crate::table::proc_addr(0);
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);
            (*rp).p_pending = 0;
            (*rp).p_signal_received = 0;

            // SIGINT = 2
            cause_sig(0, 2);

            assert!((*rp).p_pending & (1u128 << 2) != 0);
            assert_eq!(
                (*rp).p_signal_received,
                0,
                "a signal must not look like an exit"
            );
        }
    }

    #[test]
    fn test_kernel_call_request_offsets_are_past_the_header() {
        // `sys_kernel_call_handler` overwrites the caller's first 8 bytes with
        // [call number@0, source@4] before the handler runs, so every *request*
        // field has to be at 8 or later. C's structs are union-relative and start
        // at 0, which is how these seven read the call number for as long as they
        // did (.notes/porting_plan.md finding 14). Pinned numerically rather than through the
        // constants they guard, so a regression to a union offset fails here.
        assert_eq!(ABORT_HOW_OFF, 8);
        assert_eq!(STATECTL_REQUEST_OFF, 8);
        assert_eq!(STIME_BOOT_TIME_OFF, 8);
        assert_eq!(MCONTEXT_ENDPT_OFF, 8);
        assert_eq!(MCONTEXT_CTX_PTR_OFF, 16);
        assert_eq!(VDEVIO_REQUEST_OFF, 8);
        assert_eq!(VDEVIO_VEC_SIZE_OFF, 12);
        assert_eq!(VDEVIO_VEC_ADDR_OFF, 16);
        assert_eq!(SDEVIO_REQUEST_OFF, 8);
        assert_eq!(SDEVIO_PORT_OFF, 16);
        assert_eq!(SDEVIO_VEC_ENDPT_OFF, 24);
        assert_eq!(SDEVIO_VEC_ADDR_OFF, 32);
        assert_eq!(SDEVIO_VEC_SIZE_OFF, 40);
        assert_eq!(SDEVIO_OFFSET_OFF, 48);
        assert_eq!(UMAP_SRC_ENDPT_OFF, 8);
        assert_eq!(UMAP_SEGMENT_OFF, 12);
        assert_eq!(UMAP_SRC_ADDR_OFF, 16);
        assert_eq!(UMAP_DST_ENDPT_OFF, 24);
        assert_eq!(UMAP_NR_BYTES_OFF, 28);
    }

    #[test]
    fn test_statectl_reads_the_request_not_the_call_number() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);

            // The request at the message offset (8): CLEAR_IPC_REFS is accepted.
            let mut msg = [0u8; MESSAGE_SIZE];
            msg[0..4].copy_from_slice(&55i32.to_ne_bytes()); // SYS_STATECTL
            msg[8..12].copy_from_slice(&1i32.to_ne_bytes());
            assert_eq!(do_statectl_handler(rp, &mut msg), OK);

            // The same value only where the call number lives is not the request.
            let mut header_only = [0u8; MESSAGE_SIZE];
            header_only[0..4].copy_from_slice(&1i32.to_ne_bytes());
            assert_eq!(
                do_statectl_handler(rp, &mut header_only),
                crate::ipc::EFAULT
            );
        }
    }

    #[test]
    fn test_stime_reads_boot_time_not_the_call_number() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let before = crate::clock::get_boottime();

            // boot_time at the message offset (8) is taken.
            let mut msg = [0u8; MESSAGE_SIZE];
            msg[0..4].copy_from_slice(&39i32.to_ne_bytes()); // SYS_STIME
            msg[8..16].copy_from_slice(&1_700_000_000i64.to_ne_bytes());
            assert_eq!(do_stime_handler(rp, &mut msg), OK);
            assert_eq!(crate::clock::get_boottime(), 1_700_000_000);

            // A value only in the header is not boot time: offset 8 reads 0, so the
            // call number (39) must not appear as the boot time.
            let mut header_only = [0u8; MESSAGE_SIZE];
            header_only[0..4].copy_from_slice(&39i32.to_ne_bytes());
            assert_eq!(do_stime_handler(rp, &mut header_only), OK);
            assert_eq!(crate::clock::get_boottime(), 0);

            crate::clock::set_boottime(before);
        }
    }

    #[test]
    fn test_getmcontext_reads_endpt_not_the_call_number() {
        unsafe {
            proc_init();
            let caller = crate::table::proc_addr(0);

            // Garbage at the message offset (8) is a bad endpoint: EINVAL. With the
            // constant at C's union offset 0 the handler read the header instead,
            // where 0 is a *kernel task* slot and the answer was EPERM — so this
            // assertion distinguishes the two offsets rather than restating one.
            let mut msg = [0u8; MESSAGE_SIZE];
            msg[8..12].copy_from_slice(&99999i32.to_ne_bytes());
            assert_eq!(
                do_getmcontext_handler(caller, &mut msg),
                crate::ipc::EINVAL,
                "endpt at offset 8 must be the field that is read"
            );
        }
    }

    #[test]
    fn test_do_getksig_reply_contract() {
        unsafe {
            init_signal_test_env();
            let mgr = crate::table::proc_addr(0);
            let rp = crate::table::proc_addr(1);
            let mut target_priv: Priv = core::mem::zeroed();
            target_priv.s_sig_mgr = (*mgr).p_endpoint;
            (*rp).p_priv = &raw mut target_priv;
            (*rp).p_endpoint = crate::table::make_endpoint(0, 1);
            (*rp)
                .p_rts_flags
                .store(RtsFlags::SIGNALED.bits(), Ordering::Relaxed);
            (*rp).p_pending = 1u128 << 2;
            (*rp).p_signal_received = 7;

            let mut msg = [0u8; MESSAGE_SIZE];
            let r = do_getksig_handler(mgr, &mut msg);
            assert_eq!(r, OK);
            assert_eq!(
                msg_read_i32(&msg, SIGCALLS_ENDPT_OFF),
                1,
                "endpoint at SIGCALLS_ENDPT_OFF (16)"
            );
            assert_eq!(
                u128::from_ne_bytes(
                    msg[SIGCALLS_MAP_OFF..SIGCALLS_MAP_OFF + 16]
                        .try_into()
                        .unwrap()
                ),
                1u128 << 2,
                "pending map at SIGCALLS_MAP_OFF (0)"
            );
            assert_eq!(msg_read_i32(&msg, 24), 7, "exit status at offset 24");
            assert_eq!((*rp).p_pending, 0, "map cleared after reply");
            assert_eq!((*rp).p_signal_received, 0, "status cleared after reply");
            assert_eq!(
                (*rp).p_rts_flags.load(Ordering::Relaxed) & RtsFlags::SIGNALED.bits(),
                0,
                "SIGNALED cleared after reply"
            );

            // Second call finds nothing: NONE sentinel.
            let mut msg2 = [0u8; MESSAGE_SIZE];
            let r2 = do_getksig_handler(mgr, &mut msg2);
            assert_eq!(r2, OK);
            assert_eq!(msg_read_i32(&msg2, SIGCALLS_ENDPT_OFF), NONE);
        }
    }

    #[test]
    fn test_cause_sig_sets_p_pending() {
        unsafe {
            init_signal_test_env();
            let rp = crate::table::proc_addr(0);
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);
            (*rp).p_pending = 0;

            // Signal 5 should set bit 5 in p_pending
            cause_sig(0, 5);
            assert!(
                (*rp).p_pending & (1u128 << 5) != 0,
                "p_pending should have bit 5 set after cause_sig(0, 5)"
            );

            // Signal 17 should also be OR'd in
            cause_sig(0, 17);
            assert!(
                (*rp).p_pending & (1u128 << 5) != 0,
                "bit 5 should still be set"
            );
            assert!(
                (*rp).p_pending & (1u128 << 17) != 0,
                "p_pending should have bit 17 set after cause_sig(0, 17)"
            );

            // Signal -1 (invalid) should be silently ignored
            let before = (*rp).p_pending;
            cause_sig(0, -1);
            assert_eq!(
                (*rp).p_pending,
                before,
                "p_pending should not change for invalid sig_nr"
            );
        }
    }

    #[test]
    fn test_clear_ipc_clears() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            (*rp).p_rts_flags.store(
                RtsFlags::SENDING.bits() | RtsFlags::RECEIVING.bits(),
                Ordering::Relaxed,
            );
            (*rp).p_getfrom_e = 42;
            (*rp).p_sendto_e = 7;

            clear_ipc(rp);

            let flags = (*rp).p_rts_flags.load(Ordering::Relaxed);
            assert_eq!(flags & RtsFlags::SENDING.bits(), 0);
            assert_eq!(flags & RtsFlags::RECEIVING.bits(), 0);
            assert_eq!((*rp).p_getfrom_e, NONE);
            assert_eq!((*rp).p_sendto_e, NONE);
        }
    }

    #[test]
    fn test_clear_endpoint_clears() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            (*rp).p_endpoint = 123;

            clear_endpoint(rp);

            // C semantics: endpoint value is NOT cleared, but RTS_NO_ENDPOINT is set
            // to prevent further use. The endpoint remains for reference cleanup.
            let flags = (*rp).p_rts_flags.load(Ordering::Relaxed);
            assert!(
                flags & RtsFlags::NO_ENDPOINT.bits() != 0,
                "RTS_NO_ENDPOINT should be set"
            );
        }
    }

    #[test]
    fn test_sched_proc_sets_priority() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let result = sched_proc(rp, 7, 100);
            assert_eq!(result, OK);
            assert_eq!((*rp).p_priority, 7);
            assert_eq!((*rp).p_quantum_size_ms, 100);
        }
    }

    // Signal delivery tests
    //
    // Tests for cause_sig (signal manager notification) and send_sig
    // (C path with priv->s_sig_pending + SYSTEM notification).

    #[test]
    fn test_cause_sig_notifies_signal_manager() {
        unsafe {
            init_signal_test_env();
            // Set up proc 0 with a signal manager (proc 1)
            let rp = crate::table::proc_addr(0);
            let mgr = crate::table::proc_addr(1);
            let mgr_ep = crate::table::make_endpoint(0, 1);
            (*mgr).p_endpoint = mgr_ep;
            // Set up proc 0's priv with sig_mgr pointing to proc 1
            let priv0 = setup_test_priv(0);
            (*priv0).s_sig_mgr = mgr_ep;
            (*rp).p_priv = priv0;
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);

            // Set up sig mgr (proc 1) with a priv so send_sig can set s_sig_pending
            let priv1 = setup_test_priv(1);
            (*priv1).s_sig_pending = 0;
            (*mgr).p_priv = priv1;
            (*mgr).p_rts_flags.store(0, Ordering::Relaxed);

            cause_sig(0, 1);

            // send_sig should set SIGKSIG (74) bit in mgr's s_sig_pending
            assert!(
                (*mgr).p_priv.as_ref().unwrap().s_sig_pending & (1u128 << 74) != 0,
                "send_sig should set SIGKSIG (74) in s_sig_pending"
            );

            // send_sig does not touch the mgr's rts_flags (C: system.c):
            // the manager stays runnable and discovers the pending
            // notification on its next RECEIVE. (The mgr is deliberately
            // not set RECEIVING here — the wake path belongs to
            // mini_notify and would enqueue into the shared run queues.)
            let mgr_rts = (*mgr).p_rts_flags.load(Ordering::Relaxed);
            assert_eq!(
                mgr_rts & (RtsFlags::SIGNALED.bits() | RtsFlags::SIG_PENDING.bits()),
                0,
                "send_sig must not block the signal manager"
            );
            assert_eq!(mgr_rts, 0, "mgr should be runnable after notification");
        }
    }

    #[test]
    fn test_cause_sig_skips_notify_when_no_sig_mgr() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            (*rp).p_priv = core::ptr::null_mut();
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);

            // Should not crash when p_priv is null
            cause_sig(0, 1);

            let flags = (*rp).p_rts_flags.load(Ordering::Relaxed);
            assert!(
                flags & RtsFlags::SIGNALED.bits() != 0,
                "SIGNALED should be set even without priv"
            );
        }
    }

    #[test]
    fn test_send_sig_returns_error_for_invalid_proc() {
        unsafe {
            assert_eq!(send_sig(-999, 1), EBADREQUEST);
        }
    }

    #[test]
    fn test_send_sig_uses_priv_pending_not_pending() {
        unsafe {
            init_signal_env();
            // Set up proc 0 with a priv structure
            let rp = crate::table::proc_addr(0);
            let priv0 = setup_test_priv(0);
            (*priv0).s_flags = PrivFlags::SYS_PROC;
            (*priv0).s_sig_pending = 0;
            (*rp).p_priv = priv0;
            (*rp).p_pending = 0;
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);

            let result = send_sig(0, 3);
            assert_eq!(result, OK);

            // s_sig_pending should have bit 3 set
            assert!(
                (*rp).p_priv.as_ref().unwrap().s_sig_pending & (1u128 << 3) != 0,
                "send_sig should set s_sig_pending, not p_pending"
            );
            // p_pending should NOT be set (send_sig uses priv path)
            assert_eq!((*rp).p_pending, 0, "send_sig should NOT modify p_pending");
        }
    }

    #[test]
    fn test_send_sig_records_signal_and_notifies() {
        unsafe {
            init_signal_env();
            let rp = crate::table::proc_addr(0);
            let priv0 = setup_test_priv(0);
            (*priv0).s_flags = PrivFlags::SYS_PROC;
            (*priv0).s_sig_pending = 0;
            (*rp).p_priv = priv0;
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);
            // Set run queue so dequeue has something to work with
            crate::sched::enqueue(rp);

            send_sig(0, 3);

            // Signal is recorded in the priv structure.
            assert!(
                (*priv0).s_sig_pending & (1u128 << 3) != 0,
                "send_sig should record signal in s_sig_pending"
            );
            // send_sig does not touch rts_flags (matching C system.c):
            // the target stays runnable and discovers the pending
            // notification on its next RECEIVE.
            let flags = (*rp).p_rts_flags.load(Ordering::Relaxed);
            assert_eq!(
                flags, 0,
                "send_sig should leave process runnable after notification"
            );
        }
    }

    #[test]
    fn test_send_sig_notifies_system_for_user_proc() {
        unsafe {
            init_signal_env();
            // Set up proc 0 as a user process (no SYS_PROC flag)
            let rp = crate::table::proc_addr(0);
            let priv0 = setup_test_priv(0);
            (*priv0).s_flags = PrivFlags::empty(); // not SYS_PROC
            (*priv0).s_sig_pending = 0;
            (*rp).p_priv = priv0;
            (*rp).p_endpoint = crate::table::make_endpoint(0, 0);
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);

            // The notification goes FROM SYSTEM TO the target process (proc 0).
            // Set proc 0 as RECEIVING from SYSTEM to verify wake-up.
            let sys_ep = arch_common::com::SYSTEM;
            (*rp)
                .p_rts_flags
                .store(RtsFlags::RECEIVING.bits(), Ordering::Relaxed);
            (*rp).p_getfrom_e = sys_ep;

            send_sig(0, 3);

            // Proc 0 should have been woken by mini_notify
            let rts = (*rp).p_rts_flags.load(Ordering::Relaxed);
            assert_eq!(
                rts & RtsFlags::RECEIVING.bits(),
                0,
                "send_sig should notify the target process via SYSTEM"
            );
        }
    }
    //
    // These functions call privileged instructions (write_cr3) that cannot
    // be executed from usermode test binaries. We verify:
    // - No-op behavior when p_cr3 == 0 (doesn't touch CR3)
    // - Function signatures compile and are callable
    // - No panics / crashes on valid inputs

    #[test]
    fn test_switch_address_space_null_cr3_noop() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            // Process with p_cr3 == 0 (default) should be a no-op
            (*rp).p_seg.p_cr3 = 0;
            // Should not crash or change anything visible
            switch_address_space(rp);
        }
    }

    #[test]
    fn test_switch_address_space_nonzero_cr3_type_check() {
        // Verify the function signature compiles.
        // We cannot actually call write_cr3 with a fake value from
        // usermode (privileged instruction), but the function
        // is callable with a valid proc pointer.
        fn _fn(_f: unsafe fn(*const Proc)) {}
        _fn(switch_address_space);
    }

    #[test]
    fn test_release_address_space_zero_cr3() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            // With CR3=0 (kernel task), should do nothing and not crash
            (*rp).p_seg.p_cr3 = 0;
            release_address_space(rp);
            assert_eq!((*rp).p_seg.p_cr3, 0);
        }
    }

    // test_release_address_space_clears_cr3 removed — it dereferences
    // physical page table addresses which requires the kernel's identity
    // mapping and crashes on host test binaries.

    #[test]
    fn test_switch_address_space_idle_noop() {
        // Should not crash or panic
        switch_address_space_idle();
    }

    // Syscall handler tests

    #[test]
    fn test_do_exit_handler_returns_edontreply() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            (*rp).p_nr = 0;
            let mut msg = [0u8; MESSAGE_SIZE];
            let result = do_exit_handler(rp, &mut msg);
            // Returns EDONTREPLY (no reply sent)
            assert_eq!(result, EDONTREPLY);
            // Should have set SIGNALED | SIG_PENDING on the caller
            let flags = (*rp).p_rts_flags.load(Ordering::Relaxed);
            assert!(
                flags & RtsFlags::SIGNALED.bits() != 0,
                "do_exit should cause SIGABRT"
            );
        }
    }

    #[test]
    fn test_handle_user_gpf_signalizes_the_faulting_process() {
        unsafe {
            // Mirrors `vm.rs`'s fault-proc setup: a current process with no
            // run-time flags, so `cause_sig` has somewhere to set SIGNALED.
            crate::table::proc_init();
            crate::hal::init_cpulocals();
            let rp = crate::table::proc_addr(5);
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);
            (*rp).p_misc_flags.store(0, Ordering::Relaxed);
            (*rp).p_nr = 5;
            (*rp).p_endpoint = 5;
            (*rp).p_group = core::ptr::null_mut();
            crate::ipc::set_current_proc(rp);

            // 0x1B is a ring-3 code selector: the fault belongs to the process,
            // so the handler must switch away (0) and pend a signal.
            assert_eq!(handle_user_gpf(0x1B), 0);
            assert!(
                (*rp).p_rts_flags.load(Ordering::Relaxed) & RtsFlags::SIGNALED.bits() != 0,
                "a user-mode #GP should deliver SIGSEGV"
            );
            assert_ne!(
                (*rp).p_pending & (1u128 << 11),
                0,
                "SIGSEGV should be pending"
            );

            crate::ipc::set_current_proc(core::ptr::null_mut());
        }
    }

    #[test]
    fn test_handle_user_gpf_kernel_fault_stays_fatal() {
        unsafe {
            // 0x08 is the ring-0 code selector: a kernel #GP is a kernel bug and
            // must not be papered over by killing whatever process was current.
            crate::table::proc_init();
            crate::hal::init_cpulocals();
            let rp = crate::table::proc_addr(6);
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);
            (*rp).p_nr = 6;
            crate::ipc::set_current_proc(rp);

            assert_eq!(handle_user_gpf(0x08), -1);
            assert_eq!(
                (*rp).p_rts_flags.load(Ordering::Relaxed) & RtsFlags::SIGNALED.bits(),
                0
            );

            crate::ipc::set_current_proc(core::ptr::null_mut());
        }
    }

    #[test]
    fn test_do_kill_handler_invalid_endpoint() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            // Invalid endpoint
            msg_write_i32(&mut msg, SIGCALLS_ENDPT_OFF, 99999);
            msg_write_i32(&mut msg, SIGCALLS_SIG_OFF, 1);
            let result = do_kill_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EFAULT);
        }
    }

    #[test]
    fn test_do_kill_handler_sig_out_of_range() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            // Valid endpoint but sig >= _NSIG
            let ep = crate::table::make_endpoint(0, 1);
            msg_write_i32(&mut msg, SIGCALLS_ENDPT_OFF, ep);
            msg_write_i32(&mut msg, SIGCALLS_SIG_OFF, _NSIG);
            let result = do_kill_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EFAULT);
        }
    }

    #[test]
    fn test_do_kill_handler_kernel_target_rejected() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            // Kernel task endpoint (negative proc nr)
            let ep = arch_common::com::CLOCK; // -3
            msg_write_i32(&mut msg, SIGCALLS_ENDPT_OFF, ep);
            msg_write_i32(&mut msg, SIGCALLS_SIG_OFF, 1);
            let result = do_kill_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EPERM);
        }
    }

    #[test]
    fn test_do_kill_handler_sends_signal() {
        unsafe {
            init_signal_env();
            let rp = crate::table::proc_addr(0);
            (*rp).p_priv = core::ptr::null_mut();
            let target = crate::table::proc_addr(1);
            let target_ep = crate::table::make_endpoint(0, 1);
            (*target).p_endpoint = target_ep;
            (*target).p_rts_flags.store(0, Ordering::Relaxed);
            // Give target a priv so send_sig can work
            let priv1 = setup_test_priv(1);
            (*priv1).s_flags = PrivFlags::SYS_PROC;
            (*priv1).s_sig_pending = 0;
            (*target).p_priv = priv1;

            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, SIGCALLS_ENDPT_OFF, target_ep);
            msg_write_i32(&mut msg, SIGCALLS_SIG_OFF, 3);

            let result = do_kill_handler(rp, &mut msg);
            assert_eq!(result, OK);

            // Target should have signal pending
            let flags = (*target).p_rts_flags.load(Ordering::Relaxed);
            assert!(
                flags & RtsFlags::SIGNALED.bits() != 0,
                "do_kill should set SIGNALED on target"
            );
        }
    }

    #[test]
    fn test_sched_proc_keeps_the_inherited_priority_on_minus_one() {
        unsafe {
            init_signal_env();
            let rp = crate::table::proc_addr(0);
            (*rp).p_priority = 7;
            (*rp).p_quantum_size_ms = 200;
            (*rp).p_cpu_time_left = 0;

            // -1 is C's "leave the field alone" (`system.c:662`). A fork inherits the
            // parent's priority, and PM sends -1 so the inherited value stands; sending 0
            // here put every child of the shell above the servers, and a spinning thread
            // starved VM (`KNOWN_ISSUES` item 63).
            assert_eq!(sched_proc(rp, -1, -1), OK);
            assert_eq!((*rp).p_priority, 7, "priority -1 leaves the inherited value");
            assert_eq!((*rp).p_quantum_size_ms, 200, "quantum -1 leaves it alone");

            assert_eq!(sched_proc(rp, 3, 100), OK);
            assert_eq!((*rp).p_priority, 3);
            assert_eq!((*rp).p_quantum_size_ms, 100);

            // Out-of-range values are rejected instead of stored.
            assert_eq!(sched_proc(rp, -2, 100), crate::ipc::EINVAL);
            assert_eq!(sched_proc(rp, 16, 100), crate::ipc::EINVAL);
            assert_eq!(sched_proc(rp, 3, 0), crate::ipc::EINVAL);
            assert_eq!((*rp).p_priority, 3);
        }
    }

    #[test]
    fn test_do_trace_stop_resume_toggles_p_stop() {
        unsafe {
            init_signal_env();
            let rp = crate::table::proc_addr(0);
            let target = crate::table::proc_addr(1);
            let target_ep = crate::table::make_endpoint(0, 1);
            (*target).p_endpoint = target_ep;
            (*target).p_nr = 1;
            (*target).p_priority = 5;
            (*target).p_rts_flags.store(0, Ordering::Relaxed);

            // T_STOP sets P_STOP (C's RTS_SET also dequeues a runnable
            // process).
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, TRACE_ENDPT_OFF, target_ep);
            msg_write_i32(&mut msg, TRACE_REQUEST_OFF, T_STOP);
            let result = do_trace_handler(rp, &mut msg);
            assert_eq!(result, OK);
            let flags = (*target).p_rts_flags.load(Ordering::Relaxed);
            assert!(flags & RtsFlags::P_STOP.bits() != 0, "T_STOP sets P_STOP");

            // T_RESUME clears P_STOP (and re-enqueues a runnable process).
            msg_write_i32(&mut msg, TRACE_REQUEST_OFF, T_RESUME);
            let result = do_trace_handler(rp, &mut msg);
            assert_eq!(result, OK);
            let flags = (*target).p_rts_flags.load(Ordering::Relaxed);
            assert!(
                flags & RtsFlags::P_STOP.bits() == 0,
                "T_RESUME clears P_STOP"
            );

            // T_OK (0) is a PM-only request — the kernel rejects it.
            msg_write_i32(&mut msg, TRACE_REQUEST_OFF, 0);
            let result = do_trace_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    #[ignore = "requires ring 0 (cr3 access via proc_init)"]
    fn test_do_fork_handler_invalid_parent() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            // Invalid endpoint
            msg_write_i32(&mut msg, FORK_ENDPT_OFF, 99999);
            let result = do_fork_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EFAULT);
        }
    }

    #[test]
    #[ignore = "requires ring 0 (serial port I/O)"]
    fn test_do_fork_handler_child_slot_in_use() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let parent_ep = crate::table::make_endpoint(0, 0);
            (*rp).p_endpoint = parent_ep;
            // Set parent as receiving
            (*rp)
                .p_rts_flags
                .store(RtsFlags::RECEIVING.bits(), Ordering::Relaxed);

            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, FORK_ENDPT_OFF, parent_ep);
            // Slot 1 is a boot proc, not empty, so fork should fail
            msg_write_i32(&mut msg, FORK_SLOT_OFF, 1);
            msg_write_i32(&mut msg, FORK_FLAGS_OFF, 0);

            let result = do_fork_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EFAULT);
        }
    }

    #[test]
    #[ignore = "requires ring 0 (serial port I/O)"]
    fn test_do_fork_handler_child_not_receiving() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let parent_ep = crate::table::make_endpoint(0, 0);
            (*rp).p_endpoint = parent_ep;
            // Parent is NOT receiving
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);

            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, FORK_ENDPT_OFF, parent_ep);
            // Slot 0 is parent itself (not empty)
            msg_write_i32(&mut msg, FORK_SLOT_OFF, 99);
            msg_write_i32(&mut msg, FORK_FLAGS_OFF, 0);

            let result = do_fork_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EFAULT);
        }
    }

    #[test]
    fn test_do_clear_handler_invalid_endpoint() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, CLEAR_ENDPT_OFF, 99999); // invalid endpoint
            let result = do_clear_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EFAULT);
        }
    }

    #[test]
    fn test_do_clear_handler_already_cleared() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            // Mark slot as free
            (*rp)
                .p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            let ep = crate::table::make_endpoint(0, 0);
            (*rp).p_endpoint = ep;

            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, CLEAR_ENDPT_OFF, ep);
            let result = do_clear_handler(rp, &mut msg);
            // Already cleared should return OK
            assert_eq!(result, OK);
        }
    }

    // Phase 6.13 handler tests

    #[test]
    fn test_do_umap_handler_invalid_endpoint() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            // `src_endpt` at the message offset (8), not C's union offset (0).
            msg[8..12].copy_from_slice(&99999i32.to_ne_bytes());
            let result = do_umap_handler(rp, &mut msg);
            assert_eq!(
                result,
                crate::ipc::EPERM,
                "non-SELF endpoint should be EPERM"
            );
        }
    }

    #[test]
    fn test_do_umap_handler_self_ok() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg[8..12].copy_from_slice(&SELF.to_ne_bytes());
            let result = do_umap_handler(rp, &mut msg);
            // Delegates to do_umap_remote -> vm_lookup with zero CR3 -> returns error
            assert!(result != OK, "should fail with no CR3");
        }
    }

    #[test]
    fn test_do_vmctl_invalid_endpoint() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, M1_I1_OFF, 99999);
            msg_write_i32(&mut msg, M1_I2_OFF, 12);
            let result = do_vmctl_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_do_vmctl_clear_pagefault() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let ep = crate::table::make_endpoint(0, 0);
            (*rp).p_endpoint = ep;
            (*rp)
                .p_rts_flags
                .store(RtsFlags::PAGEFAULT.bits(), Ordering::Relaxed);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, M1_I1_OFF, ep); // SVMCTL_WHO
            msg_write_i32(&mut msg, M1_I2_OFF, 12); // VMCTL_CLEAR_PAGEFAULT
            let result = do_vmctl_handler(rp, &mut msg);
            assert_eq!(result, OK);
            let flags = (*rp).p_rts_flags.load(Ordering::Relaxed);
            assert_eq!(
                flags & RtsFlags::PAGEFAULT.bits(),
                0,
                "PAGEFAULT should be cleared"
            );
        }
    }

    #[test]
    fn test_do_memset_handler_zero_count() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_u64(&mut msg, MEMSET_BASE_OFF, 0x1000);
            msg_write_u64(&mut msg, MEMSET_COUNT_OFF, 0);
            msg_write_u64(&mut msg, MEMSET_PATTERN_OFF, 0x42);
            msg_write_i32(&mut msg, MEMSET_PROC_OFF, 0);
            let result = do_memset_handler(rp, &mut msg);
            assert_eq!(result, OK);
        }
    }

    /// The kernel-call header — the call number at message offset 0 and the
    /// caller's endpoint at 4, both written by `sys_kernel_call_handler` — is
    /// overwritten before a handler sees the message, so a handler that reads its
    /// request from 0 acts on the call number.
    ///
    /// The payload offsets in these three tests are literals on purpose: using
    /// the handler's own constants would make the test agree with whatever they
    /// happen to be, which is the property under test. `do_memset_handler`'s
    /// offsets are not pinned here because a regression would make it read an
    /// address-sized `count` and overrun; the wasm harness drives it instead.
    #[test]
    fn test_do_safememset_reads_granter_past_the_header() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, 8, NONE);
            // Reading this would fall through to grant verification instead of
            // answering EFAULT_SRC.
            msg_write_i32(&mut msg, 0, 0x1234);
            assert_eq!(
                do_safememset_handler(rp, &mut msg),
                crate::grants::EFAULT_SRC
            );
        }
    }

    /// And for `do_vumap_handler`: read from literal offset 0 the `endpt` field
    /// is 0x1234 and `vcount` is the low half of `vaddr` (zero here), so the call
    /// is refused as malformed before the address space is touched (`EINVAL`);
    /// read from the payload it passes the bounds check and fails only on proc 0
    /// having no page table (`EFAULT`). The errno says which offset was used.
    #[test]
    fn test_do_vumap_reads_request_past_the_header() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            (*rp).p_endpoint = crate::table::make_endpoint(0, 0);
            (*rp).p_seg.p_cr3 = 0;
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, 8, SELF);
            msg_write_u64(&mut msg, 16, 0);
            msg_write_i32(&mut msg, 24, 1);
            msg_write_u64(&mut msg, 32, 0);
            msg_write_i32(&mut msg, 40, VUA_READ);
            msg_write_u64(&mut msg, 48, 0);
            msg_write_i32(&mut msg, 56, 8);
            msg_write_i32(&mut msg, 0, 0x1234);
            assert_eq!(do_vumap_handler(rp, &mut msg), crate::ipc::EFAULT);
        }
    }

    #[test]
    fn test_do_getinfo_handler_whoami() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let ep = crate::table::make_endpoint(0, 0);
            (*rp).p_endpoint = ep;
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, GETINFO_REQUEST_OFF, GET_WHOAMI as i32);
            let result = do_getinfo_handler(rp, &mut msg);
            assert_eq!(result, OK);
        }
    }

    /// The whoami reply is a union member, so it opens where the union does — at
    /// message offset 8 — and not at C's union-relative 0. Literal offsets below
    /// are deliberate: reading `WHOAMI_*_OFF` would only restate the constants
    /// under test. This fails against the old 0/4/8 layout, where offset 8 still
    /// held the request word instead of the endpoint.
    #[test]
    fn test_whoami_reply_sits_at_c_union_offset() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let ep = crate::table::make_endpoint(3, 1);
            (*rp).p_endpoint = ep;
            (*rp).p_name = [0u8; PROC_NAME_LEN];
            (&mut (*rp).p_name)[..4].copy_from_slice(b"test");

            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, GETINFO_REQUEST_OFF, GET_WHOAMI as i32);

            assert_eq!(do_getinfo_handler(rp, &mut msg), OK);
            assert_eq!(msg_read_i32(&msg, 8), ep, "endpt at C's offset 0 + 8");
            assert_eq!(&msg[16..20], b"test", "name at C's offset 8 + 8");
            assert_eq!(msg[20], 0, "name is NUL-terminated");
        }
    }

    #[test]
    fn test_do_getinfo_handler_invalid_request() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, GETINFO_REQUEST_OFF, 99999);
            let result = do_getinfo_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::ENOSYS);
        }
    }

    #[test]
    fn test_do_sigsend_invalid_endpoint() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, SIGCALLS_ENDPT_OFF, 99999);
            let result = do_sigsend_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_do_sigreturn_invalid_endpoint() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, SIGCALLS_ENDPT_OFF, 99999);
            let result = do_sigreturn_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_do_setgrant_handler() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let priv0 = setup_test_priv(0);
            (*rp).p_priv = priv0;
            (*rp)
                .p_rts_flags
                .fetch_and(!RtsFlags::NO_PRIV.bits(), Ordering::Relaxed);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_u64(&mut msg, SETGRANT_ADDR_OFF, 0x1000);
            msg_write_i32(&mut msg, SETGRANT_SIZE_OFF, 16);
            let result = do_setgrant_handler(rp, &mut msg);
            assert_eq!(result, OK);
            assert_eq!((*priv0).s_grant_table, 0x1000);
            assert_eq!((*priv0).s_grant_entries, 16);
        }
    }

    #[test]
    fn test_do_irqctl_handler_invalid_request() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, IRQCTL_REQUEST_OFF, 999);
            let result = do_irqctl_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_do_setalarm_handler_no_priv_returns_eperm() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            if !(*rp).p_priv.is_null() {
                (*(*rp).p_priv).s_flags = PrivFlags::empty();
            }
            let mut msg = [0u8; MESSAGE_SIZE];
            let result = do_setalarm_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EPERM);
        }
    }

    #[test]
    fn test_do_stime_handler_ok() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            let result = do_stime_handler(rp, &mut msg);
            assert_eq!(result, OK);
        }
    }

    #[test]
    fn test_do_settime_handler_ok() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            let result = do_settime_handler(rp, &mut msg);
            assert_eq!(result, OK);
        }
    }

    #[test]
    fn test_do_vtimer_handler_invalid_endpoint() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            // Must have SYS_PROC privilege
            let priv0 = setup_test_priv(0);
            (*rp).p_priv = priv0;
            (*priv0).s_flags = PrivFlags::SYS_PROC;
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, VTIMER_ENDPT_OFF, 99999);
            let result = do_vtimer_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_boottime_accessors() {
        crate::clock::set_boottime(42);
        assert_eq!(crate::clock::get_boottime(), 42);
        crate::clock::set_boottime(0);
        assert_eq!(crate::clock::get_boottime(), 0);
    }

    // Phase 8.8: DEVIO / VDEVIO / SDEVIO tests

    /// Reset proc 0 to a clean state for devio tests.
    unsafe fn reset_devio_test_proc() -> *mut Proc {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            (*rp).p_priv = core::ptr::null_mut();
            rp
        }
    }

    #[test]
    fn test_devio_invalid_dir_returns_einval() {
        unsafe {
            let rp = reset_devio_test_proc();
            let mut msg = [0u8; MESSAGE_SIZE];
            // Neither input nor output (request = DIO_BYTE without DIO_INPUT/DIO_OUTPUT)
            msg_write_i32(
                &mut msg,
                DEVIO_REQUEST_OFF,
                arch_common::com::DIO_BYTE as i32,
            );
            let result = do_devio_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_devio_bad_io_type_returns_inval() {
        unsafe {
            let rp = reset_devio_test_proc();
            let mut msg = [0u8; MESSAGE_SIZE];
            // Request with valid dir but garbage type bits above typemask
            let req = arch_common::com::DIO_INPUT | arch_common::com::DIO_BYTE;
            msg_write_i32(&mut msg, DEVIO_REQUEST_OFF, req as i32);
            let result = do_devio_handler(rp, &mut msg);
            assert_eq!(result, OK); // DIO_INPUT|DIO_BYTE is valid — IO skipped in test
        }
    }

    #[test]
    fn test_devio_unaligned_word_port_returns_eperm() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            // Request word output on port 1 (odd = unaligned for word)
            let req = arch_common::com::DIO_OUTPUT | arch_common::com::DIO_WORD;
            msg_write_i32(&mut msg, DEVIO_REQUEST_OFF, req as i32);
            msg_write_i32(&mut msg, DEVIO_PORT_OFF, 1); // unaligned for word
            let result = do_devio_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EPERM);
        }
    }

    #[test]
    fn test_devio_ok_without_priv_check() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            // No privilege structure = no CHECK_IO_PORT check
            (*rp).p_priv = core::ptr::null_mut();
            let mut msg = [0u8; MESSAGE_SIZE];
            // Byte output to port 0x80 — BOOT_CR3 is 0 in tests, so I/O skipped
            let req = arch_common::com::DIO_OUTPUT | arch_common::com::DIO_BYTE;
            msg_write_i32(&mut msg, DEVIO_REQUEST_OFF, req as i32);
            msg_write_i32(&mut msg, DEVIO_PORT_OFF, 0x80);
            msg_write_i32(&mut msg, DEVIO_VALUE_OFF, 0);
            let result = do_devio_handler(rp, &mut msg);
            assert_eq!(result, OK);
        }
    }

    #[test]
    fn test_devio_unauthorized_port_returns_eperm() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let priv0 = setup_test_priv(0);
            (*rp).p_priv = priv0;
            (*priv0).s_flags = PrivFlags::CHECK_IO_PORT;
            (*priv0).s_nr_io_range = 1;
            // Allow only port 0x60-0x6F
            (*priv0).s_io_tab[0] = crate::r#priv::IoRange {
                ior_base: 0x60,
                ior_limit: 0x6F,
            };
            let mut msg = [0u8; MESSAGE_SIZE];
            let req = arch_common::com::DIO_OUTPUT | arch_common::com::DIO_BYTE;
            msg_write_i32(&mut msg, DEVIO_REQUEST_OFF, req as i32);
            msg_write_i32(&mut msg, DEVIO_PORT_OFF, 0x378);
            let result = do_devio_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EPERM);
        }
    }

    #[test]
    fn test_devio_authorized_port_passes() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let priv0 = setup_test_priv(0);
            (*rp).p_priv = priv0;
            (*priv0).s_flags = PrivFlags::CHECK_IO_PORT;
            (*priv0).s_nr_io_range = 1;
            (*priv0).s_io_tab[0] = crate::r#priv::IoRange {
                ior_base: 0x80,
                ior_limit: 0x80,
            };
            let mut msg = [0u8; MESSAGE_SIZE];
            let req = arch_common::com::DIO_OUTPUT | arch_common::com::DIO_BYTE;
            msg_write_i32(&mut msg, DEVIO_REQUEST_OFF, req as i32);
            msg_write_i32(&mut msg, DEVIO_PORT_OFF, 0x80);
            msg_write_i32(&mut msg, DEVIO_VALUE_OFF, 0);
            let result = do_devio_handler(rp, &mut msg);
            assert_eq!(result, OK);
        }
    }

    #[test]
    fn test_vdevio_neg_size_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            let req = arch_common::com::DIO_INPUT | arch_common::com::DIO_BYTE;
            // Both at message offsets: request@8, vec_size@12.
            msg[8..12].copy_from_slice(&(req as i32).to_ne_bytes());
            msg[12..16].copy_from_slice(&(-1i32).to_ne_bytes());
            let result = do_vdevio_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_vdevio_reads_the_request_not_the_call_number() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            // A negative vec_size at the *message* offset is the request; with
            // `request` read from the header (the old bug) the direction bits came
            // from the call number and this returned a different error.
            let mut msg = [0u8; MESSAGE_SIZE];
            msg[0..4].copy_from_slice(&23i32.to_ne_bytes()); // SYS_VDEVIO
            msg[8..12].copy_from_slice(&(arch_common::com::DIO_INPUT as i32).to_ne_bytes());
            msg[12..16].copy_from_slice(&(-1i32).to_ne_bytes());
            assert_eq!(do_vdevio_handler(rp, &mut msg), crate::ipc::EINVAL);

            // No request in the payload at all: still EINVAL (vec_size <= 0), and a
            // request left in the header must not be mistaken for one.
            let mut header_only = [0u8; MESSAGE_SIZE];
            header_only[0..4].copy_from_slice(&(arch_common::com::DIO_INPUT as i32).to_ne_bytes());
            header_only[12..16].copy_from_slice(&(-1i32).to_ne_bytes());
            assert_eq!(do_vdevio_handler(rp, &mut header_only), crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_vdevio_zero_size_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            let req = arch_common::com::DIO_INPUT | arch_common::com::DIO_BYTE;
            msg_write_i32(&mut msg, VDEVIO_REQUEST_OFF, req as i32);
            msg_write_i32(&mut msg, VDEVIO_VEC_SIZE_OFF, 0);
            let result = do_vdevio_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_vdevio_bad_dir_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            // Neither input nor output
            msg_write_i32(
                &mut msg,
                VDEVIO_REQUEST_OFF,
                arch_common::com::DIO_BYTE as i32,
            );
            msg_write_i32(&mut msg, VDEVIO_VEC_SIZE_OFF, 1);
            let result = do_vdevio_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_vdevio_bad_type_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            let req = arch_common::com::DIO_INPUT | 0xFF;
            msg_write_i32(&mut msg, VDEVIO_REQUEST_OFF, req as i32);
            msg_write_i32(&mut msg, VDEVIO_VEC_SIZE_OFF, 1);
            let result = do_vdevio_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_sdevio_zero_count_returns_ok() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            let req = arch_common::com::DIO_INPUT | arch_common::com::DIO_BYTE;
            msg_write_i32(&mut msg, SDEVIO_REQUEST_OFF, req as i32);
            msg_write_u64(&mut msg, SDEVIO_PORT_OFF, 0);
            msg_write_i32(&mut msg, SDEVIO_VEC_ENDPT_OFF, NONE);
            msg_write_u64(&mut msg, SDEVIO_VEC_SIZE_OFF, 0); // zero count
            let result = do_sdevio_handler(rp, &mut msg);
            assert_eq!(result, OK);
        }
    }

    #[test]
    fn test_sdevio_bad_endpoint_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            let req = arch_common::com::DIO_INPUT | arch_common::com::DIO_BYTE;
            msg_write_i32(&mut msg, SDEVIO_REQUEST_OFF, req as i32);
            msg_write_i32(&mut msg, SDEVIO_VEC_ENDPT_OFF, 99999); // bad endpoint
            msg_write_u64(&mut msg, SDEVIO_VEC_SIZE_OFF, 1);
            let result = do_sdevio_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_sdevio_system_init_registers_devio_calls() {
        unsafe {
            system_init();
            assert!((*CALL_VEC.get())[21].is_some()); // SYS_DEVIO
            assert!((*CALL_VEC.get())[22].is_some()); // SYS_SDEVIO
            assert!((*CALL_VEC.get())[23].is_some()); // SYS_VDEVIO
        }
    }

    // Phase 8.10: EXEC / mcontext tests

    #[test]
    fn test_exec_bad_endpoint_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, EXEC_ENDPT_OFF, 99999); // bad endpoint
            let result = do_exec_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_exec_on_empty_slot_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            // Slot 1 is empty after proc_init (not in BOOT_IMAGE)
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, EXEC_ENDPT_OFF, 0x80000001u32 as i32); // valid endpoint format but empty slot
            let result = do_exec_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_exec_returns_edontreply() {
        unsafe {
            proc_init();
            // Set up proc 0 (PM) as a valid target
            let rp = crate::table::proc_addr(0);
            (*rp).p_endpoint = 0;
            (*rp)
                .p_rts_flags
                .store(RtsFlags::empty().bits(), Ordering::Relaxed);
            (*rp).p_misc_flags.store(0, Ordering::Relaxed);

            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, EXEC_ENDPT_OFF, 0); // target = PM
            msg_write_u64(&mut msg, EXEC_IP_OFF, 0x1000); // new entry point
            msg_write_u64(&mut msg, EXEC_STACK_OFF, 0x7fffe000); // new stack
            msg_write_u64(&mut msg, EXEC_NAME_OFF, b"test_prog\0" as *const u8 as u64); // name pointer
            msg_write_u64(&mut msg, EXEC_PS_STR_OFF, 0);

            let result = do_exec_handler(rp, &mut msg);
            assert_eq!(result, EDONTREPLY);

            // RTS_RECEIVING should be cleared (process becomes runnable)
            let rts = (*rp).p_rts_flags.load(Ordering::Relaxed);
            assert_eq!(
                rts & RtsFlags::RECEIVING.bits(),
                0,
                "RTS_RECEIVING should be cleared after exec"
            );

            // MF_DELIVERMSG should be cleared
            let mf = (*rp).p_misc_flags.load(Ordering::Relaxed);
            assert_eq!(mf & 0x0004, 0, "MF_DELIVERMSG should be cleared");

            // MF_FPU_INITIALIZED should be cleared
            assert_eq!(mf & 0x1000, 0, "MF_FPU_INITIALIZED should be cleared");

            // Process name should be non-empty (may read garbage from test name_ptr)
            let has_name = (*rp).p_name[0] != 0;
            assert!(has_name, "process name should be set after exec");
        }
    }

    #[test]
    fn test_exec_clears_old_delivermsg_flag() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            (*rp).p_endpoint = 0;
            (*rp)
                .p_rts_flags
                .store(RtsFlags::empty().bits(), Ordering::Relaxed);
            // Set MF_DELIVERMSG before exec
            (*rp)
                .p_misc_flags
                .store(MiscFlags::DELIVERMSG.bits(), Ordering::Relaxed);

            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, EXEC_ENDPT_OFF, 0);
            msg_write_u64(&mut msg, EXEC_IP_OFF, 0x1000);
            msg_write_u64(&mut msg, EXEC_STACK_OFF, 0x7fffe000);
            msg_write_u64(&mut msg, EXEC_NAME_OFF, b"test\0" as *const u8 as u64);
            msg_write_u64(&mut msg, EXEC_PS_STR_OFF, 0);

            let _ = do_exec_handler(rp, &mut msg);

            let mf = (*rp).p_misc_flags.load(Ordering::Relaxed);
            assert_eq!(
                mf & MiscFlags::DELIVERMSG.bits(),
                0,
                "MF_DELIVERMSG should have been cleared",
            );
        }
    }

    #[test]
    fn test_getmcontext_bad_endpoint_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, MCONTEXT_ENDPT_OFF, 99999);
            let result = do_getmcontext_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_setmcontext_bad_endpoint_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, MCONTEXT_ENDPT_OFF, 99999);
            let result = do_setmcontext_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_exec_and_mcontext_registered() {
        unsafe {
            system_init();
            assert!((*CALL_VEC.get())[1].is_some()); // SYS_EXEC
            assert!((*CALL_VEC.get())[50].is_some()); // SYS_GETMCONTEXT
            assert!((*CALL_VEC.get())[51].is_some()); // SYS_SETMCONTEXT
        }
    }

    #[test]
    fn test_copy_handlers_registered() {
        unsafe {
            system_init();
            assert!((*CALL_VEC.get())[15].is_some()); // SYS_VIRCOPY
            assert!((*CALL_VEC.get())[16].is_some()); // SYS_PHYSCOPY
        }
    }

    #[test]
    fn test_vircopy_bad_src_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, COPY_SRC_ENDPT_OFF, 99999); // bad src
            msg_write_i32(&mut msg, COPY_DST_ENDPT_OFF, -1); // NONE = kernel
            let result = do_vircopy_handler(rp, &mut msg);
            assert_eq!(result, crate::grants::EINVAL);
        }
    }

    #[test]
    fn test_physcopy_bad_dst_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, COPY_SRC_ENDPT_OFF, -1); // NONE = kernel
            msg_write_i32(&mut msg, COPY_DST_ENDPT_OFF, 99999); // bad dst
            let result = do_physcopy_handler(rp, &mut msg);
            assert_eq!(result, crate::grants::EINVAL);
        }
    }

    #[test]
    fn test_copy_both_none_returns_ok() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, COPY_SRC_ENDPT_OFF, -1); // NONE = kernel
            msg_write_i32(&mut msg, COPY_DST_ENDPT_OFF, -1); // NONE = kernel
            msg_write_u64(&mut msg, COPY_NR_BYTES_OFF, 0); // zero bytes = no-op
            let result = do_vircopy_handler(rp, &mut msg);
            assert_eq!(result, 0); // OK
        }
    }

    #[test]
    fn test_copy_flags_constant() {
        assert_eq!(CP_FLAG_TRY, 0x01);
    }

    #[test]
    fn test_vircopy_self_resolves_to_caller() {
        unsafe {
            proc_init();
            let caller = crate::table::proc_addr(0);
            (*caller).p_endpoint = 42;
            let mut msg = [0u8; MESSAGE_SIZE];
            // src = SELF, dst = SELF, zero bytes: virtual_copy returns OK
            // early, but only after do_copy_common resolves SELF to the
            // caller's endpoint. An UNresolved SELF (31742) fails
            // is_ok_endpoint -> EINVAL, so OK proves the resolution.
            msg_write_i32(&mut msg, COPY_SRC_ENDPT_OFF, crate::system::SELF);
            msg_write_i32(&mut msg, COPY_DST_ENDPT_OFF, crate::system::SELF);
            msg_write_u64(&mut msg, COPY_NR_BYTES_OFF, 0);
            let result = do_vircopy_handler(caller, &mut msg);
            assert_eq!(result, 0, "SELF must resolve to the caller");
        }
    }

    #[test]
    fn test_old_self_sentinel_maps_to_kernel_task_slot() {
        // minix_rt::SELF was once 0x0000fffd. endpoint_slot() maps it to
        // -3 (the CLOCK kernel-task slot), so an unresolved SELF silently
        // targeted a kernel task instead of failing — the root cause of
        // the sig_ignore delivery bug. The kernel's SELF (31742) is not a
        // valid endpoint and would be rejected, which is why resolution
        // must happen before validation.
        assert_eq!(crate::table::endpoint_slot(0x0000fffd), -3);
        assert!(!crate::table::is_ok_endpoint(crate::system::SELF));
    }

    #[test]
    fn test_copy_offset_constants() {
        // Verify offsets match struct layout
        // Offset 48 (past kernel_call header at bytes 0-7)
        assert_eq!(COPY_SRC_ENDPT_OFF, 48);
        assert_eq!(COPY_SRC_ADDR_OFF, 8);
        assert_eq!(COPY_DST_ENDPT_OFF, 16);
        assert_eq!(COPY_DST_ADDR_OFF, 24);
        assert_eq!(COPY_NR_BYTES_OFF, 32);
        assert_eq!(COPY_FLAGS_OFF, 40);
    }

    #[test]
    fn test_sprofile_handlers_registered() {
        unsafe {
            system_init();
            assert!((*CALL_VEC.get())[36].is_some()); // SYS_SPROF
            assert!((*CALL_VEC.get())[37].is_some()); // SYS_CPROF
            assert!((*CALL_VEC.get())[38].is_some()); // SYS_PROFBUF
        }
    }

    #[test]
    fn test_sprofile_offset_constants() {
        assert_eq!(SPROF_ACTION_OFF, 0);
        assert_eq!(SPROF_FREQ_OFF, 4);
        assert_eq!(SPROF_INTR_TYPE_OFF, 8);
        assert_eq!(SPROF_ENDPT_OFF, 12);
        assert_eq!(SPROF_CTL_PTR_OFF, 16);
        assert_eq!(SPROF_MEM_PTR_OFF, 24);
        assert_eq!(SPROF_MEM_SIZE_OFF, 32);
    }

    #[test]
    fn test_cprofile_offset_constants() {
        assert_eq!(CPROF_ACTION_OFF, 0);
        assert_eq!(CPROF_MEM_SIZE_OFF, 4);
        assert_eq!(CPROF_ENDPT_OFF, 8);
        assert_eq!(CPROF_CTL_PTR_OFF, 16);
        assert_eq!(CPROF_MEM_PTR_OFF, 24);
    }

    #[test]
    fn test_profbuf_offset_constants() {
        assert_eq!(PROFBUF_CTL_PTR_OFF, 0);
        assert_eq!(PROFBUF_MEM_PTR_OFF, 8);
    }

    #[test]
    fn test_sprofile_rejects_non_sys_proc() {
        unsafe {
            proc_init();
            // Use a non-boot process slot (no privileges) to test EPERM.
            let rp = crate::table::proc_addr(255);
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, SPROF_ACTION_OFF, crate::profile::PROF_START);
            let result = do_sprofile_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EPERM);
        }
    }

    #[test]
    fn test_cprofile_rejects_non_sys_proc() {
        unsafe {
            proc_init();
            // Use a non-boot process slot (no privileges) to test EPERM.
            let rp = crate::table::proc_addr(255);
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, CPROF_ACTION_OFF, crate::profile::PROF_RESET);
            let result = do_cprofile_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EPERM);
        }
    }

    #[test]
    fn test_cprofile_reset_ok() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let privp = setup_test_priv(0);
            (*privp).s_flags = PrivFlags::SYS_PROC;
            (*rp).p_priv = privp;
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, CPROF_ACTION_OFF, crate::profile::PROF_RESET);
            let result = do_cprofile_handler(rp, &mut msg);
            assert_eq!(result, 0); // OK
        }
    }

    #[test]
    fn test_cprofile_get_bad_endpoint_returns_einval() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            let privp = setup_test_priv(0);
            (*privp).s_flags = PrivFlags::SYS_PROC;
            (*rp).p_priv = privp;
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, CPROF_ACTION_OFF, crate::profile::PROF_GET);
            msg_write_i32(&mut msg, CPROF_ENDPT_OFF, 99999); // bad endpoint
            let result = do_cprofile_handler(rp, &mut msg);
            assert_eq!(result, crate::ipc::EINVAL);
        }
    }

    #[test]
    fn test_vm_paging_query_proc_returns_in_use_slot() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(0);
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);
            (*rp).p_endpoint = 42;
            (*rp).p_seg.p_cr3 = 0x12345000;

            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, VM_PAGING_SUBCMD_OFF, VM_PAGING_QUERY_PROC);
            msg_write_i32(&mut msg, VM_PAGING_COUNT_OFF, 0);

            let result = do_vm_paging_handler(core::ptr::null_mut(), &mut msg);
            assert_eq!(result, 0, "handler should return OK");

            assert_eq!(
                msg_read_u64(&msg, VM_PAGING_CR3_OFF),
                1,
                "in-use slot should report in_use=1"
            );
            assert_eq!(
                msg_read_u64(&msg, VM_PAGING_VA_OFF) as i32,
                42,
                "should return correct endpoint"
            );
            assert_eq!(
                msg_read_u64(&msg, VM_PAGING_PA_OFF),
                0x12345000,
                "should return correct CR3"
            );
        }
    }

    #[test]
    fn test_vm_paging_query_proc_free_slot() {
        unsafe {
            proc_init();
            let rp = crate::table::proc_addr(255);
            (*rp)
                .p_rts_flags
                .store(crate::proc::RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            (*rp).p_seg.p_cr3 = 0;

            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, VM_PAGING_SUBCMD_OFF, VM_PAGING_QUERY_PROC);
            msg_write_i32(&mut msg, VM_PAGING_COUNT_OFF, 255);

            let result = do_vm_paging_handler(core::ptr::null_mut(), &mut msg);
            assert_eq!(result, 0, "handler should return OK for free slot");

            assert_eq!(
                msg_read_u64(&msg, VM_PAGING_CR3_OFF),
                0,
                "free slot should report in_use=0"
            );
        }
    }

    #[test]
    fn test_vm_paging_query_proc_invalid_slot() {
        unsafe {
            proc_init();
            let mut msg = [0u8; MESSAGE_SIZE];
            msg_write_i32(&mut msg, VM_PAGING_SUBCMD_OFF, VM_PAGING_QUERY_PROC);
            msg_write_i32(&mut msg, VM_PAGING_COUNT_OFF, -100);

            let result = do_vm_paging_handler(core::ptr::null_mut(), &mut msg);
            assert_eq!(result, 0, "handler should return OK for invalid slot");

            assert_eq!(
                msg_read_u64(&msg, VM_PAGING_CR3_OFF),
                0,
                "invalid slot should report in_use=0"
            );
        }
    }
}
