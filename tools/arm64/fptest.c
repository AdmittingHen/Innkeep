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
