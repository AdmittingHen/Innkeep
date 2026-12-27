// SPDX-License-Identifier: GPL-2.0-or-later
//
// Differential FP/SIMD test, like cputest.c: checksums of floating-point
// and NEON results, compared with QEMU's. Built with nolibc, -O2
// -ftree-vectorize, FP allowed.
#include <arm_neon.h>

typedef unsigned long u64;
typedef unsigned int u32;

static u64 state = 0x2545F4914F6CDD1Dul;
static u64 rnd(void) {
    state ^= state << 13; state ^= state >> 7; state ^= state << 17;
    return state;
}
static u64 h;
static void mix(u64 v) { h = (h ^ v) * 0x100000001B3ul; h ^= h >> 29; }
static u64 bits_d(double d) { u64 v; __builtin_memcpy(&v, &d, 8); return v; }
static u32 bits_f(float f) { u32 v; __builtin_memcpy(&v, &f, 4); return v; }
static double from_bits_d(u64 v) { double d; __builtin_memcpy(&d, &v, 8); return d; }
static float from_bits_f(u32 v) { float f; __builtin_memcpy(&f, &v, 4); return f; }

static void hex(const char *label, u64 v) {
    char b[17];
    for (int i = 0; i < 16; i++) b[i] = "0123456789abcdef"[(v >> (60 - 4 * i)) & 15];
    b[16] = 0;
    write(1, label, strlen(label));
    write(1, b, 16);
    write(1, "\n", 1);
}

// Inputs: ordinary numbers plus the awkward ones.
static double pick_d(void) {
    static const u64 special[] = {
        0, 0x8000000000000000ul, 0x7FF0000000000000ul, 0xFFF0000000000000ul,
        0x7FF8000000000001ul, 0x7FF4000000000000ul, 1, 0x000FFFFFFFFFFFFFul,
        0x3FF0000000000000ul, 0xBFE0000000000000ul, 0x4330000000000000ul,
        0x43E0000000000000ul, 0xC3E0000000000001ul, 0x41DFFFFFFFC00000ul,
    };
    u64 r = rnd();
    if ((r & 7) == 0) return from_bits_d(special[(r >> 3) % 14]);
    if ((r & 7) == 1) return (double)(long)(r >> 20) / 1024.0;
    return from_bits_d((r & 0x800FFFFFFFFFFFFFul) | ((0x3C0ul + ((r >> 52) & 0x7F)) << 52));
}
static float pick_f(void) {
    static const u32 special[] = {
        0, 0x80000000u, 0x7F800000u, 0xFF800000u, 0x7FC00001u, 0x7FA00000u,
        1, 0x007FFFFFu, 0x3F800000u, 0xBF000000u, 0x4B000000u, 0x4F000000u, 0xCF000001u,
    };
    u64 r = rnd();
    if ((r & 7) == 0) return from_bits_f(special[(r >> 3) % 13]);
    if ((r & 7) == 1) return (float)(int)(r >> 40) / 64.0f;
    return from_bits_f((u32)(r & 0x807FFFFFu) | ((u32)(0x70 + ((r >> 23) & 0x1F)) << 23));
}

__attribute__((noinline)) static void scalar_double(double a, double b, double c) {
    mix(bits_d(a + b)); mix(bits_d(a - b)); mix(bits_d(a * b)); mix(bits_d(a / b));
    mix(bits_d(__builtin_fma(a, b, c))); mix(bits_d(__builtin_fma(-a, b, c)));
    mix(bits_d(__builtin_sqrt(a))); mix(bits_d(__builtin_fabs(a))); mix(bits_d(-a));
    mix(bits_d(__builtin_fmax(a, b))); mix(bits_d(__builtin_fmin(a, b)));
    mix(bits_d(__builtin_floor(a))); mix(bits_d(__builtin_ceil(a)));
    mix(bits_d(__builtin_trunc(a))); mix(bits_d(__builtin_round(a)));
    mix(bits_d(__builtin_roundeven(a))); mix(bits_d(__builtin_rint(a)));
    mix((a < b) | (a <= b) << 1 | (a == b) << 2 | (a > b) << 3 | (a != a) << 4);
    mix((u64)(long)a); mix((u64)(int)a); mix((u64)a); mix((u32)a);
    mix(__builtin_lround(a)); mix(bits_d((double)(long)b)); mix(bits_d((double)(u64)c));
    mix(bits_f((float)a)); mix(bits_d(a < b ? a : c));
}

__attribute__((noinline)) static void scalar_float(float a, float b, float c) {
    mix(bits_f(a + b)); mix(bits_f(a - b)); mix(bits_f(a * b)); mix(bits_f(a / b));
    mix(bits_f(__builtin_fmaf(a, b, c))); mix(bits_f(__builtin_sqrtf(a)));
    mix(bits_f(__builtin_fmaxf(a, b))); mix(bits_f(__builtin_fminf(a, b)));
    mix(bits_f(__builtin_floorf(a))); mix(bits_f(__builtin_roundf(a))); mix(bits_f(__builtin_truncf(b)));
    mix((a < b) | (a >= b) << 1 | (a == b) << 2);
    mix((u64)(int)a); mix((u32)b); mix((u64)(long)c);
    mix(bits_d((double)a)); mix(bits_f((float)(int)(rnd() >> 33))); mix(bits_f((float)(u32)rnd()));
    __fp16 hp = (__fp16)a; mix(*(unsigned short *)&hp); mix(bits_f((float)hp));
}

// The cumulative exception flags (FPSR) each operation leaves.
static u64 fpsr_get(void) { u64 v; __asm__ volatile("mrs %0, fpsr" : "=r"(v)); return v; }
static void fpsr_clear(void) { __asm__ volatile("msr fpsr, xzr" ::: "memory"); }
#define FLAGS(expr) do { fpsr_clear(); volatile double _r = (expr); (void)_r; mix(fpsr_get()); } while (0)
#define FLAGSF(expr) do { fpsr_clear(); volatile float _r = (expr); (void)_r; mix(fpsr_get()); } while (0)
#define FLAGSI(expr) do { fpsr_clear(); volatile long _r = (expr); mix((u64)_r ^ fpsr_get() << 32); } while (0)
__attribute__((noinline)) static void flags(double a, double b, double c, float x, float y) {
    FLAGS(a + b); FLAGS(a - b); FLAGS(a * b); FLAGS(a / b); FLAGS(__builtin_sqrt(a));
    FLAGS(__builtin_fma(a, b, c)); FLAGS(-(a * b));
    FLAGSF(x + y); FLAGSF(x * y); FLAGSF(x / y); FLAGSF((float)a);
    FLAGS((double)x);
    FLAGSI((long)a); FLAGSI((int)b); FLAGSI((long)(unsigned long)c); FLAGSI((unsigned)a);
    FLAGS((double)(long)(a * 1e10)); FLAGSF((float)(long)(b * 1e12));
    fpsr_clear(); volatile int lt = a < b; mix(fpsr_get() ^ (u64)lt);
    fpsr_clear(); volatile int eq = a == b; mix(fpsr_get() ^ (u64)eq << 8);
    // Results near the bottom of the normal range (underflow edge).
    double tiny = from_bits_d(0x0010000000000000ul);
    FLAGS(tiny * (1.0 - 1.0 / (double)(1ul << (rnd() & 63))));
    FLAGS(a * 1e-300 * 1e-10);
}

