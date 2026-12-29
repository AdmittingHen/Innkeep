// SPDX-License-Identifier: GPL-2.0-or-later
//
// A random-instruction differential test. It makes pseudo-random
// instruction words from the register-only encoding classes (data
// processing with immediates and registers, and all of FP/SIMD), runs each
// once on random register contents (general, vector, NZCV, and sometimes
// unusual FPCR settings), and prints one line per instruction:
//
//     <word> <hash of every register, NZCV and FPSR after it> [U if it was UNDEFINED]
//
// The same binary under QEMU's user-mode emulator and on Innkeep must print
// the same lines (tools/arm64/insnfuzz-diff.py compares them, ignoring
// instructions only one side has). Built like cputest.c:
//
//     insnfuzz [count] [seed] [n]
//
// With n, instruction n's registers are printed in full too (to see what
// differs).
//
// Registers x28-x30 and sp are the harness's, so the random register fields
// stay in x0-x27 (and the immediates that share those bits lose a few
// values).

typedef unsigned long u64;
typedef unsigned int u32;

static u64 state;
static u64 rnd(void) {
    state ^= state << 13; state ^= state >> 7; state ^= state << 17;
    return state;
}

struct regs {
    u64 x[28];
    u64 nzcv;
    u64 fpcr;
    u64 fpsr;
    u64 pad;
    unsigned char v[32][16];
};

// run(regs, code): loads everything from regs, calls code (one
// instruction, then ret), and stores everything back.
void run(struct regs *r, void *code);
__asm__(
    ".text\n.global run\n.type run, %function\nrun:\n"
    "stp x29, x30, [sp, #-160]!\n"
    "stp x19, x20, [sp, #16]\nstp x21, x22, [sp, #32]\nstp x23, x24, [sp, #48]\n"
    "stp x25, x26, [sp, #64]\nstp x27, x28, [sp, #80]\n"
    "stp d8, d9, [sp, #96]\nstp d10, d11, [sp, #112]\nstp d12, d13, [sp, #128]\nstp d14, d15, [sp, #144]\n"
    "mov x29, x0\nmov x28, x1\n"
    "ldr x0, [x29, #224]\nmsr nzcv, x0\n"
    "ldr x0, [x29, #232]\nmsr fpcr, x0\nmsr fpsr, xzr\n"
    "add x0, x29, #256\n"
    "ldp q0, q1, [x0, #0]\nldp q2, q3, [x0, #32]\nldp q4, q5, [x0, #64]\nldp q6, q7, [x0, #96]\n"
    "ldp q8, q9, [x0, #128]\nldp q10, q11, [x0, #160]\nldp q12, q13, [x0, #192]\nldp q14, q15, [x0, #224]\n"
    "ldp q16, q17, [x0, #256]\nldp q18, q19, [x0, #288]\nldp q20, q21, [x0, #320]\nldp q22, q23, [x0, #352]\n"
    "ldp q24, q25, [x0, #384]\nldp q26, q27, [x0, #416]\nldp q28, q29, [x0, #448]\nldp q30, q31, [x0, #480]\n"
    "ldp x0, x1, [x29, #0]\nldp x2, x3, [x29, #16]\nldp x4, x5, [x29, #32]\nldp x6, x7, [x29, #48]\n"
    "ldp x8, x9, [x29, #64]\nldp x10, x11, [x29, #80]\nldp x12, x13, [x29, #96]\nldp x14, x15, [x29, #112]\n"
    "ldp x16, x17, [x29, #128]\nldp x18, x19, [x29, #144]\nldp x20, x21, [x29, #160]\nldp x22, x23, [x29, #176]\n"
    "ldp x24, x25, [x29, #192]\nldp x26, x27, [x29, #208]\n"
    "blr x28\n"
    "stp x0, x1, [x29, #0]\nstp x2, x3, [x29, #16]\nstp x4, x5, [x29, #32]\nstp x6, x7, [x29, #48]\n"
    "stp x8, x9, [x29, #64]\nstp x10, x11, [x29, #80]\nstp x12, x13, [x29, #96]\nstp x14, x15, [x29, #112]\n"
    "stp x16, x17, [x29, #128]\nstp x18, x19, [x29, #144]\nstp x20, x21, [x29, #160]\nstp x22, x23, [x29, #176]\n"
    "stp x24, x25, [x29, #192]\nstp x26, x27, [x29, #208]\n"
    "mrs x0, nzcv\nstr x0, [x29, #224]\nmrs x0, fpsr\nstr x0, [x29, #240]\nmsr fpcr, xzr\n"
    "add x0, x29, #256\n"
    "stp q0, q1, [x0, #0]\nstp q2, q3, [x0, #32]\nstp q4, q5, [x0, #64]\nstp q6, q7, [x0, #96]\n"
    "stp q8, q9, [x0, #128]\nstp q10, q11, [x0, #160]\nstp q12, q13, [x0, #192]\nstp q14, q15, [x0, #224]\n"
    "stp q16, q17, [x0, #256]\nstp q18, q19, [x0, #288]\nstp q20, q21, [x0, #320]\nstp q22, q23, [x0, #352]\n"
    "stp q24, q25, [x0, #384]\nstp q26, q27, [x0, #416]\nstp q28, q29, [x0, #448]\nstp q30, q31, [x0, #480]\n"
    "ldp x19, x20, [sp, #16]\nldp x21, x22, [sp, #32]\nldp x23, x24, [sp, #48]\n"
    "ldp x25, x26, [sp, #64]\nldp x27, x28, [sp, #80]\n"
    "ldp d8, d9, [sp, #96]\nldp d10, d11, [sp, #112]\nldp d12, d13, [sp, #128]\nldp d14, d15, [sp, #144]\n"
    "ldp x29, x30, [sp], #160\nret\n");

