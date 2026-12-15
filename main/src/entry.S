/* Generic RISC-V 64-bit S-mode entry for QEMU `virt` (OpenSBI direct `-kernel` boot) */

.macro PUTC char
    li   t1, \char
88:
    lbu  t2, 5(t0)
    andi t2, t2, 0x20
    beqz t2, 88b
    sb   t1, 0(t0)
.endm

.macro PUT_T1
88:
    lbu  t2, 5(t0)
    andi t2, t2, 0x20
    beqz t2, 88b
    sb   t1, 0(t0)
.endm

.section .text.entry
    .global _start
    .global _start_secondary

_start:
    # OpenSBI enters here on the lottery boot hart with:
    #   a0 = physical boot hart ID (0..7)
    #   a1 = FDT / DTB physical pointer
    # Assign Logical Hart 1 (Maint+Net) to the boot hart, preserving the 8-hart architecture.
    mv   s0, a0          # physical boot hart ID
    mv   s1, a1          # DTB pointer
    li   tp, 1           # Logical Hart 1 = Maint+Net (boot hart)
    j    .Lentry_common

_start_secondary:
    # OpenSBI HSM `sbi_hsm_hart_start(phys_id, _start_secondary, logical_id)` enters here with:
    #   a0 = physical hart ID
    #   a1 = opaque = assigned logical hart ID (0, 2, 3, 4, 5, 6, 7)
    mv   s0, a0          # physical hart ID
    mv   s1, a1          # logical hart ID
    li   t0, 7
    and  tp, a1, t0

.Lentry_common:
    # Write 1 to SECONDARY_HART_WAKE[tp] using AMO
    la   t0, SECONDARY_HART_WAKE
    slli t1, tp, 2
    add  t0, t0, t1
    li   t2, 1
    .option push
    .option arch, +a
    amoswap.w.rl zero, t2, 0(t0)
    .option pop
    fence rw, rw

    # Disable S-mode interrupts
    csrw sie, zero

    # Install early trap vector immediately
    la   t0, early_trap
    csrw stvec, t0

    # Enable FS (bits 14:13) and VS (bits 10:9) in sstatus
    li   t0, (3 << 13) | (3 << 9)
    csrs sstatus, t0

    # Set up per-hart stack: _stack_top - (logical_hart_id * 32 MB)
    la   sp, _stack_top
    li   t0, 25          # 1 << 25 = 32 MB
    sll  t1, tp, t0
    sub  sp, sp, t1

    # Call rust_main(logical_hart_id, dtb_or_opaque, phys_hart_id)
    mv   a0, tp
    mv   a1, s1
    mv   a2, s0
    call rust_main

    # If rust_main ever returns, park the hart
park:
    wfi
    j park

.align 4
early_trap:
    # Direct MMIO to QEMU `virt` NS16550A UART at 0x10000000
    lui  t0, 0x10000

    # Print 'T'
    PUTC 0x54

    # Print logical hart ID
    mv   t1, tp
    addi t1, t1, 0x30
    PUT_T1

    # Print ':'
    PUTC 0x3a

    # Print scause in hex
    csrr s2, scause
    li   s3, 60
4:
    srl  t1, s2, s3
    andi t1, t1, 0xf
    li   t5, 10
    blt  t1, t5, 5f
    addi t1, t1, 0x37
    j    6f
5:
    addi t1, t1, 0x30
6:
    PUT_T1

    addi s3, s3, -4
    bgez s3, 4b

    # Print '-'
    PUTC 0x2d

    # Print sepc in hex
    csrr s2, sepc
    li   s3, 60
9:
    srl  t1, s2, s3
    andi t1, t1, 0xf
    li   t5, 10
    blt  t1, t5, 10f
    addi t1, t1, 0x37
    j    11f
10:
    addi t1, t1, 0x30
11:
    PUT_T1

    addi s3, s3, -4
    bgez s3, 9b

    # Print newline
    PUTC 0x0a

early_trap_loop:
    wfi
    j    early_trap_loop