// Loops the compiler turns into NEON.
static float fa[256], fb[256], fc[256];
static double da[128], db[128];
static int ia[256], ib[256];
static short sa[256];
static unsigned char ca[512], cb[512];

__attribute__((noinline)) static void vectorised(void) {
    for (int i = 0; i < 256; i++) fc[i] = fa[i] * fb[i] + fc[i] * 0.5f;
    for (int i = 0; i < 256; i++) fc[i] = fc[i] > fa[i] ? fc[i] : fa[i];
    for (int i = 0; i < 128; i++) da[i] = da[i] * db[i] - db[i];
    for (int i = 0; i < 256; i++) ia[i] = ia[i] * ib[i] + (ib[i] >> 3);
    for (int i = 0; i < 256; i++) ia[i] = ia[i] < ib[i] ? ia[i] : ib[i];
    for (int i = 0; i < 256; i++) sa[i] = (short)(ia[i] >> 4) + sa[i];
    for (int i = 0; i < 512; i++) ca[i] = (unsigned char)((ca[i] + cb[i] + 1) >> 1);
    for (int i = 0; i < 256; i++) fa[i] = (float)ia[i] * 0.25f;
    for (int i = 0; i < 256; i++) ib[i] = (int)fb[i];
    long s = 0;
    for (int i = 0; i < 512; i++) s += ca[i];
    mix(s);
    float m = 0;
    for (int i = 0; i < 256; i++) m += fc[i];
    mix(bits_f(m));
    for (int i = 0; i < 256; i++) mix(bits_f(fc[i]) ^ (u64)ia[i] << 32 ^ (u64)(unsigned short)sa[i]);
    for (int i = 0; i < 128; i++) mix(bits_d(da[i]));
}

__attribute__((noinline)) static void intrinsics(u64 r1, u64 r2) {
    uint8x16_t a = vcombine_u8(vcreate_u8(r1), vcreate_u8(r2));
    uint8x16_t b = vcombine_u8(vcreate_u8(r2 * 3), vcreate_u8(r1 ^ r2));
    uint8x16_t c = vceqq_u8(a, b);
    c = vorrq_u8(c, vcgtq_u8(a, b));
    uint8x16_t mn = vminq_u8(a, b), mx = vmaxq_u8(a, b);
    uint8x16_t t = vqtbl1q_u8(a, vandq_u8(b, vdupq_n_u8(15)));
    uint8x16_t e = vextq_u8(a, b, 5);
    uint16x8_t w = vaddl_u8(vget_low_u8(a), vget_high_u8(b));
    uint16x8_t ws = vmull_u8(vget_low_u8(a), vget_low_u8(b));
    uint8x8_t n = vshrn_n_u16(ws, 4);
    uint8x8_t nq = vqmovn_u16(w);
    uint8x16_t z1 = vzip1q_u8(a, b), u2 = vuzp2q_u8(a, b), t1 = vtrn1q_u8(a, b);
    uint32x4_t p = vpaddlq_u16(vpaddlq_u8(a));
    uint8x16_t cnt = vcntq_u8(a);
    int16x8_t sh = vshlq_s16(vreinterpretq_s16_u8(a), vreinterpretq_s16_u8(vandq_u8(b, vdupq_n_u8(7))));
    int32x4_t sr = vshrq_n_s32(vreinterpretq_s32_u8(a), 7);
    int32x4_t sat = vqaddq_s32(vreinterpretq_s32_u8(a), vreinterpretq_s32_u8(b));
    uint8x16_t bsl = vbslq_u8(c, a, b);
    uint8x16_t rev = vrev64q_u8(a);
    float32x4_t fv = vcvtq_f32_s32(vreinterpretq_s32_u8(a));
    float32x4_t fw = vmlaq_f32(fv, fv, vdupq_n_f32(0.125f));
    int32x4_t back = vcvtq_s32_f32(vmulq_f32(fw, vdupq_n_f32(0.001f)));
    float32x4_t fm = vmulq_lane_f32(fw, vget_low_f32(fv), 1);
    uint32x4_t fc_ = vcgeq_f32(fw, fm);
    mix(vaddvq_u8(c) | (u64)vmaxvq_u8(mn) << 8 | (u64)vminvq_u8(mx) << 16 | (u64)vaddlvq_u8(t) << 24);
    mix(vgetq_lane_u64(vreinterpretq_u64_u8(e), 1) ^ vgetq_lane_u64(vreinterpretq_u64_u16(w), 0));
    mix(vget_lane_u64(vreinterpret_u64_u8(n), 0) + vget_lane_u64(vreinterpret_u64_u8(nq), 0));
    mix(vgetq_lane_u64(vreinterpretq_u64_u8(z1), 1) ^ vgetq_lane_u64(vreinterpretq_u64_u8(u2), 0) ^ vgetq_lane_u64(vreinterpretq_u64_u8(t1), 1));
    mix(vgetq_lane_u64(vreinterpretq_u64_u32(p), 0) ^ vgetq_lane_u64(vreinterpretq_u64_u8(cnt), 1));
    mix(vgetq_lane_u64(vreinterpretq_u64_s16(sh), 1) + vgetq_lane_u64(vreinterpretq_u64_s32(sr), 0));
    mix(vgetq_lane_u64(vreinterpretq_u64_s32(sat), 1) ^ vgetq_lane_u64(vreinterpretq_u64_u8(bsl), 0));
    mix(vgetq_lane_u64(vreinterpretq_u64_u8(rev), 1));
    mix(vgetq_lane_u64(vreinterpretq_u64_s32(back), 0) ^ vgetq_lane_u64(vreinterpretq_u64_u32(fc_), 1));
    mix(vgetq_lane_u64(vreinterpretq_u64_f32(fm), 1));
    // Structured loads/stores.
    static unsigned char buf[64];
    for (int i = 0; i < 64; i++) buf[i] = (unsigned char)(r1 >> (i % 57)) + i;
    uint8x16x3_t s3 = vld3q_u8(buf);
    uint16x4x2_t s2 = vld2_u16((const unsigned short *)buf);
    uint32x4_t lane = vld1q_lane_u32((const unsigned int *)(buf + 8), vreinterpretq_u32_u8(a), 2);
    uint8x16_t dup = vld1q_dup_u8(buf + 3);
    vst4_u8(buf, (uint8x8x4_t){{vget_low_u8(s3.val[2]), vget_high_u8(s3.val[1]), vget_low_u8(dup), vget_low_u8(a)}});
    vst1q_u32((unsigned int *)(buf + 32), lane);
    for (int i = 0; i < 64; i += 8) mix(*(u64 *)(buf + i));
    mix(vget_lane_u64(vreinterpret_u64_u16(s2.val[1]), 0));
}

