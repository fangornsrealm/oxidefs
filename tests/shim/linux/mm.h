/* host-leg shim for <linux/mm.h> — get_user_pages/unpin_user_pages,
 * struct page, copy_from_user/copy_to_user, PAGE_SIZE. Stubs (the pool test
 * does not call the user-pin paths; these must compile). */
#ifndef _HOSTLEG_LINUX_MM_H
#define _HOSTLEG_LINUX_MM_H
#include <stddef.h>
#ifndef PAGE_SIZE
#define PAGE_SIZE 4096ul
#endif
struct page;
/* 6.18: get_user_pages is the 4-arg form (start, nr, flags, pages), the 4th
 * being a `struct page **` (the pinned pages array). */
long shim_get_user_pages(unsigned long start, unsigned long nr, unsigned int flags,
			struct page **pages);
long shim_unpin_user_pages(struct page **pages, unsigned long nr);
#define get_user_pages(start, nr, flags, pages) \
	shim_get_user_pages(start, nr, flags, pages)
#define unpin_user_pages(pa, nr)  shim_unpin_user_pages(pa, nr)
#ifndef FOLL_WRITE
#define FOLL_WRITE 1u
#endif
#ifndef FOLL_FORCE
#define FOLL_FORCE 2u
#endif
static inline unsigned long copy_from_user(void *to, const void *from, unsigned long n)
{ (void)to; (void)from; (void)n; return 0; }
static inline unsigned long copy_to_user(void *to, const void *from, unsigned long n)
{ (void)to; (void)from; (void)n; return 0; }
#endif
