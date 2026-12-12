/* host-leg shim for <linux/interrupt.h> — irqs_disabled(). The host test
 * controls the irqs-disabled flag via a global (test_irqs_dis). */
#ifndef _HOSTLEG_LINUX_INTERRUPT_H
#define _HOSTLEG_LINUX_INTERRUPT_H
extern bool test_irqs_dis;
static inline bool irqs_disabled(void) { return test_irqs_dis; }
#endif
