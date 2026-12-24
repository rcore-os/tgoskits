#define _GNU_SOURCE
#include <ctype.h>
#include <errno.h>
#include <locale.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

static void require(int cond, const char *msg) {
    if (!cond) {
        fprintf(stderr, "FAIL: %s (errno=%d: %s)\n", msg, errno, strerror(errno));
        exit(1);
    }
}

int main(void) {
    const char *loc = setlocale(LC_ALL, "C");
    require(loc != NULL, "setlocale(LC_ALL, C)");
    struct lconv *lc = localeconv();
    require(lc != NULL && lc->decimal_point != NULL && strcmp(lc->decimal_point, ".") == 0,
            "C locale decimal_point is '.'");
    require(strcoll("alpha", "beta") < 0, "strcoll ordering in C locale");
    require(toupper('a') == 'A' && tolower('Z') == 'z', "ctype case conversion");

    /* Exercise POSIX newlocale/uselocale/freelocale dynamic locale API. */
    locale_t c_loc = newlocale(LC_ALL_MASK, "C", (locale_t)0);
    require(c_loc != (locale_t)0, "newlocale(C)");
    locale_t prev = uselocale(c_loc);
    require(prev != (locale_t)0, "uselocale(c_loc)");
    require(strcoll_l("apple", "banana", c_loc) < 0, "strcoll_l with C locale");
    require(uselocale(prev) == c_loc, "restore previous locale");
    freelocale(c_loc);

    /* If C.UTF-8 locale data is present, also verify UTF-8 multibyte round-trip. */
    if (setlocale(LC_CTYPE, "C.UTF-8") != NULL) {
        const char utf8_src[] = "\xe4\xbd\xa0\xe5\xa5\xbd";
        mbstate_t st;
        memset(&st, 0, sizeof(st));
        wchar_t wc1 = 0, wc2 = 0;
        size_t n1 = mbrtowc(&wc1, utf8_src, 3, &st);
        size_t n2 = mbrtowc(&wc2, utf8_src + 3, 3, &st);
        require(n1 == 3 && wc1 == 0x4F60, "mbrtowc decodes U+4F60 in C.UTF-8");
        require(n2 == 3 && wc2 == 0x597D, "mbrtowc decodes U+597D in C.UTF-8");

        char out[8] = {0};
        memset(&st, 0, sizeof(st));
        size_t m1 = wcrtomb(out, wc1, &st);
        require(m1 == 3 && memcmp(out, "\xe4\xbd\xa0", 3) == 0, "wcrtomb round-trip in C.UTF-8");
        printf("locale test OK (C + C.UTF-8)\n");
    } else {
        printf("locale test OK (C)\n");
    }
    return 0;
}
