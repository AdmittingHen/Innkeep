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
    hex("arith ", h);
    h = 0;
    for (int i = 0; i < 20000; i++) mix(bitfields(rnd(), rnd()));
    hex("bitfields ", h);
    h = 0;
    for (int i = 0; i < 20000; i++) mix(overflow(rnd(), rnd() >> (i & 63)));
    hex("overflow ", h);
    h = 0;
    for (int i = 0; i < 200; i++) mix(memory_ops(rnd()));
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
