// SPDX-License-Identifier: GPL-2.0-or-later
//
// A differential CPU test: runs many integer operations on pseudo-random
// inputs and prints a checksum per group. CI runs the same binary under
// QEMU's user-mode emulator and on Innkeep's ARM64 CPU; the lines must
// match. Built like init.c (nolibc), with -O2 -mno-outline-atomics.

typedef unsigned long u64;
typedef long i64;
typedef unsigned int u32;
typedef int i32;
typedef unsigned __int128 u128;
typedef __int128 i128;

static u64 state = 0x9E3779B97F4A7C15ul;
static u64 rnd(void) {
    state ^= state << 13; state ^= state >> 7; state ^= state << 17;
    return state;
}

static u64 h;
static void mix(u64 v) { h = (h ^ v) * 0x100000001B3ul; h ^= h >> 29; }

static void hex(const char *label, u64 v) {
    char b[17];
    for (int i = 0; i < 16; i++) b[i] = "0123456789abcdef"[(v >> (60 - 4 * i)) & 15];
    b[16] = 0;
    write(1, label, strlen(label));
    write(1, b, 16);
    write(1, "\n", 1);
}

// noinline keeps the compiler from folding the work away.
__attribute__((noinline)) static u64 arith(u64 a, u64 b) {
    u64 r = 0;
    r += a * b; r ^= a + (b << 3); r -= (a >> 5) | (b << 59);
    r += (i64)a >> (b & 63); r ^= a << (b & 63); r += a >> (b & 63);
    r += (u32)a * (u32)b; r ^= (i32)a / ((i32)b | 1); r += (u32)a % ((u32)b | 1);
    r ^= a / (b | 1); r += (i64)a / ((i64)b | 1) ; r ^= (i64)a % ((i64)b | 3);
    r += (u64)(((u128)a * b) >> 64); r ^= (u64)(((i128)(i64)a * (i64)b) >> 64);
    r += (i64)(i32)a * (i64)(i32)b; r ^= (u64)(u32)a * (u32)b;
    r += __builtin_clzl(a | 1) + __builtin_ctzl(b | 1) + __builtin_clrsbl(a);
    r ^= __builtin_bswap64(a) + __builtin_bswap32((u32)b) + __builtin_bswap16((unsigned short)a);
    r += (a > b) + ((i64)a > (i64)b) * 2 + (a == b) * 4 + ((i32)a < (i32)b) * 8;
    r ^= a > b ? a - b : b - a;
    r += (a & 0xFF00FF00FF00FF00ul) | (b & 0x00FF00FF00FF00FFul);
    r ^= ~a & b; r += a | ~b; r ^= (a ^ ~b);
    r += (a << 17) | (a >> 47); r ^= (u32)((u32)b << 7 | (u32)b >> 25);
    r += (signed char)a + (short)b + (unsigned char)(a >> 8) + (unsigned short)(b >> 16);
    r ^= (a & 0xFFF) << 20 | ((b >> 12) & 0xFF);
    return r;
}

// Add/subtract with carry (and their flags), bit reverse, count leading
// sign bits: asm, so the compiler can't pick other instructions.
__attribute__((noinline)) static u64 carry_ops(u64 a, u64 b) {
    u64 x, y, f, g, r = 0;
    __asm__ volatile("adds %0, %4, %5\n\tadcs %1, %4, %5\n\tmrs %2, nzcv\n\t"
                     "sbcs %0, %0, %1\n\tadc %1, %1, %0\n\tmrs %3, nzcv\n\t"
                     "sbc %0, %0, %4"
                     : "=&r"(x), "=&r"(y), "=&r"(f), "=&r"(g) : "r"(a), "r"(b) : "cc");
    r ^= x * 3 + y + (f << 2) + g;
    __asm__ volatile("cmp %2, %3\n\tadcs %0, %2, %3\n\tmrs %1, nzcv"
                     : "=&r"(x), "=&r"(f) : "r"(a), "r"(b) : "cc");
    r += x ^ f;
    __asm__ volatile("cmp %w2, %w3\n\tsbcs %w0, %w2, %w3\n\tmrs %1, nzcv"
                     : "=&r"(x), "=&r"(f) : "r"(a), "r"(b) : "cc");
    r ^= x + (f << 1);
    __asm__ volatile("cmn %w2, %w3\n\tadcs %w0, %w2, %w3\n\tngcs %1, %2\n\tmrs %1, nzcv\n\t"
                     "adc %w0, %w0, wzr"
                     : "=&r"(x), "=&r"(g) : "r"(a), "r"(b) : "cc");
    r += x * 5 + g;
    __asm__ volatile("rbit %0, %2\n\trbit %w1, %w3" : "=&r"(x), "=&r"(y) : "r"(a), "r"(b));
    r ^= x + y * 7;
    __asm__ volatile("cls %0, %2\n\tcls %w1, %w3" : "=&r"(x), "=&r"(y) : "r"(a), "r"(b));
    r += x * 11 + y;
    __asm__ volatile("cls %0, xzr\n\tcls %w1, %w2" : "=&r"(x), "=&r"(y) : "r"(~0ul));
    r ^= x + y;
    return r;
}

