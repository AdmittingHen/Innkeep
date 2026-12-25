// SPDX-License-Identifier: GPL-2.0-or-later
//
// A bare-metal ARM64 test of the MMU with a 47-bit upper address space,
// as Windows sets it up: T1SZ = 17 gives a 256-entry (2 KiB) level-0
// table, and Windows' TTBR1 points at one that is 2 KiB but not 4 KiB
// aligned. Prints "MMUTEST: ok" (or "MMUTEST: fault ...") on the PL011 and
// powers off. Build with tools/arm64/build-mmutest.sh.
	.section .text
	.globl _start
_start:
	b	start			// code0/code1
	.long	0
	.quad	0x80000			// text_offset
	.quad	_end - _start		// image_size
	.quad	0xA			// flags: LE, 4K pages, anywhere
	.quad	0, 0, 0
	.ascii	"ARM\x64"
	.long	0

start:
	adr	x0, vectors
	msr	vbar_el1, x0
	// Page tables: tables is 4 KiB aligned; the level-0 table for TTBR1
	// sits at tables + 0x800 on purpose.
	adr	x20, tables
	add	x21, x20, #0x800	// TTBR1 level 0 (256 entries)
	add	x22, x20, #0x1000	// TTBR1 level 1
	add	x23, x20, #0x2000	// TTBR0 level 1 (identity)
	// Identity: 0-1 GiB device, 1-2 GiB normal memory (1 GiB blocks).
	mov	x1, #0x401		// block, AF, attr 0 (device)
	str	x1, [x23]
	ldr	x1, =0x40000705		// block, AF, inner shareable, attr 1
	str	x1, [x23, #8]
	// Upper: 0xffff800000000000 + 1 GiB -> RAM at 0x40000000.
	orr	x1, x22, #3		// table
	str	x1, [x21]		// level-0 index 0
	ldr	x1, =0x40000705
	str	x1, [x22, #8]		// level-1 index 1
	dsb	sy
	ldr	x1, =0xFF00		// MAIR: attr0 device nGnRnE, attr1 normal WB
	msr	mair_el1, x1
	// TCR: T0SZ 25, T1SZ 17, 4K granules, inner/outer WB, inner shareable,
	// IPS 40 bits.
	ldr	x1, =((25) | (1 << 8) | (1 << 10) | (3 << 12) | (17 << 16) | (1 << 24) | (1 << 26) | (3 << 28) | (2 << 30) | (2 << 32))
	msr	tcr_el1, x1
	msr	ttbr0_el1, x23
	msr	ttbr1_el1, x21
	isb
	mrs	x1, sctlr_el1
	orr	x1, x1, #1		// M
	msr	sctlr_el1, x1
	isb
	// Read the marker through the upper mapping.
	adr	x2, marker
	ldr	x3, =0xffff800000000000	// + 0x4xxxxxxx: the upper alias
	add	x2, x2, x3
	ldr	x4, [x2]
	ldr	x5, =0x1122334455667788
	cmp	x4, x5
	b.ne	bad
	adr	x0, okmsg
	b	finish
bad:
	adr	x0, badmsg
finish:
	ldr	x1, =0x09000000
1:	ldrb	w2, [x0], #1
	cbz	w2, 2f
	strb	w2, [x1]
	b	1b
2:	ldr	x0, =0x84000008		// PSCI SYSTEM_OFF
	hvc	#0
	b	.

	.balign	2048
vectors:
	.rept	16
	adr	x0, excmsg
	b	finish
	.balign	128
	.endr

	.balign	8
marker:	.quad	0x1122334455667788
okmsg:	.asciz	"MMUTEST: ok\n"
excmsg:	.asciz	"MMUTEST: fault (exception)\n"
badmsg:	.asciz	"MMUTEST: fault (wrong data through the upper mapping)\n"
	.ltorg
	.balign	4096
tables:	.zero	0x3000
_end:
