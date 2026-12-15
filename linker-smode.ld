/* S-mode: Generic RISC-V 64-bit QEMU `virt` memory layout (OpenSBI loads kernel at 0x80200000) */
ENTRY(_start);

MEMORY
{
  /* Base RAM starts at 0x80000000; OpenSBI occupies 0x80000000..0x80200000 (2 MB).
     1790 MB base window fits inside `-m 2G` while leaving room at top of 2 GB for OpenSBI DTB.
     When QEMU is launched with `-m 8G`, High DRAM at 0x100000000..0x280000000 (6 GB) is
     auto-detected at boot for the 5.00 GB 16-shard Buffer Pool Cache. */
  RAM (rwx) : ORIGIN = 0x80200000, LENGTH = 1790M
}

SECTIONS
{
  .text : {
    *(.text.entry)
    *(.text.start)
    *(.text*)
  } > RAM

  .rodata : { *(.rodata*) } > RAM

  .data : { *(.data*) } > RAM

  .bss : {
    _bss_start = .;
    *(.bss*)
    *(COMMON)
    _bss_end = .;
  } > RAM

  /* Stack: 256 MB (32 MB per Hart x 8 Harts) */
  . = ALIGN(4096);
  . = 0x82000000;
  _stack_bottom = .;
  . = . + 0x10000000;
  _stack_top = .;

  /* Heap: ~1.45 GB (`0x92000000 .. 0xED000000`), fits inside `-m 2G` */
  . = ALIGN(4096);
  . = 0x92000000;
  _heap_start = .;
  . = . + 0x5B000000;
  _heap_end = .;
}
