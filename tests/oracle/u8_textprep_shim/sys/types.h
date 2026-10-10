/* Oracle shim: the kernel types u8_textprep.c uses, mapped to host types.
 * (The real illumos <sys/types.h> cannot compile on this host.)
 */
#ifndef _ORACLE_SHIM_SYS_TYPES_H
#define _ORACLE_SHIM_SYS_TYPES_H

#include <stddef.h>
#include <stdint.h>

typedef unsigned char uchar_t;
typedef unsigned short u16;
typedef unsigned int u32;
typedef int boolean_t;

#ifndef B_TRUE
#define B_TRUE 1
#define B_FALSE 0
#endif

#endif