static volatile int undefined;
static u32 *code;

// SIGILL: note it, and carry on at the ret after the instruction.
static void on_sigill(int sig, void *info, void *uc_) {
    (void)sig; (void)info;
    // ucontext: uc_flags(8) uc_link(8) uc_stack(24) uc_sigmask(128) pad to
    // 16, then mcontext: fault_address(8) regs[31] sp pc.
    unsigned char *uc = uc_;
    u64 *mc = (u64 *)(uc + 176);
    mc[1 + 31 + 1] = (u64)(code + 1);
    undefined = 1;
}

struct ksigaction {
    void *handler;
    unsigned long flags;
    void *restorer;
    unsigned long mask;
};

void insnfuzz_restorer(void);
__asm__(".text\n.global insnfuzz_restorer\ninsnfuzz_restorer:\nmov x8, #139\nsvc #0\n");

static u32 field_reg(u32 w, int lo) {
    u32 r = (w >> lo) & 31;
    if (r >= 28) r = (u32)(rnd() % 28);
    return (w & ~(31u << lo)) | (r << lo);
}

static u32 make(void) {
    u32 w = (u32)rnd();
    switch (rnd() % 8) {
    case 0: case 1:
        // Data processing, immediate (100x xxxx): not ADR/ADRP.
        w = (w & ~(7u << 26)) | (4u << 26);
        if (((w >> 23) & 7) < 2) w |= 2u << 23;
        break;
    case 2: case 3:
        // Data processing, register (x101).
        w = (w & ~(7u << 25)) | (5u << 25);
        break;
    default:
        // SIMD and floating point (x111).
        w = (w & ~(7u << 25)) | (7u << 25);
        break;
    }
    w = field_reg(w, 0);
    w = field_reg(w, 5);
    w = field_reg(w, 16);
    w = field_reg(w, 10);
    return w;
}

static u64 hash;
static void mix(u64 v) { hash = (hash ^ v) * 0x100000001B3ul; hash ^= hash >> 29; }

static void hex(u64 v, int digits) {
    char b[16];
    for (int i = 0; i < digits; i++) b[i] = "0123456789abcdef"[(v >> (4 * (digits - 1 - i))) & 15];
    write(1, b, digits);
}

static u64 parse(const char *s, u64 dflt) {
    if (!s) return dflt;
    u64 v = 0;
    while (*s >= '0' && *s <= '9') v = v * 10 + (u64)(*s++ - '0');
    return v;
}

