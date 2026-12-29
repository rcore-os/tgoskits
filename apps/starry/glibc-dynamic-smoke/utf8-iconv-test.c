#define _GNU_SOURCE
#include <errno.h>
#include <iconv.h>
#include <locale.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>
#include <wctype.h>

#define FAIL(fmt, ...)                                              \
    do {                                                            \
        fprintf(stderr, "FAIL: " fmt "\n", ##__VA_ARGS__);          \
        return 1;                                                   \
    } while (0)

static int check_mb_roundtrip(const char *utf8_seq, wchar_t expected_wc)
{
    mbstate_t st;
    memset(&st, 0, sizeof(st));
    wchar_t wc = 0;
    size_t n = mbrtowc(&wc, utf8_seq, strlen(utf8_seq), &st);
    if (n != strlen(utf8_seq) || wc != expected_wc) {
        FAIL("mbrtowc failed for U+%04X: n=%zu wc=U+%04X",
             (unsigned)expected_wc, n, (unsigned)wc);
    }
    char out[8] = {0};
    memset(&st, 0, sizeof(st));
    size_t m = wcrtomb(out, wc, &st);
    if (m != strlen(utf8_seq) || memcmp(out, utf8_seq, m) != 0) {
        FAIL("wcrtomb roundtrip mismatch for U+%04X", (unsigned)expected_wc);
    }
    return 0;
}

int main(void)
{
    /* 1. Require real C.UTF-8 locale (no silent fallback to C). */
    const char *loc = setlocale(LC_ALL, "C.UTF-8");
    if (!loc) {
        FAIL("setlocale(LC_ALL, \"C.UTF-8\") returned NULL (missing locale data?)");
    }
    if (MB_CUR_MAX < 4) {
        FAIL("C.UTF-8 MB_CUR_MAX=%zu (expected >= 4)", (size_t)MB_CUR_MAX);
    }
    printf("PASS: real glibc C.UTF-8 locale active (%s, MB_CUR_MAX=%zu)\n",
           loc, (size_t)MB_CUR_MAX);

    /* 2. Multibyte UTF-8 roundtrip (2-, 3-, and 4-byte code points) + wctype. */
    if (check_mb_roundtrip("\xCE\xA9", (wchar_t)0x03A9) != 0) return 1;        /* Ω */
    if (check_mb_roundtrip("\xE4\xB8\xAD", (wchar_t)0x4E2D) != 0) return 1;    /* 中 */
    if (check_mb_roundtrip("\xF0\x9F\x9A\x80", (wchar_t)0x1F680) != 0) return 1; /* 🚀 */
    if (!iswalpha((wint_t)0x03C9) || towupper((wint_t)0x03C9) != (wint_t)0x03A9) {
        FAIL("wctype failed for Greek omega");
    }
    locale_t l = newlocale(LC_ALL_MASK, "C.UTF-8", (locale_t)0);
    if (!l) {
        FAIL("newlocale(C.UTF-8) failed: %s", strerror(errno));
    }
    if (strcoll_l("alpha", "beta", l) >= 0) {
        freelocale(l);
        FAIL("strcoll_l(C.UTF-8) ordering failed");
    }
    freelocale(l);
    printf("PASS: C.UTF-8 mbrtowc/wcrtomb/wctype/strcoll_l\n");

    /* 3. iconv UTF-8 <-> UTF-16LE (loads glibc gconv UTF-16.so dynamically). */
    const char src[] = "Hi\xE4\xB8\x96\xE7\x95\x8C"; /* "Hi世界" */
    const unsigned char expected_u16le[] = {
        'H', 0x00, 'i', 0x00,
        0x16, 0x4E, /* 世 U+4E16 */
        0x4C, 0x75  /* 界 U+754C */
    };

    iconv_t cd = iconv_open("UTF-16LE", "UTF-8");
    if (cd == (iconv_t)-1) {
        FAIL("iconv_open(UTF-16LE, UTF-8) failed: %s", strerror(errno));
    }
    char inbuf_storage[sizeof(src)];
    memcpy(inbuf_storage, src, sizeof(src));
    char *inptr = inbuf_storage;
    size_t inleft = strlen(src);
    unsigned char u16buf[32] = {0};
    char *outptr = (char *)u16buf;
    size_t outleft = sizeof(u16buf);
    if (iconv(cd, &inptr, &inleft, &outptr, &outleft) == (size_t)-1 || inleft != 0) {
        int e = errno;
        iconv_close(cd);
        FAIL("iconv UTF-8 -> UTF-16LE failed: %s", strerror(e));
    }
    size_t u16len = sizeof(u16buf) - outleft;
    iconv_close(cd);
    if (u16len != sizeof(expected_u16le)
        || memcmp(u16buf, expected_u16le, sizeof(expected_u16le)) != 0) {
        FAIL("iconv UTF-16LE output mismatch (len=%zu)", u16len);
    }

    iconv_t cd_back = iconv_open("UTF-8", "UTF-16LE");
    if (cd_back == (iconv_t)-1) {
        FAIL("iconv_open(UTF-8, UTF-16LE) failed: %s", strerror(errno));
    }
    char *in2 = (char *)u16buf;
    size_t in2left = u16len;
    char backbuf[32] = {0};
    char *out2 = backbuf;
    size_t out2left = sizeof(backbuf) - 1;
    if (iconv(cd_back, &in2, &in2left, &out2, &out2left) == (size_t)-1 || in2left != 0) {
        int e = errno;
        iconv_close(cd_back);
        FAIL("iconv UTF-16LE -> UTF-8 failed: %s", strerror(e));
    }
    iconv_close(cd_back);
    if (strcmp(backbuf, src) != 0) {
        FAIL("iconv reverse roundtrip mismatch: got '%s'", backbuf);
    }
    printf("PASS: glibc iconv UTF-8 <-> UTF-16LE (gconv dynamic module)\n");
    printf("UTF8_ICONV_TEST_OK\n");
    return 0;
}
