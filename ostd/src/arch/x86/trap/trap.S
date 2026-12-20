/* SPDX-License-Identifier: MPL-2.0 OR MIT
 *
 * The original source code is from [trapframe-rs](https://github.com/rcore-os/trapframe-rs),
 * which is released under the following license:
 *
 * SPDX-License-Identifier: MIT
 *
 * Copyright (c) 2020 - 2024 Runji Wang
 *
 * We make the following new changes:
 * * Add the `trap_handler_table`.
 * * Adjust some symbol names.
 * * Disable alternate macro mode after using it.
 * * Report the RSP pushed by the CPU in the trap frame.
 *
 * These changes are released under the following license:
 *
 * SPDX-License-Identifier: MPL-2.0
 */

.equ NUM_INT, 256

.text
.code64

.altmacro # enable alternate macro mode to use "%i"

.macro DEF_HANDLER, i
_trap_handler_\i:
.if \i == 8 || (\i >= 10 && \i <= 14) || \i == 17
    # error code pushed by CPU
    push    \i          # interrupt vector
.else
    push    0           # fill in error code in TrapFrame
    push    \i          # interrupt vector
.endif
.if \i == 1 || \i == 2 || \i == 8 || \i == 18
    jmp     trap_ist
.else
    jmp     trap_common
.endif
.endm

_trap_handlers:
.set i, 0
.rept NUM_INT
    DEF_HANDLER %i
    .set i, i + 1
.endr

.rodata

.macro DEF_TABLE_ENTRY, i
    .quad _trap_handler_\i
.endm

.global trap_handler_table
trap_handler_table:
.set i, 0
.rept NUM_INT
    DEF_TABLE_ENTRY %i
    .set i, i + 1
.endr

.noaltmacro # disable alternate macro mode; otherwise, it may leak to other files

.text
.code64

# The trusted GS base and busy word sit above each IST's aligned top.
# Hardware reloads that top on reentry (Intel SDM vol. 3, Interrupt Stack Table).
# Check busy before saving registers: a nested frame may have overwritten the outer one.
trap_ist:
    bts qword ptr [rsp + 8*8], 0
    jc trap_ist_nested
    cld
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rdi
    push rsi
    push rdx
    push rcx
    push rbx
    push rax

    test byte ptr [rsp + 18*8], 3
    jnz trap_ist_user

    # CS cannot tell us whether SWAPGS has run. Install the trusted base and save the old one.
    # MSRs work without FSGSBASE and leave IA32_KERNEL_GS_BASE untouched.
    mov ecx, 0xc0000101      # IA32_GS_BASE
    rdmsr
    shl rdx, 32
    or rax, rdx
    mov r12, rax
    mov rax, [rsp + 22*8]
    mov rdx, rax
    shr rdx, 32
    wrmsr

    mov rdi, rsp             # TrapFrame; RSP is 16-byte aligned
    call trap_ist_handler

    mov rax, r12
    mov rdx, rax
    shr rdx, 32
    mov ecx, 0xc0000101
    wrmsr
    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15

    # Only single-step #DB returns. TF is clear and these stack accesses cannot fault.
    # An NMI uses its own IST.
    mov qword ptr [rsp + 8*8], 0
    add rsp, 16
    iretq

trap_ist_user:
    swapgs
    # An IST frame has no UserContext pointer above it; find that pointer through TSS.sp0.
    mov rbx, rsp
    mov rdi, gs:4
    mov rdi, [rdi]
    mov rsi, rbx
    mov ecx, 7               # rax through rbp
    rep movsq
    mov rax, [rbx + 20*8]    # user rsp
    stosq
    mov ecx, 8               # r8 through r15
    rep movsq
    mov rax, [rbx + 17*8]    # rip
    stosq
    mov rax, [rbx + 19*8]    # rflags
    stosq
    mov rax, [rbx + 15*8]    # trap_num
    stosq
    mov rax, [rbx + 16*8]    # error_code
    stosq

    # IRET onto the task stack before Rust to release NMI blocking.
    # All intervening accesses use mapped kernel memory.
    mov rsp, gs:4
    push {KERNEL_SS}
    push gs:4
    push 2                  # IF/TF/DF clear
    push {KERNEL_CS}
    lea rax, [rip + trap_ist_user_return]
    push rax
    mov qword ptr [rbx + 23*8], 0
    iretq

trap_ist_user_return:
    add rsp, 8              # discard UserContext pointer
    pop rbx
    pop rbp
    pop r12
    pop r13
    pop r14
    pop r15
    ret

trap_ist_nested:
    # This also catches NMIs unblocked by a nested exception's IRET.
    # The outer frame may be damaged, so neither Rust nor a return is safe.
    cli
    hlt
    jmp trap_ist_nested

trap_common:
    cld                     # clear DF before going to Rust to conform to x86-64 calling convention
    push rax
    mov ax, [rsp + 4*8]     # load cs
    and ax, 0x3             # test
    jz _trap_from_kernel    # continue trap

_trap_from_user:
    # kernel stack:
    # - ptr to UserContext
    # - ss
    # - rsp
    # - rflags
    # - cs
    # - rip
    # - error code
    # - trap num
    # - rax

    swapgs                  # swap in kernel gs
    mov rax, [rsp + 6*8]    # rax = user rsp
    mov gs:12, rax          # store user rsp -> scratch at TSS.sp1

    mov rsp, [rsp + 8*8]    # load rsp <- UserContext
    add rsp, 20*8           # rsp -> top of UserContext
    mov rax, gs:4           # rax = kernel stack

    # push trap_num, error_code
    push [rax - 6*8]        # push error_code
    push [rax - 7*8]        # push trap_num
    # push general registers
    push [rax - 3*8]        # push rflags
    push [rax - 5*8]        # push rip
    mov rax, [rax - 8*8]    # pop rax
.extern trap_syscall_entry
    jmp trap_syscall_entry

_trap_from_kernel:
    # kernel stack:
    # - ss
    # - rsp                 # ss:rsp is unconditionally pushed in 64-bit mode
    # - rflags
    # - cs
    # - rip
    # - error code
    # - trap num
    # - rax

    pop rax
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rdi
    push rsi
    push rdx
    push rcx
    push rbx
    push rax

    mov rdi, rsp
    call trap_handler

    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15

    # skip trap_num, error_code
    add rsp, 16

    iretq
