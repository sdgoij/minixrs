// AP startup trampoline, linked and copied at physical 0x8000.
//
// A SIPI starts an application processor at CS = vector << 8, IP = 0, so the
// BSP copies this blob to 0x8000 (SIPI vector 0x08) and execution begins at
// physical 0x8000. The blob walks 16-bit real mode, 32-bit protected mode, then
// 64-bit long mode, loads the per-CPU GDT the BSP published in the mailbox, and
// jumps to the 64-bit kernel entry with rdi = cpu_index (System V first
// argument). Linking at 0x8000 makes every absolute address below 0x10000 the
// physical address, so no relocation is computed by hand at runtime.
//
// The mailbox lives at 0x8000 + 0x0F00 and is written by the BSP; it is not
// part of this binary. See `.notes/smp.md` 5.1.

.intel_syntax noprefix

.section .text, "ax"
.code16

.global ap_tramp_start
ap_tramp_start:
    cli
    // Zero DS/ES/SS so absolute operands use the linked (physical) address.
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax

    // Load the temporary GDT that lives in this blob.
    lgdt [gdt_desc]

    // Enter protected mode. The far jump below loads the 32-bit code selector.
    mov eax, cr0
    or eax, 1
    mov cr0, eax

    // Far jump to selector 0x08 (32-bit code, base 0). A 16-bit offset is
    // enough because the whole blob is below 0x10000; the CPU lands with
    // EIP = pm32_entry.
    .byte 0xEA
    .word pm32_entry
    .word 0x08

.code32
pm32_entry:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax

    // PAE is a prerequisite for long mode.
    mov eax, cr4
    or eax, 0x20
    mov cr4, eax

    // Boot page tables from the mailbox: the low 32 bits of cr3.
    mov edx, 0x0F00 + 0x8000
    mov eax, [edx + 0x08]
    mov cr3, eax

    // EFER.SCE | EFER.LME | EFER.NXE (0x1 | 0x100 | 0x800).
    mov ecx, 0xC0000080
    rdmsr
    or eax, 0x00000901
    wrmsr

    // Enable paging, which activates long mode while LME is set.
    mov eax, cr0
    or eax, 0x80000001
    mov cr0, eax

    // Far jump to selector 0x18 (64-bit code, L = 1).
    .byte 0xEA
    .long pm64_entry
    .word 0x18

.code64
pm64_entry:
    mov ax, 0x20
    mov ds, ax
    mov es, ax
    mov ss, ax

    // Enable SSE: CR4.OSFXSR | CR4.OSXMMEXCPT.
    mov rax, cr4
    or eax, 0x600
    mov cr4, rax

    // CR0.MP set, CR0.EM and CR0.TS clear.
    mov rax, cr0
    or eax, 0x2
    and eax, 0xFFFFFFF3
    mov cr0, rax

    // Mailbox base (physical equals linear under the identity map).
    mov rbx, 0x0F00 + 0x8000

    // Kernel stack from the mailbox.
    mov rsp, [rbx + 0x10]

    // Load the real per-CPU GDT the BSP published: a 10-byte GDTR built on the
    // stack. The real GDT has 16 entries, so its limit is 0x7F.
    sub rsp, 16
    mov word ptr [rsp], 0x7F
    mov rax, [rbx + 0x20]
    mov qword ptr [rsp + 2], rax
    lgdt [rsp]
    add rsp, 16

    // rdi = cpu_index, zero-extended, for the System V first argument.
    mov edi, [rbx + 0x04]

    // Jump to the kernel entry with CS = selector 0x08 in the real GDT.
    mov rax, [rbx + 0x18]
    push 0x08
    push rax
    retfq

// Temporary GDT: null; 32-bit code; 32-bit data; 64-bit code; 64-bit data.
// The 32-bit stage needs D = 1, L = 0 (L is invalid outside long mode), and the
// 64-bit stage switches to the L = 1 descriptor only after paging is on.
.balign 8
gdt_table:
    .quad 0x0000000000000000
    .quad 0x00CF9A000000FFFF
    .quad 0x00CF92000000FFFF
    .quad 0x00AF9A0000000000
    .quad 0x00CF92000000FFFF
gdt_table_end:

gdt_desc:
    .word gdt_table_end - gdt_table - 1
    .long gdt_table

.global ap_tramp_end
ap_tramp_end:
