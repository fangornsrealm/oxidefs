# Out-of-tree build of the oxidefs in-kernel Rust module.
#
#   make            — build oxidefs.ko
#   sudo make insmod — load
#   sudo make rmmod  — unload
#
# KDIR: the /lib/modules build tree (6.18.50-2-lts) is the only one present on
# this host, but the running kernel is 6.18.50-1-lts. The kernel embeds its
# release string in module vermagic via include/generated/utsrelease.h, which
# is generated from the build tree's include/config/kernel.release (itself
# derived from the tree's localversion.* files → "-2-lts"), so we build
# against a patched copy of the tree (kernel/build-6.18.50-1-lts) with those
# two files rewritten to 6.18.50-1-lts. Create it with:
#
#   make -C /ssd/src/rust/zfs/oxidefs/kernel prep
#
# (see ../Makefile), or run `prep` manually. Do NOT point KDIR at the
# system tree unless its kernel.release already reads 6.18.50-1-lts.
#
# RUSTC: the tree's pre-built rust crate artifacts (rmeta) were compiled with
# the Arch rust package; rustc's E0514 metadata check compares the full
# version string (including the packager suffix), so the *distro* rustc must
# be used, not a rustup toolchain.

KDIR ?= /ssd/src/rust/zfs/oxidefs/kernel/build-6.18.50-1-lts
RUSTC ?= /usr/bin/rustc
PWD := $(shell pwd)

all:
	$(MAKE) -C $(KDIR) M=$(PWD) RUSTC=$(RUSTC) modules

clean:
	$(MAKE) -C $(KDIR) M=$(PWD) clean

insmod: all
	sudo insmod $(PWD)/oxidefs.ko

rmmod:
	sudo rmmod oxidefs