// Bitfield insert and extract-and-insert, 64- and 32-bit.
__attribute__((noinline)) static u64 bfm_ops(u64 a, u64 b) {
    u64 x = a, y = a, z = b, w = b, v = a, u = b;
    __asm__ volatile("bfi %0, %6, #5, #17\n\tbfxil %1, %6, #13, #29\n\t"
                     "bfi %w2, %w7, #3, #7\n\tbfxil %w3, %w7, #20, #12\n\t"
                     "bfi %4, %7, #60, #4\n\tbfi %5, xzr, #8, #8"
                     : "+r"(x), "+r"(y), "+r"(z), "+r"(w), "+r"(v), "+r"(u) : "r"(b), "r"(a));
    u64 t = a;
    __asm__ volatile("bfxil %0, %1, #0, #64" : "+r"(t) : "r"(b));
    return x ^ (y * 3) ^ (z * 5) ^ (w * 7) ^ (v * 11) ^ (u * 13) ^ (t * 17);
}

__attribute__((noinline)) static u64 bitfields(u64 a, u64 b) {
    struct { u64 x : 13, y : 7, z : 31, w : 13; } s;
    s.x = a; s.y = b; s.z = a >> 13; s.w = b >> 40;
    u64 r = s.x + s.y * 3 + s.z * 5 + s.w * 7;
    struct { i64 x : 11, y : 21; } t;
    t.x = a; t.y = b;
    r ^= (u64)(t.x * 3 + t.y);
    r += (a >> 3) & 0x1F; r ^= ((i64)(a << 7)) >> 50;
    return r;
}

__attribute__((noinline)) static u64 overflow(u64 a, u64 b) {
    u64 s; i64 t; u32 w;
    u64 r = __builtin_add_overflow(a, b, &s); r = r * 3 + s;
    r += __builtin_sub_overflow((i64)a, (i64)b, &t); r ^= (u64)t;
    r += __builtin_mul_overflow((u32)a, (u32)b, &w); r ^= w;
    r += __builtin_add_overflow((i32)a, (i32)b, (i32 *)&w); r ^= w;
    return r;
}

// Loads from a literal pool, CLREX (a store-exclusive after it fails),
// DC ZVA (zeroes one aligned block of DCZID's size) and ISB.
__attribute__((noinline)) static u64 system_ops(u64 seed) {
    u64 x, y, z, r = 0;
    __asm__ volatile("ldr %0, 1f\n\tldr %w1, 2f\n\tldrsw %2, 2f\n\tb 3f\n\t"
                     ".balign 8\n1: .quad 0x1122334455667788\n2: .word 0x89abcdef\n\t.word 0\n3:"
                     : "=r"(x), "=r"(y), "=r"(z));
    r ^= x + y * 3 + z * 5;
    static volatile u64 word;
    u64 status, v;
    word = seed;
    __asm__ volatile("ldxr %0, [%2]\n\tclrex\n\tstxr %w1, %0, [%2]"
                     : "=&r"(v), "=&r"(status) : "r"(&word) : "memory");
    r += status * 7 + v;
    __asm__ volatile("ldxr %0, [%2]\n\tstxr %w1, %0, [%2]"
                     : "=&r"(v), "=&r"(status) : "r"(&word) : "memory");
    r ^= status;
    // 128-bit atomic add with LDXP/STXP, and a pair store that must fail
    // after CLREX.
    static volatile u64 pair[2] __attribute__((aligned(16)));
    pair[0] = seed; pair[1] = ~seed;
    for (int k = 0; k < 3; k++) {
        u64 lo, hi;
        __asm__ volatile("1: ldxp %0, %1, [%3]\n\tadds %0, %0, %4\n\tadc %1, %1, xzr\n\t"
                         "stxp %w2, %0, %1, [%3]\n\tcbnz %w2, 1b"
                         : "=&r"(lo), "=&r"(hi), "=&r"(status) : "r"(pair), "r"(seed * 0x9E37 + k)
                         : "memory", "cc");
    }
    r = r * 31 + pair[0] + pair[1] * 3;
    {
        u64 lo, hi;
        __asm__ volatile("ldxp %0, %1, [%3]\n\tclrex\n\tstxp %w2, %0, %1, [%3]"
                         : "=&r"(lo), "=&r"(hi), "=&r"(status) : "r"(pair) : "memory");
        r += status * 11;
    }
    // FMOV between X and D, and 64-bit conversions.
    {
        u64 bitsx, back, ival;
        __asm__ volatile("fmov d0, %3\n\tfmov %0, d0\n\tscvtf d1, %3\n\tfcvtzs %1, d1\n\t"
                         "ucvtf d2, %4\n\tfcvtzu %2, d2"
                         : "=r"(bitsx), "=r"(ival), "=r"(back) : "r"(seed | 1), "r"(seed >> 3)
                         : "d0", "d1", "d2");
        r ^= bitsx + ival * 3 + back * 5;
    }
    u64 dczid;
    __asm__ volatile("mrs %0, dczid_el0" : "=r"(dczid));
    if (!(dczid & 16)) {
        static unsigned char buf[4096] __attribute__((aligned(2048)));
        unsigned bs = 4u << (dczid & 15);
        for (int i = 0; i < 4096; i++) buf[i] = (unsigned char)(seed + i) | 1;
        unsigned char *p = buf + 1024 + 3;
        __asm__ volatile("dc zva, %0\n\tisb" : : "r"(p) : "memory");
        // Exactly the block holding p was zeroed.
        unsigned zeros = 0, first = 4096;
        for (int i = 0; i < 4096; i++)
            if (!buf[i]) { zeros++; if (first == 4096) first = i; }
        r += (zeros == bs) + 2 * (first == ((1024 + 3) & ~(bs - 1)));
    }
    return r;
}