int main(int argc, char **argv) {
#ifndef COUNT
#define COUNT 20000
#endif
#ifndef SEED
#define SEED 1
#endif
    u64 count = parse(argc > 1 ? argv[1] : 0, COUNT);
    state = parse(argc > 2 ? argv[2] : 0, SEED) * 0x9E3779B97F4A7C15ul | 1;
#ifndef DETAIL
#define DETAIL ~0ul
#endif
    u64 detail = parse(argc > 3 ? argv[3] : 0, DETAIL);
    code = mmap(0, 4096, 7, 0x22, -1, 0);
    struct ksigaction sa = {(void *)on_sigill, 0x4 | 0x04000000 | 0x40000000, (void *)insnfuzz_restorer, 0};
    my_syscall4(134, 4, &sa, 0, 8);
    static struct regs r;
    for (u64 n = 0; n < count; n++) {
        u32 w = make();
        code[0] = w;
        code[1] = 0xd65f03c0; // ret
        __builtin___clear_cache((char *)code, (char *)(code + 2));
        for (int i = 0; i < 28; i++) {
            u64 v = rnd();
            switch (rnd() % 8) {
            case 0: v &= 0xFF; break;
            case 1: v = (u64)(int)v; break;
            case 2: v = 0x8000000000000000ul >> (v & 63); break;
            }
            r.x[i] = v;
        }
        for (int i = 0; i < 32; i++)
            for (int j = 0; j < 16; j += 8) {
                u64 v = rnd();
                switch (rnd() % 10) {
                // Ordinary doubles and floats, zeros, infinities, NaNs.
                case 0: v = 0x3FF0000000000000ul | (v & 0x800FFFFFFFFFFFFFul); break;
                case 1: v = 0x3F8000003F800000ul | (v & 0x807FFFFF807FFFFFul); break;
                case 2: v &= 0x8000000080000000ul; break;
                case 3: v = 0x7FF0000000000000ul | (v & 0x8000000000000000ul); break;
                case 4: v = 0x7FC000007F800000ul | (v & 0x003FFFFF0000FFFFul); break;
                case 5: v &= 0x000FFFFF000FFFFFul; break; // subnormals
                }
                for (int k = 0; k < 8; k++) r.v[i][j + k] = (unsigned char)(v >> (8 * k));
            }
        r.nzcv = rnd() & 0xF0000000ul;
        // Mostly the default FPCR; sometimes another rounding mode, flush
        // to zero, default NaN or half-precision flush.
        r.fpcr = (rnd() % 4 == 0) ? (rnd() & 0x07C80000ul) : 0;
        r.fpsr = 0;
        undefined = 0;
        static struct regs before;
        before = r;
        run(&r, code);
        if (n == detail) {
            write(1, "fpcr ", 5); hex(before.fpcr, 8); write(1, " insn ", 6); hex(w, 8); write(1, " nzcv ", 6); hex(before.nzcv, 8);
            write(1, " -> ", 4); hex(r.nzcv, 8); write(1, " fpsr ", 6); hex(r.fpsr, 8); write(1, "\n", 1);
            for (int i = 0; i < 28; i++) {
                write(1, "x", 1); hex(i, 2); write(1, " ", 1); hex(before.x[i], 16);
                write(1, " -> ", 4); hex(r.x[i], 16); write(1, "\n", 1);
            }
            for (int i = 0; i < 32; i++) {
                u64 b0 = 0, b1 = 0, a0 = 0, a1 = 0;
                for (int k = 0; k < 8; k++) {
                    b0 |= (u64)before.v[i][k] << (8 * k); b1 |= (u64)before.v[i][8 + k] << (8 * k);
                    a0 |= (u64)r.v[i][k] << (8 * k); a1 |= (u64)r.v[i][8 + k] << (8 * k);
                }
                write(1, "v", 1); hex(i, 2); write(1, " ", 1); hex(b1, 16); hex(b0, 16);
                write(1, " -> ", 4); hex(a1, 16); hex(a0, 16); write(1, "\n", 1);
            }
        }
        hash = 0;
        for (int i = 0; i < 28; i++) mix(r.x[i]);
        for (int i = 0; i < 32; i++)
            for (int j = 0; j < 16; j += 8) {
                u64 v = 0;
                for (int k = 0; k < 8; k++) v |= (u64)r.v[i][j + k] << (8 * k);
                mix(v);
            }
        mix(r.nzcv);
        mix(r.fpsr & 0x0800009Ful);
        hex(w, 8);
        write(1, " ", 1);
        hex(undefined ? 0 : hash, 16);
        write(1, undefined ? " U\n" : "\n", undefined ? 3 : 1);
    }
    write(1, "INSNFUZZ: done\n", 15);
    return 0;
}