// Every NEON instruction the JIT compiles (and some neighbours it
// leaves to the interpreter), as written, with FPSR after each.
#define SIMD_OP(insn, A, B, C) do { uint8x16_t r_ = C; u64 f_; \
    __asm__ volatile("msr fpsr, xzr\n\t" insn "\n\tmrs %1, fpsr" : "+w"(r_), "=r"(f_) : "w"(A), "w"(B) : "v16", "v17", "v18", "v19", "v20"); \
    mixv(r_); mix(f_); } while (0)
/* The same, with B in v0-v15 (by-element forms on 16-bit lanes). */
#define SIMD_OPX(insn, A, B, C) do { uint8x16_t r_ = C; u64 f_; \
    __asm__ volatile(".arch_extension rdm\n\tmsr fpsr, xzr\n\t" insn "\n\tmrs %1, fpsr" : "+w"(r_), "=r"(f_) : "w"(A), "x"(B) : "v16", "v17", "v18", "v19", "v20"); \
    mixv(r_); mix(f_); } while (0)
static void mixv(uint8x16_t v) { mix(vgetq_lane_u64(vreinterpretq_u64_u8(v), 0)); mix(vgetq_lane_u64(vreinterpretq_u64_u8(v), 1)); }
static uint8x16_t pick_v(void) {
    static const u64 special[] = {0, ~0ul, 0x8000000000000000ul, 0x7FFFFFFFFFFFFFFFul, 0x8080808080808080ul,
        0x7F7F7F7F7F7F7F7Ful, 0x8000800080008000ul, 0x7FFF7FFF7FFF7FFFul, 0x800000007FFFFFFFul, 0x0101010101010101ul};
    u64 h[2];
    for (int k = 0; k < 2; k++) { u64 r = rnd(); h[k] = (r & 3) == 0 ? special[(r >> 2) % 10] ^ ((r >> 40) & (r >> 20) & 0x0F0F00FF00F0FF0Ful) : rnd(); }
    return vcombine_u8(vcreate_u8(h[0]), vcreate_u8(h[1]));
}
static uint8x16_t pick_vf(void) { float x[4]; for (int k = 0; k < 4; k++) x[k] = pick_f(); return vreinterpretq_u8_f32(vld1q_f32(x)); }
static uint8x16_t pick_vd(void) { double x[2]; for (int k = 0; k < 2; k++) x[k] = pick_d(); return vreinterpretq_u8_f64(vld1q_f64(x)); }
__attribute__((noinline)) static void simd_ops(void) {
    uint8x16_t ia = pick_v(), ib = pick_v(), ic = pick_v();
    uint8x16_t fa = pick_vf(), fb = pick_vf(), fc = pick_vf();
    uint8x16_t da = pick_vd(), db = pick_vd(), dc = pick_vd();
    SIMD_OP("add %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("add %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("add %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("add %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("add %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("add %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("add %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("sub %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("sub %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("sub %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("sub %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("sub %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("and %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("bic %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("bic %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("orr %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("orn %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("orn %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("eor %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("eor %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("bsl %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("bsl %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("bit %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("bif %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("bif %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("cmeq %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("cmeq %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("cmeq %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("cmeq %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("cmeq %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("cmtst %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("cmtst %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("cmtst %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("cmgt %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("cmgt %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("cmgt %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("cmgt %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("cmgt %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("cmhi %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("cmhi %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("cmhi %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("cmhi %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("cmge %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("cmge %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("cmge %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("cmhs %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("cmhs %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("cmhs %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("cmhs %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("mul %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("mul %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("mul %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("mul %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("smax %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("smax %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("smax %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("smax %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("umax %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("umax %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("umax %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("umax %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("smin %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("smin %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("smin %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("smin %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("umin %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("umin %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("umin %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("umin %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("sqadd %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("sqadd %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("sqadd %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("sqadd %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("uqadd %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("uqadd %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("uqadd %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("uqadd %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("sqsub %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("sqsub %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("sqsub %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("sqsub %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("uqsub %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("uqsub %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("uqsub %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("uqsub %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("urhadd %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("urhadd %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("urhadd %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("srhadd %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("not %0.16b, %2.16b", ia, ib, ic);
    SIMD_OP("not %0.8b, %2.8b", ia, ib, ic);
    SIMD_OP("neg %0.16b, %2.16b", ia, ib, ic);
    SIMD_OP("neg %0.8h, %2.8h", ia, ib, ic);
    SIMD_OP("neg %0.4s, %2.4s", ia, ib, ic);
    SIMD_OP("neg %0.2d, %2.2d", ia, ib, ic);
    SIMD_OP("neg %0.2s, %2.2s", ia, ib, ic);
    SIMD_OP("abs %0.16b, %2.16b", ia, ib, ic);
    SIMD_OP("abs %0.8h, %2.8h", ia, ib, ic);
    SIMD_OP("abs %0.4s, %2.4s", ia, ib, ic);
    SIMD_OP("abs %0.4h, %2.4h", ia, ib, ic);
    SIMD_OP("abs %0.2d, %2.2d", ia, ib, ic);
    SIMD_OP("cmgt %0.16b, %2.16b, #0", ia, ib, ic);
    SIMD_OP("cmgt %0.4s, %2.4s, #0", ia, ib, ic);
    SIMD_OP("cmgt %0.2d, %2.2d, #0", ia, ib, ic);
    SIMD_OP("cmge %0.4s, %2.4s, #0", ia, ib, ic);
    SIMD_OP("cmge %0.8h, %2.8h, #0", ia, ib, ic);
    SIMD_OP("cmeq %0.2d, %2.2d, #0", ia, ib, ic);
    SIMD_OP("cmeq %0.8h, %2.8h, #0", ia, ib, ic);
    SIMD_OP("cmeq %0.8b, %2.8b, #0", ia, ib, ic);
    SIMD_OP("cmle %0.16b, %2.16b, #0", ia, ib, ic);
    SIMD_OP("cmle %0.2s, %2.2s, #0", ia, ib, ic);
    SIMD_OP("cmlt %0.4s, %2.4s, #0", ia, ib, ic);
    SIMD_OP("cmlt %0.2d, %2.2d, #0", ia, ib, ic);
    SIMD_OP("shl %0.8h, %2.8h, #3", ia, ib, ic);
    SIMD_OP("shl %0.4s, %2.4s, #31", ia, ib, ic);
    SIMD_OP("shl %0.2d, %2.2d, #17", ia, ib, ic);
    SIMD_OP("shl %0.4h, %2.4h, #1", ia, ib, ic);
    SIMD_OP("shl %0.16b, %2.16b, #2", ia, ib, ic);
    SIMD_OP("sshr %0.8h, %2.8h, #16", ia, ib, ic);
    SIMD_OP("sshr %0.4s, %2.4s, #5", ia, ib, ic);
    SIMD_OP("sshr %0.2s, %2.2s, #32", ia, ib, ic);
    SIMD_OP("sshr %0.2d, %2.2d, #9", ia, ib, ic);
    SIMD_OP("ushr %0.2d, %2.2d, #64", ia, ib, ic);
    SIMD_OP("ushr %0.4s, %2.4s, #1", ia, ib, ic);
    SIMD_OP("ushr %0.2s, %2.2s, #32", ia, ib, ic);
    SIMD_OP("ushr %0.8h, %2.8h, #15", ia, ib, ic);
    SIMD_OP("sshll %0.8h, %2.8b, #0", ia, ib, ic);
    SIMD_OP("sshll2 %0.4s, %2.8h, #3", ia, ib, ic);
    SIMD_OP("ushll %0.2d, %2.2s, #31", ia, ib, ic);
    SIMD_OP("ushll2 %0.8h, %2.16b, #7", ia, ib, ic);
    SIMD_OP("uxtl %0.4s, %2.4h", ia, ib, ic);
    SIMD_OP("sxtl2 %0.2d, %2.4s", ia, ib, ic);
    SIMD_OP("ssra %0.4s, %2.4s, #7", ia, ib, ic);
    SIMD_OP("usra %0.8h, %2.8h, #9", ia, ib, ic);
    SIMD_OP("usra %0.2d, %2.2d, #64", ia, ib, ic);
    SIMD_OP("ssra %0.4h, %2.4h, #16", ia, ib, ic);
    SIMD_OP("movi %0.16b, #0xa5", ia, ib, ic);
    SIMD_OP("movi %0.4s, #0x12, lsl #8", ia, ib, ic);
    SIMD_OP("movi %0.2d, #0xff00ff0000ff00ff", ia, ib, ic);
    SIMD_OP("mvni %0.8h, #0x34", ia, ib, ic);
    SIMD_OP("fmov %0.4s, #-2.5", ia, ib, ic);
    SIMD_OP("fmov %0.2d, #0.125", ia, ib, ic);
    SIMD_OP("movi %0.8b, #7", ia, ib, ic);
    SIMD_OP("mvni %0.2s, #0x80, msl #16", ia, ib, ic);
    SIMD_OP("fmov %0.2s, #31.0", ia, ib, ic);
    SIMD_OP("orr %0.4s, #0x56, lsl #16", ia, ib, ic);
    SIMD_OP("bic %0.8h, #0x9a", ia, ib, ic);
    SIMD_OP("orr %0.2s, #3", ia, ib, ic);
    SIMD_OP("bic %0.4h, #0xff, lsl #8", ia, ib, ic);
    SIMD_OP("dup %0.16b, %2.b[13]", ia, ib, ic);
    SIMD_OP("dup %0.4h, %2.h[3]", ia, ib, ic);
    SIMD_OP("dup %0.4s, %2.s[2]", ia, ib, ic);
    SIMD_OP("dup %0.2d, %2.d[1]", ia, ib, ic);
    SIMD_OP("dup %0.2s, %2.s[0]", ia, ib, ic);
    SIMD_OP("ext %0.16b, %2.16b, %3.16b, #5", ia, ib, ic);
    SIMD_OP("ext %0.16b, %2.16b, %3.16b, #0", ia, ib, ic);
    SIMD_OP("ext %0.16b, %2.16b, %3.16b, #15", ia, ib, ic);
    SIMD_OP("ext %0.8b, %2.8b, %3.8b, #3", ia, ib, ic);
    SIMD_OP("ins %0.b[9], %2.b[3]", ia, ib, ic);
    SIMD_OP("ins %0.h[2], %2.h[7]", ia, ib, ic);
    SIMD_OP("ins %0.s[3], %2.s[0]", ia, ib, ic);
    SIMD_OP("ins %0.d[0], %2.d[1]", ia, ib, ic);
    SIMD_OP("zip1 %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("zip1 %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("zip1 %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("zip1 %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("zip1 %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("zip2 %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("zip2 %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("zip2 %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("zip2 %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("uzp1 %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("uzp1 %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("uzp1 %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("uzp2 %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("uzp2 %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("trn1 %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("fadd %0.4s, %2.4s, %3.4s", fa, fb, fc);
    SIMD_OP("fadd %0.2s, %2.2s, %3.2s", fa, fb, fc);
    SIMD_OP("fadd %0.2d, %2.2d, %3.2d", da, db, dc);
    SIMD_OP("fsub %0.4s, %2.4s, %3.4s", fa, fb, fc);
    SIMD_OP("fsub %0.2s, %2.2s, %3.2s", fa, fb, fc);
    SIMD_OP("fsub %0.2d, %2.2d, %3.2d", da, db, dc);
    SIMD_OP("fmul %0.4s, %2.4s, %3.4s", fa, fb, fc);
    SIMD_OP("fmul %0.2s, %2.2s, %3.2s", fa, fb, fc);
    SIMD_OP("fmul %0.2d, %2.2d, %3.2d", da, db, dc);
    SIMD_OP("fdiv %0.4s, %2.4s, %3.4s", fa, fb, fc);
    SIMD_OP("fdiv %0.2s, %2.2s, %3.2s", fa, fb, fc);
    SIMD_OP("fdiv %0.2d, %2.2d, %3.2d", da, db, dc);
    SIMD_OP("fmla %0.4s, %2.4s, %3.4s", fa, fb, fc);
    SIMD_OP("fmla %0.2s, %2.2s, %3.2s", fa, fb, fc);
    SIMD_OP("fmla %0.2d, %2.2d, %3.2d", da, db, dc);
    SIMD_OP("fmls %0.4s, %2.4s, %3.4s", fa, fb, fc);
    SIMD_OP("fmls %0.2d, %2.2d, %3.2d", da, db, dc);
    SIMD_OP("faddp %0.4s, %2.4s, %3.4s", fa, fb, fc);
    SIMD_OP("faddp %0.2s, %2.2s, %3.2s", fa, fb, fc);
    SIMD_OP("faddp %0.2d, %2.2d, %3.2d", da, db, dc);
    SIMD_OP("fcmeq %0.4s, %2.4s, %3.4s", fa, fb, fc);
    SIMD_OP("fcmeq %0.2s, %2.2s, %3.2s", fa, fb, fc);
    SIMD_OP("fcmeq %0.2d, %2.2d, %3.2d", da, db, dc);
    SIMD_OP("fcmge %0.4s, %2.4s, %3.4s", fa, fb, fc);
    SIMD_OP("fcmge %0.2s, %2.2s, %3.2s", fa, fb, fc);
    SIMD_OP("fcmge %0.2d, %2.2d, %3.2d", da, db, dc);
    SIMD_OP("fcmgt %0.4s, %2.4s, %3.4s", fa, fb, fc);
    SIMD_OP("fcmgt %0.2d, %2.2d, %3.2d", da, db, dc);
    SIMD_OP("fmax %0.4s, %2.4s, %3.4s", fa, fb, fc);
    SIMD_OP("fabs %0.4s, %2.4s", fa, fb, fc);
    SIMD_OP("fabs %0.2s, %2.2s", fa, fb, fc);
    SIMD_OP("fabs %0.2d, %2.2d", da, db, dc);
    SIMD_OP("fneg %0.4s, %2.4s", fa, fb, fc);
    SIMD_OP("fneg %0.2s, %2.2s", fa, fb, fc);
    SIMD_OP("fneg %0.2d, %2.2d", da, db, dc);
    SIMD_OP("fsqrt %0.4s, %2.4s", fa, fb, fc);
    SIMD_OP("fsqrt %0.2s, %2.2s", fa, fb, fc);
    SIMD_OP("fsqrt %0.2d, %2.2d", da, db, dc);
    SIMD_OP("scvtf %0.4s, %2.4s", ia, ib, ic);
    SIMD_OP("scvtf %0.2s, %2.2s", ia, ib, ic);
    SIMD_OP("scvtf %0.2d, %2.2d", ia, ib, ic);
    SIMD_OP("ucvtf %0.4s, %2.4s", ia, ib, ic);
    SIMD_OP("fcvtzs %0.4s, %2.4s", fa, fb, fc);
    SIMD_OP("fcvtzs %0.2s, %2.2s", fa, fb, fc);
    SIMD_OP("fcvtzs %0.2d, %2.2d", da, db, dc);
    SIMD_OP("fcvtzu %0.4s, %2.4s", fa, fb, fc);
    SIMD_OP("fmul %0.4s, %2.4s, %3.s[3]", fa, fb, fc);
    SIMD_OP("fmul %0.2s, %2.2s, %3.s[1]", fa, fb, fc);
    SIMD_OP("fmul %0.2d, %2.2d, %3.d[0]", da, db, dc);
    SIMD_OP("fmla %0.4s, %2.4s, %3.s[1]", fa, fb, fc);
    SIMD_OP("fmls %0.2s, %2.2s, %3.s[2]", fa, fb, fc);
    SIMD_OP("fmla %0.2d, %2.2d, %3.d[1]", da, db, dc);
    SIMD_OP("fmls %0.4s, %2.4s, %3.s[0]", fa, fb, fc);
    SIMD_OP("xtn %0.8b, %2.8h", ia, ib, ic);
    SIMD_OP("xtn %0.4h, %2.4s", ia, ib, ic);
    SIMD_OP("xtn %0.2s, %2.2d", ia, ib, ic);
    SIMD_OP("sqxtn %0.8b, %2.8h", ia, ib, ic);
    SIMD_OP("sqxtn %0.4h, %2.4s", ia, ib, ic);
    SIMD_OP("sqxtn %0.2s, %2.2d", ia, ib, ic);
    SIMD_OP("uqxtn %0.8b, %2.8h", ia, ib, ic);
    SIMD_OP("uqxtn %0.4h, %2.4s", ia, ib, ic);
    SIMD_OP("uqxtn %0.2s, %2.2d", ia, ib, ic);
    SIMD_OP("sqxtun %0.8b, %2.8h", ia, ib, ic);
    SIMD_OP("sqxtun %0.4h, %2.4s", ia, ib, ic);
    SIMD_OP("sqxtun %0.2s, %2.2d", ia, ib, ic);
    SIMD_OP("shrn %0.8b, %2.8h, #3", ia, ib, ic);
    SIMD_OP("shrn %0.4h, %2.4s, #16", ia, ib, ic);
    SIMD_OP("shrn %0.2s, %2.2d, #32", ia, ib, ic);
    SIMD_OP("shrn %0.8b, %2.8h, #8", ia, ib, ic);
    SIMD_OP("rshrn %0.8b, %2.8h, #1", ia, ib, ic);
    SIMD_OP("rshrn %0.4h, %2.4s, #7", ia, ib, ic);
    SIMD_OP("rshrn %0.2s, %2.2d, #32", ia, ib, ic);
    SIMD_OP("rshrn %0.8b, %2.8h, #8", ia, ib, ic);
    SIMD_OP("sqshrn %0.8b, %2.8h, #2", ia, ib, ic);
    SIMD_OP("sqshrn %0.4h, %2.4s, #16", ia, ib, ic);
    SIMD_OP("sqshrn %0.4h, %2.4s, #1", ia, ib, ic);
    SIMD_OP("sqshrn %0.2s, %2.2d, #5", ia, ib, ic);
    SIMD_OP("uqshrn %0.8b, %2.8h, #1", ia, ib, ic);
    SIMD_OP("uqshrn %0.4h, %2.4s, #9", ia, ib, ic);
    SIMD_OP("uqshrn %0.2s, %2.2d, #3", ia, ib, ic);
    SIMD_OP("sqshrun %0.8b, %2.8h, #4", ia, ib, ic);
    SIMD_OP("sqshrun %0.4h, %2.4s, #1", ia, ib, ic);
    SIMD_OP("sqshrun %0.8b, %2.8h, #8", ia, ib, ic);
    SIMD_OP("sqrshrn %0.8b, %2.8h, #3", ia, ib, ic);
    SIMD_OP("xtn2 %0.16b, %2.8h", ia, ib, ic);
    SIMD_OP("xtn2 %0.4s, %2.2d", ia, ib, ic);
    SIMD_OP("sqxtn2 %0.8h, %2.4s", ia, ib, ic);
    SIMD_OP("uqxtn2 %0.16b, %2.8h", ia, ib, ic);
    SIMD_OP("sqxtun2 %0.8h, %2.4s", ia, ib, ic);
    SIMD_OP("shrn2 %0.16b, %2.8h, #8", ia, ib, ic);
    SIMD_OP("rshrn2 %0.8h, %2.4s, #5", ia, ib, ic);
    SIMD_OP("sqshrun2 %0.16b, %2.8h, #3", ia, ib, ic);
    SIMD_OP("uqshrn2 %0.8h, %2.4s, #2", ia, ib, ic);
    SIMD_OP("addp %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("addp %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("addp %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("addp %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("addp %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("addp %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("addp %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("smaxp %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("smaxp %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("smaxp %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("umaxp %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("umaxp %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("umaxp %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("sminp %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("sminp %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("sminp %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("uminp %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("uminp %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("uminp %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("addv %b0, %2.16b", ia, ib, ic);
    SIMD_OP("addv %b0, %2.8b", ia, ib, ic);
    SIMD_OP("addv %h0, %2.8h", ia, ib, ic);
    SIMD_OP("addv %h0, %2.4h", ia, ib, ic);
    SIMD_OP("addv %s0, %2.4s", ia, ib, ic);
    SIMD_OP("smaxv %b0, %2.16b", ia, ib, ic);
    SIMD_OP("smaxv %h0, %2.4h", ia, ib, ic);
    SIMD_OP("smaxv %s0, %2.4s", ia, ib, ic);
    SIMD_OP("smaxv %b0, %2.8b", ia, ib, ic);
    SIMD_OP("umaxv %b0, %2.16b", ia, ib, ic);
    SIMD_OP("umaxv %h0, %2.8h", ia, ib, ic);
    SIMD_OP("umaxv %s0, %2.4s", ia, ib, ic);
    SIMD_OP("umaxv %b0, %2.8b", ia, ib, ic);
    SIMD_OP("sminv %b0, %2.8b", ia, ib, ic);
    SIMD_OP("sminv %h0, %2.8h", ia, ib, ic);
    SIMD_OP("sminv %s0, %2.4s", ia, ib, ic);
    SIMD_OP("uminv %b0, %2.16b", ia, ib, ic);
    SIMD_OP("uminv %h0, %2.4h", ia, ib, ic);
    SIMD_OP("uminv %s0, %2.4s", ia, ib, ic);
    SIMD_OP("saddlv %h0, %2.16b", ia, ib, ic);
    SIMD_OP("saddlv %h0, %2.8b", ia, ib, ic);
    SIMD_OP("saddlv %s0, %2.8h", ia, ib, ic);
    SIMD_OP("saddlv %s0, %2.4h", ia, ib, ic);
    SIMD_OP("saddlv %d0, %2.4s", ia, ib, ic);
    SIMD_OP("uaddlv %h0, %2.16b", ia, ib, ic);
    SIMD_OP("uaddlv %h0, %2.8b", ia, ib, ic);
    SIMD_OP("uaddlv %s0, %2.8h", ia, ib, ic);
    SIMD_OP("uaddlv %s0, %2.4h", ia, ib, ic);
    SIMD_OP("uaddlv %d0, %2.4s", ia, ib, ic);
    SIMD_OP("addp %d0, %2.2d", ia, ib, ic);
    SIMD_OP("fmaxv %s0, %2.4s", fa, fb, fc);
    SIMD_OP("fminv %s0, %2.4s", fa, fb, fc);
    SIMD_OP("fmaxnmv %s0, %2.4s", fa, fb, fc);
    SIMD_OP("fminnmv %s0, %2.4s", fa, fb, fc);
    SIMD_OP("faddp %s0, %2.2s", fa, fb, fc);
    SIMD_OP("faddp %d0, %2.2d", da, db, dc);
    SIMD_OP("ushr v20.16b, %3.16b, #3\n\tmov v16.16b, %2.16b\n\ttbl %0.16b, {v16.16b}, v20.16b", ia, ib, ic);
    SIMD_OP("ushr v20.16b, %3.16b, #3\n\tmov v16.16b, %2.16b\n\ttbl %0.8b, {v16.16b}, v20.8b", ia, ib, ic);
    SIMD_OP("ushr v20.16b, %3.16b, #2\n\tmov v16.16b, %2.16b\n\tmov v17.16b, %3.16b\n\tmov v18.16b, %2.16b\n\teor v19.16b, %2.16b, %3.16b\n\ttbl %0.16b, {v16.16b, v17.16b}, v20.16b", ia, ib, ic);
    SIMD_OP("ushr v20.16b, %3.16b, #2\n\tmov v16.16b, %2.16b\n\tmov v17.16b, %3.16b\n\tmov v18.16b, %2.16b\n\teor v19.16b, %2.16b, %3.16b\n\ttbl %0.16b, {v16.16b, v17.16b, v18.16b}, v20.16b", ia, ib, ic);
    SIMD_OP("ushr v20.16b, %3.16b, #2\n\tmov v16.16b, %2.16b\n\tmov v17.16b, %3.16b\n\tmov v18.16b, %2.16b\n\teor v19.16b, %2.16b, %3.16b\n\ttbl %0.8b, {v16.16b, v17.16b, v18.16b, v19.16b}, v20.8b", ia, ib, ic);
    SIMD_OP("ushr v20.16b, %3.16b, #2\n\tmov v16.16b, %2.16b\n\tmov v17.16b, %3.16b\n\tmov v18.16b, %2.16b\n\teor v19.16b, %2.16b, %3.16b\n\ttbl %0.16b, {v16.16b, v17.16b, v18.16b, v19.16b}, v20.16b", ia, ib, ic);
    SIMD_OP("tbl %0.16b, {%2.16b}, %3.16b", ia, ib, ic);
    SIMD_OP("ushr v20.16b, %3.16b, #3\n\tmov v16.16b, %2.16b\n\ttbx %0.16b, {v16.16b}, v20.16b", ia, ib, ic);
    SIMD_OP("ushr v20.16b, %3.16b, #2\n\tmov v16.16b, %2.16b\n\tmov v17.16b, %3.16b\n\tmov v18.16b, %2.16b\n\teor v19.16b, %2.16b, %3.16b\n\ttbx %0.8b, {v16.16b, v17.16b}, v20.8b", ia, ib, ic);
    SIMD_OP("ushr v20.16b, %3.16b, #2\n\tmov v16.16b, %2.16b\n\tmov v17.16b, %3.16b\n\tmov v18.16b, %2.16b\n\teor v19.16b, %2.16b, %3.16b\n\ttbx %0.16b, {v16.16b, v17.16b, v18.16b, v19.16b}, v20.16b", ia, ib, ic);
    SIMD_OP("tbx %0.16b, {%2.16b}, %3.16b", ia, ib, ic);
    SIMD_OP("saddl %0.8h, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("saddl %0.4s, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("saddl %0.2d, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("saddl2 %0.8h, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("saddl2 %0.2d, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("uaddl %0.8h, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("uaddl %0.4s, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("uaddl %0.2d, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("uaddl2 %0.8h, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("uaddl2 %0.2d, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("ssubl %0.8h, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("ssubl %0.4s, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("ssubl %0.2d, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("ssubl2 %0.8h, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("ssubl2 %0.2d, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("usubl %0.8h, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("usubl %0.4s, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("usubl %0.2d, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("usubl2 %0.8h, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("usubl2 %0.2d, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("smull %0.8h, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("smull %0.4s, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("smull %0.2d, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("smull2 %0.8h, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("smull2 %0.2d, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("umull %0.8h, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("umull %0.4s, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("umull %0.2d, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("umull2 %0.8h, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("umull2 %0.2d, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("saddw %0.8h, %2.8h, %3.8b", ia, ib, ic);
    SIMD_OP("saddw %0.2d, %2.2d, %3.2s", ia, ib, ic);
    SIMD_OP("saddw2 %0.4s, %2.4s, %3.8h", ia, ib, ic);
    SIMD_OP("uaddw %0.8h, %2.8h, %3.8b", ia, ib, ic);
    SIMD_OP("uaddw %0.2d, %2.2d, %3.2s", ia, ib, ic);
    SIMD_OP("uaddw2 %0.4s, %2.4s, %3.8h", ia, ib, ic);
    SIMD_OP("ssubw %0.8h, %2.8h, %3.8b", ia, ib, ic);
    SIMD_OP("ssubw %0.2d, %2.2d, %3.2s", ia, ib, ic);
    SIMD_OP("ssubw2 %0.4s, %2.4s, %3.8h", ia, ib, ic);
    SIMD_OP("usubw %0.8h, %2.8h, %3.8b", ia, ib, ic);
    SIMD_OP("usubw %0.2d, %2.2d, %3.2s", ia, ib, ic);
    SIMD_OP("usubw2 %0.4s, %2.4s, %3.8h", ia, ib, ic);
    SIMD_OP("smlal %0.8h, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("smlal %0.4s, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("smlal2 %0.2d, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("umlal %0.8h, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("umlal %0.4s, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("umlal2 %0.2d, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("smlsl %0.8h, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("smlsl %0.4s, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("smlsl2 %0.2d, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("umlsl %0.8h, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("umlsl %0.4s, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("umlsl2 %0.2d, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("addhn %0.8b, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("addhn %0.4h, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("addhn %0.2s, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("subhn %0.8b, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("subhn %0.2s, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("raddhn %0.8b, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("sqdmull %0.4s, %2.4h, %3.4h", ia, ib, ic);
    /* Saturating doubling multiplies, high half (Windows' codecs use the
       by-element forms), and the ARMv8.1 RDM accumulating ones. */
    SIMD_OP("sqdmulh %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("sqdmulh %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("sqrdmulh %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("sqrdmulh %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("sqdmulh %h0, %h2, %h3", ia, ib, ic);
    SIMD_OP("sqrdmulh %s0, %s2, %s3", ia, ib, ic);
    SIMD_OPX("sqrdmulh %0.8h, %2.8h, %3.h[2]", ia, ib, ic);
    SIMD_OPX("sqdmulh %0.4h, %2.4h, %3.h[7]", ia, ib, ic);
    SIMD_OPX("sqrdmulh %0.4s, %2.4s, %3.s[3]", ia, ib, ic);
    SIMD_OPX("sqdmulh %0.2s, %2.2s, %3.s[1]", ia, ib, ic);
    SIMD_OPX("sqrdmulh %h0, %h2, %3.h[5]", ia, ib, ic);
    SIMD_OPX("sqdmulh %s0, %s2, %3.s[2]", ia, ib, ic);
    SIMD_OPX("sqdmull %0.4s, %2.4h, %3.h[3]", ia, ib, ic);
    SIMD_OPX("sqdmull2 %0.2d, %2.4s, %3.s[1]", ia, ib, ic);
    SIMD_OPX("sqdmlal %0.4s, %2.4h, %3.h[6]", ia, ib, ic);
    SIMD_OPX("sqdmlal2 %0.4s, %2.8h, %3.h[1]", ia, ib, ic);
    SIMD_OPX("sqdmlsl %0.2d, %2.2s, %3.s[0]", ia, ib, ic);
    SIMD_OPX("sqdmlsl2 %0.2d, %2.4s, %3.s[3]", ia, ib, ic);
    SIMD_OPX("sqdmull %s0, %h2, %3.h[4]", ia, ib, ic);
    SIMD_OPX("sqdmlal %d0, %s2, %3.s[1]", ia, ib, ic);
    SIMD_OPX("sqrdmlah %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OPX("sqrdmlsh %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OPX("sqrdmlah %h0, %h2, %h3", ia, ib, ic);
    SIMD_OPX("sqrdmlah %0.4s, %2.4s, %3.s[2]", ia, ib, ic);
    SIMD_OPX("sqrdmlsh %0.4h, %2.4h, %3.h[7]", ia, ib, ic);
    SIMD_OPX("sqrdmlsh %s0, %s2, %3.s[0]", ia, ib, ic);
    SIMD_OP("pmull %0.8h, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("addhn2 %0.16b, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("subhn2 %0.4s, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("uzp1 %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("uzp1 %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("uzp1 %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("uzp1 %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("uzp1 %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("uzp1 %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("uzp1 %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("uzp2 %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("uzp2 %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("uzp2 %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("uzp2 %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("uzp2 %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("uzp2 %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("uzp2 %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("trn1 %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("trn1 %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("trn1 %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("trn1 %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("trn1 %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("trn1 %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("trn1 %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("trn2 %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("trn2 %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("trn2 %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("trn2 %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("trn2 %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("trn2 %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("trn2 %0.2d, %2.2d, %3.2d", ia, ib, ic);
    SIMD_OP("zip2 %0.16b, %2.16b, %3.16b", ia, ib, ic);
    SIMD_OP("zip2 %0.8h, %2.8h, %3.8h", ia, ib, ic);
    SIMD_OP("zip2 %0.8b, %2.8b, %3.8b", ia, ib, ic);
    SIMD_OP("zip2 %0.4h, %2.4h, %3.4h", ia, ib, ic);
    SIMD_OP("zip2 %0.2s, %2.2s, %3.2s", ia, ib, ic);
    SIMD_OP("zip2 %0.4s, %2.4s, %3.4s", ia, ib, ic);
    SIMD_OP("zip2 %0.2d, %2.2d, %3.2d", ia, ib, ic);
    u64 g = rnd(), w;
    { uint8x16_t r_ = ic; __asm__ volatile("dup %0.16b, %w1" : "+w"(r_) : "r"(g)); mixv(r_); }
    { uint8x16_t r_ = ic; __asm__ volatile("dup %0.8h, %w1" : "+w"(r_) : "r"(g)); mixv(r_); }
    { uint8x16_t r_ = ic; __asm__ volatile("dup %0.4s, %w1" : "+w"(r_) : "r"(g)); mixv(r_); }
    { uint8x16_t r_ = ic; __asm__ volatile("dup %0.2d, %1" : "+w"(r_) : "r"(g)); mixv(r_); }
    { uint8x16_t r_ = ic; __asm__ volatile("dup %0.8b, %w1" : "+w"(r_) : "r"(g)); mixv(r_); }
    { uint8x16_t r_ = ic; __asm__ volatile("dup %0.2s, %w1" : "+w"(r_) : "r"(g)); mixv(r_); }
    { uint8x16_t r_ = ic; __asm__ volatile("ins %0.b[7], %w1" : "+w"(r_) : "r"(g)); mixv(r_); }
    { uint8x16_t r_ = ic; __asm__ volatile("ins %0.h[5], %w1" : "+w"(r_) : "r"(g)); mixv(r_); }
    { uint8x16_t r_ = ic; __asm__ volatile("ins %0.s[1], %w1" : "+w"(r_) : "r"(g)); mixv(r_); }
    { uint8x16_t r_ = ic; __asm__ volatile("ins %0.d[1], %1" : "+w"(r_) : "r"(g)); mixv(r_); }
    __asm__ volatile("umov %w0, %1.b[5]" : "=r"(w) : "w"(ia)); mix(w);
    __asm__ volatile("umov %w0, %1.h[6]" : "=r"(w) : "w"(ia)); mix(w);
    __asm__ volatile("umov %w0, %1.s[3]" : "=r"(w) : "w"(ia)); mix(w);
    __asm__ volatile("mov %0, %1.d[1]" : "=r"(w) : "w"(ia)); mix(w);
    __asm__ volatile("smov %0, %1.b[15]" : "=r"(w) : "w"(ia)); mix(w);
    __asm__ volatile("smov %w0, %1.h[2]" : "=r"(w) : "w"(ia)); mix(w);
    __asm__ volatile("smov %0, %1.s[3]" : "=r"(w) : "w"(ia)); mix(w);
    __asm__ volatile("smov %0, %1.h[7]" : "=r"(w) : "w"(ia)); mix(w);
    __asm__ volatile("smov %w0, %1.b[0]" : "=r"(w) : "w"(ia)); mix(w);
    static u64 mem[24];
    for (int k = 0; k < 24; k++) mem[k] = rnd();
    u64 *p = mem, step = 16, k = 0;
    uint8x16_t v0 = ia, v1 = ib, v2 = ic, v3 = fa;
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld1 {v16.16b}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld1 {v16.8b, v17.8b}, [%4], #16" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld1 {v16.4s, v17.4s, v18.4s}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld1 {v16.2d, v17.2d, v18.2d, v19.2d}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld1 {v16.8h, v17.8h}, [%4], %5" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld1 {v16.4h, v17.4h, v18.4h, v19.4h}, [%4], #32" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st1 {v16.16b, v17.16b}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st1 {v16.8b}, [%4], #8" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st1 {v16.2s, v17.2s, v18.2s}, [%4], %5" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st1 {v16.2d, v17.2d, v18.2d, v19.2d}, [%4], #64" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ldr q16, [%4, %6, lsl #4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ldr q17, [%4, %6]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ldr d18, [%4, %w6, sxtw #3]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ldr s19, [%4, %6, lsl #2]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ldr b16, [%4, %6]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ldr h17, [%4, %w6, uxtw #1]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "str q16, [%4, %6, lsl #4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "str d17, [%4, %6]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "str s18, [%4, %w6, uxtw]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "str h19, [%4, %6, lsl #1]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "str b17, [%4, %w6, sxtw]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld2 {v16.16b, v17.16b}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld2 {v16.4h, v17.4h}, [%4], #16" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld3 {v16.4s, v17.4s, v18.4s}, [%4], %5" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld4 {v16.8b, v17.8b, v18.8b, v19.8b}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld4 {v16.2d, v17.2d, v18.2d, v19.2d}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld3 {v16.8h, v17.8h, v18.8h}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld2 {v16.2s, v17.2s}, [%4], #16" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st2 {v16.8h, v17.8h}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st3 {v16.16b, v17.16b, v18.16b}, [%4], #48" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st4 {v16.2s, v17.2s, v18.2s, v19.2s}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st2 {v16.2d, v17.2d}, [%4], %5" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st4 {v16.16b, v17.16b, v18.16b, v19.16b}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld1 {v16.b}[11], [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld1 {v17.h}[5], [%4], #2" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld2 {v16.s, v17.s}[3], [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld3 {v16.d, v17.d, v18.d}[1], [%4], #24" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld4 {v16.b, v17.b, v18.b, v19.b}[15], [%4], %5" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st1 {v16.s}[2], [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st2 {v16.h, v17.h}[7], [%4], #4" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st4 {v16.d, v17.d, v18.d, v19.d}[0], [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st3 {v16.b, v17.b, v18.b}[6], [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "st1 {v18.d}[1], [%4], #8" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld1r {v16.16b}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld1r {v17.4h}, [%4], #2" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld2r {v16.4s, v17.4s}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld3r {v16.2d, v17.2d, v18.2d}, [%4], %5" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld4r {v16.8b, v17.8b, v18.8b, v19.8b}, [%4], #4" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    p = mem + (rnd() & 3); k = rnd() & 3;
    __asm__ volatile("mov v16.16b, %0.16b\n\tmov v17.16b, %1.16b\n\tmov v18.16b, %2.16b\n\tmov v19.16b, %3.16b\n\t" "ld1r {v16.1d}, [%4]" "\n\tmov %0.16b, v16.16b\n\tmov %1.16b, v17.16b\n\tmov %2.16b, v18.16b\n\tmov %3.16b, v19.16b" : "+w"(v0), "+w"(v1), "+w"(v2), "+w"(v3), "+r"(p) : "r"(step), "r"(k) : "v16", "v17", "v18", "v19", "memory");
    mixv(v0); mixv(v1); mixv(v2); mixv(v3); mix(p - mem);
    for (int k = 0; k < 24; k++) mix(mem[k]);
}

int main(void) {
    h = 0;
    for (int i = 0; i < 20000; i++) scalar_double(pick_d(), pick_d(), pick_d());
    hex("double ", h);
    h = 0;
    for (int i = 0; i < 20000; i++) scalar_float(pick_f(), pick_f(), pick_f());
    hex("float ", h);
    h = 0;
    for (int i = 0; i < 20000; i++) flags(pick_d(), pick_d(), pick_d(), pick_f(), pick_f());
    hex("fpsr ", h);
    h = 0;
    for (int i = 0; i < 4000; i++) simd_ops();
    hex("simd ", h);
    h = 0;
    for (int k = 0; k < 20; k++) {
        for (int i = 0; i < 256; i++) {
            fa[i] = pick_f(); fb[i] = (float)(int)(rnd() >> 44); fc[i] = (float)(long)(rnd() >> 40) / 8.0f;
            ia[i] = (int)rnd(); ib[i] = (int)(rnd() >> 37); sa[i] = (short)rnd();
        }
        for (int i = 0; i < 128; i++) { da[i] = pick_d(); db[i] = (double)(long)(rnd() >> 30); }
        for (int i = 0; i < 512; i++) { ca[i] = (unsigned char)rnd(); cb[i] = (unsigned char)(rnd() >> 8); }
        vectorised();
    }
    hex("vector ", h);
    h = 0;
    for (int i = 0; i < 5000; i++) intrinsics(rnd(), rnd());
    hex("neon ", h);
    return 0;
}