__attribute__((noinline)) static u64 memory_ops(u64 seed) {
    static u64 buf[64];
    unsigned char *c = (unsigned char *)buf;
    for (int i = 0; i < 64; i++) buf[i] = seed * (i + 1);
    u64 r = 0;
    for (int i = 0; i < 500; i++) {
        unsigned k = (seed >> (i & 31)) % 500;
        r += *(u32 *)(c + (k & ~3u)) + *(unsigned short *)(c + (k & ~1u)) + c[k];
        r ^= *(signed char *)(c + k) + *(short *)(c + (k & ~1u));
        *(u32 *)(c + ((k * 7) % 500 & ~3u)) ^= (u32)r;
        __builtin_memcpy(c + (k % 400), c + ((k * 3) % 400), 13);
        r += *(u64 *)(c + (k % 480 & ~7u));
    }
    // Unaligned accesses.
    for (int i = 1; i < 50; i++) {
        u64 v; u32 w;
        __builtin_memcpy(&v, c + i * 3, 8); r += v;
        __builtin_memcpy(&w, c + i * 5, 4); r ^= w;
        __builtin_memcpy(c + i * 7, &r, 8);
    }
    return r;
}

static volatile u64 shared;
__attribute__((noinline)) static u64 atomics(u64 a) {
    shared = a;
    u64 r = __atomic_fetch_add(&shared, 5, __ATOMIC_SEQ_CST);
    r ^= __atomic_exchange_n(&shared, a * 3, __ATOMIC_ACQ_REL);
    u64 expect = a * 3;
    r += __atomic_compare_exchange_n(&shared, &expect, 7, 0, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);
    r ^= __atomic_fetch_or(&shared, 0x30, __ATOMIC_RELAXED);
    r += __atomic_load_n(&shared, __ATOMIC_ACQUIRE);
    return r;
}

// ARMv8.1 atomics (LSE), written out so they're used whatever -march says.
#define LSE(insn, reg, opnd, mem) \
    ({ u64 _o; __asm__ volatile(".arch armv8.1-a\n" insn " %" reg "1, %" reg "0, %2" \
        : "=&r"(_o) : "r"(opnd), "Q"(mem) : "memory"); _o; })
