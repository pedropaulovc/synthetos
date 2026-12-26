# Multiboot2 entry (32-bit), AP trampoline (16-bit), exception stubs and the VM-exit stub.
.section .multiboot2, "a"
.balign 8
mb2_start:
    .long 0xE85250D6
    .long 0
    .long mb2_end - mb2_start
    .long 0x100000000 - (0xE85250D6 + (mb2_end - mb2_start))
    .short 0, 0
    .long 8
mb2_end:

# Progress marks for a machine that dies before the console is up. COM1 as the firmware or GRUB left it.
.macro mark code
    movl $100000, %ecx              # wait for room, but never forever
8:  movw $0x3FD, %dx
    inb %dx, %al
    testb $0x20, %al
    jnz 9f
    loop 8b
9:  movw $0x3F8, %dx
    movb $\code, %al
    outb %al, %dx
.endm

.section .text.boot, "ax"
.code32
.global _start
_start:
    cli
    cld
    movl %ebx, %edi
    movl %eax, %esi
    movl $boot_stack_top, %esp
    mark 0x31

    # Identity-map the first 4 GiB with 2 MiB pages.
    movl $boot_pds, %ebx
    movl $0x83, %eax
    movl $2048, %ecx
1:  movl %eax, (%ebx)
    movl $0, 4(%ebx)
    addl $0x200000, %eax
    addl $8, %ebx
    loop 1b
    movl $boot_pdpt, %ebx
    movl $boot_pds + 3, %eax
    movl $4, %ecx
2:  movl %eax, (%ebx)
    addl $0x1000, %eax
    addl $8, %ebx
    loop 2b
    movl $boot_pdpt + 3, boot_pml4

    mark 0x32
    call enter_long_mode
    mark 0x33
    lgdtl boot_gdtr
    ljmpl $0x08, $bsp_long

enter_long_mode:
    movl %cr4, %eax
    orl $0x20, %eax
    movl %eax, %cr4
    movl $boot_pml4, %eax
    movl %eax, %cr3
    movl $0xC0000080, %ecx
    rdmsr
    orl $0x900, %eax
    wrmsr
    movl %cr0, %eax
    andl $0x9FFFFFFF, %eax          # caching on: SIPI leaves CD and NW set
    orl $0x80010033, %eax           # PG WP NE ET MP PE
    movl %eax, %cr0
    ret

.code64
bsp_long:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movw %ax, %fs
    movw %ax, %gs
    movl %edi, %edi
    movl %esi, %esi
    mark 0x34
    movq $boot_stack_top, %rsp
    xorl %ebp, %ebp
    call bsp_main
    ud2

# Copied to 0x8000 before the startup IPIs.
.section .rodata.trampoline, "a"
.code16
.global trampoline_start, trampoline_end
trampoline_start:
    cli
    cld
    xorw %ax, %ax
    movw %ax, %ds
    lgdtl (trampoline_gdtr - trampoline_start + 0x8000)
    movl %cr0, %eax
    orl $1, %eax
    movl %eax, %cr0
    ljmpl $0x18, $(ap_protected - trampoline_start + 0x8000)
.code32
ap_protected:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movl ap_boot_stack, %esp
    movl $enter_long_mode, %eax
    call *%eax
    ljmpl $0x08, $(ap_long - trampoline_start + 0x8000)
.code64
ap_long:
    movq ap_boot_stack, %rsp
    movq ap_boot_core, %rdi
    xorl %ebp, %ebp
    movabsq $ap_main, %rax
    call *%rax
    ud2
.balign 8
trampoline_gdtr:
    .short 31
    .long boot_gdt
trampoline_end:

.section .rodata, "a"
.balign 16
boot_gdt:
    .quad 0
    .quad 0x00AF9B000000FFFF        # 0x08 64-bit code
    .quad 0x00CF93000000FFFF        # 0x10 data
    .quad 0x00CF9B000000FFFF        # 0x18 32-bit code
boot_gdtr:
    .short 31
    .quad boot_gdt

.section .data
.balign 8
.global ap_boot_stack, ap_boot_core
ap_boot_stack: .quad 0
ap_boot_core:  .quad 0

.section .bss
.balign 4096
.global boot_pml4
boot_pml4: .skip 4096
boot_pdpt: .skip 4096
boot_pds:  .skip 16384
boot_stack: .skip 65536
boot_stack_top:

.section .text, "ax"
.code64
.macro exception vector
    .balign 16
    .if !((\vector == 8) || (\vector >= 10 && \vector <= 14) || (\vector == 17) || (\vector == 21) || (\vector == 29) || (\vector == 30))
        pushq $0
    .endif
    pushq $\vector
    jmp exception_common
.endm
.balign 16
.global exception_stubs
exception_stubs:
.irp vector, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    exception \vector
.endr

.macro push_all
    pushq %rax
    pushq %rcx
    pushq %rdx
    pushq %rbx
    pushq %rbp
    pushq %rsi
    pushq %rdi
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
.endm
.macro pop_all
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rdi
    popq %rsi
    popq %rbp
    popq %rbx
    popq %rdx
    popq %rcx
    popq %rax
.endm

exception_common:
    push_all
    movq %rsp, %rdi
    call host_exception
    pop_all
    addq $16, %rsp
    iretq

# On exit RSP is HOST_RSP, which points at this core's index.
.global vm_exit_stub
vm_exit_stub:
    push_all
    movq %rsp, %rdi
    call vm_exit_handler
    pop_all
    vmresume
    jmp vm_resume_failed            # not call: RSP is already aligned for a function entry

# launch(guest_rdi)
.global vm_launch
vm_launch:
    vmlaunch
    jmp vm_launch_failed

# await_next_partition(core, stack)
.global await_next_partition
await_next_partition:
    movq %rsi, %rsp
    xorl %ebp, %ebp
    call partition_loop
    ud2
