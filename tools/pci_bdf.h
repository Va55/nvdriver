// SPDX-License-Identifier: MIT
#ifndef NV_RS_TOOLS_PCI_BDF_H
#define NV_RS_TOOLS_PCI_BDF_H

#include <string.h>

/* Canonical PCI BDF, with a 16-bit domain and no shortened aliases. */
static inline int valid_bdf(const char *s) {
    if (!s || strlen(s) != 12 || s[4] != ':' || s[7] != ':' || s[10] != '.')
        return 0;
    for (size_t i = 0; i < 12; ++i) {
        if (i == 4 || i == 7 || i == 10) continue;
        if (!strchr("0123456789abcdefABCDEF", s[i])) return 0;
    }
    return s[8] <= '1' && s[8] >= '0' && s[11] >= '0' && s[11] <= '7';
}

#endif