static volatile u64 m64;
static volatile u32 m32;
static volatile unsigned short m16;
static volatile unsigned char m8;
__attribute__((noinline)) static u64 lse(u64 a, u64 b) {
    u64 r = 0;
    m64 = a; m32 = (u32)a; m16 = (unsigned short)a; m8 = (unsigned char)a;
    r += LSE("ldadd", "x", b, m64);     r ^= m64;
    r += LSE("ldclral", "x", b, m64);   r ^= m64;
    r += LSE("ldeora", "x", b, m64);    r ^= m64;
    r += LSE("ldsetl", "x", b, m64);    r ^= m64;
    r += LSE("ldsmax", "x", b, m64);    r ^= m64;
    r += LSE("ldsmin", "x", a, m64);    r ^= m64;
    r += LSE("ldumax", "x", b ^ a, m64); r ^= m64;
    r += LSE("ldumin", "x", b, m64);    r ^= m64;
    r += LSE("swpal", "x", a * 3, m64); r ^= m64;
    r += LSE("ldadd", "w", b, m32);     r ^= m32;
    r += LSE("ldsmax", "w", b, m32);    r ^= m32;
    r += LSE("ldsmin", "w", a >> 7, m32); r ^= m32;
    r += LSE("swp", "w", b * 5, m32);   r ^= m32;
    r += LSE("ldaddh", "w", b, m16);    r ^= m16;
    r += LSE("ldsmaxh", "w", b, m16);   r ^= m16;
    r += LSE("ldeorb", "w", b, m8);     r ^= m8;
    r += LSE("ldsminb", "w", b >> 3, m8); r ^= m8;
    // ST forms (no result register).
    __asm__ volatile(".arch armv8.1-a\nstadd %1, %0" : "+Q"(m64) : "r"(b) : "memory");
    __asm__ volatile(".arch armv8.1-a\nstsetl %w1, %0" : "+Q"(m32) : "r"(b) : "memory");
    r ^= m64 + m32;
    // CAS: one that matches, one that doesn't.
    u64 cmp = m64;
    __asm__ volatile(".arch armv8.1-a\ncasal %0, %2, %1" : "+r"(cmp), "+Q"(m64) : "r"(a) : "memory");
    r += cmp ^ m64;
    cmp = b;
    __asm__ volatile(".arch armv8.1-a\ncas %0, %2, %1" : "+r"(cmp), "+Q"(m64) : "r"(a + 1) : "memory");
    r += cmp ^ m64;
    u32 cw = m32;
    __asm__ volatile(".arch armv8.1-a\ncasa %w0, %w2, %1" : "+r"(cw), "+Q"(m32) : "r"(b) : "memory");
    r ^= cw + m32;
    unsigned cb = m8;
    __asm__ volatile(".arch armv8.1-a\ncasb %w0, %w2, %1" : "+r"(cb), "+Q"(m8) : "r"(a) : "memory");
    r ^= cb + m8;
    // CASP on a 16-byte pair.
    static volatile u64 pair[2] __attribute__((aligned(16)));
    pair[0] = a; pair[1] = b;
    register u64 c0 __asm__("x4") = a, c1 __asm__("x5") = b;
    register u64 n0 __asm__("x6") = a ^ b, n1 __asm__("x7") = a + b;
    __asm__ volatile(".arch armv8.1-a\ncaspal x4, x5, x6, x7, %2"
                     : "+r"(c0), "+r"(c1), "+Q"(pair) : "r"(n0), "r"(n1) : "memory");
    r += c0 ^ c1 ^ pair[0] ^ pair[1];
    // LDAPR (RCPC).
    u64 v;
    __asm__ volatile(".arch armv8.3-a\nldapr %0, %1" : "=r"(v) : "Q"(m64) : "memory");
    r ^= v;
    return r;
}

// Shell sort: branches, loads and stores.
static void sort(u64 *a, int n) {
    for (int gap = n / 2; gap > 0; gap /= 2)
        for (int i = gap; i < n; i++) {
            u64 t = a[i];
            int j = i;
            for (; j >= gap && a[j - gap] > t; j -= gap) a[j] = a[j - gap];
            a[j] = t;
        }
}

int main(void) {
    h = 0;
    for (int i = 0; i < 20000; i++) mix(arith(rnd(), rnd() >> (i & 63)));
    for (int i = 0; i < 20000; i++) {
        u64 a = rnd(), b = rnd() >> (i & 63);
        if (i % 7 == 0) b = ~a; // carries out
        if (i % 11 == 0) b = 0x8000000000000000ul - a;
        mix(carry_ops(a, b));
    }
    hex("arith ", h);
    h = 0;
    for (int i = 0; i < 20000; i++) mix(bitfields(rnd(), rnd()));
    for (int i = 0; i < 20000; i++) mix(bfm_ops(rnd(), rnd()));
    hex("bitfields ", h);
    h = 0;
    for (int i = 0; i < 20000; i++) mix(overflow(rnd(), rnd() >> (i & 63)));
    hex("overflow ", h);
    h = 0;
    for (int i = 0; i < 200; i++) mix(memory_ops(rnd()));
    for (int i = 0; i < 200; i++) mix(system_ops(rnd()));
    hex("memory ", h);
    h = 0;
    for (int i = 0; i < 1000; i++) mix(atomics(rnd()));
    hex("atomics ", h);
    h = 0;
    for (int i = 0; i < 2000; i++) mix(lse(rnd(), rnd() >> (i & 63)));
    hex("lse ", h);
    static u64 arr[2000];
    for (int i = 0; i < 2000; i++) arr[i] = rnd();
    sort(arr, 2000);
    h = 0;
    for (int i = 0; i < 2000; i++) mix(arr[i] ^ (i > 0 && arr[i] < arr[i - 1]));
    hex("sort ", h);
    return 0;
}
