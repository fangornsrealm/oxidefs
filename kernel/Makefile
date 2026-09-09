# kernel/ — in-kernel Rust module build tooling.
#
#   prep       — (re)create the patched kernel build tree
#   all        — build oxidefs.ko
#   clean      — remove build artifacts (module objects, not the cached tree)

SRC_TREE ?= /lib/modules/6.18.50-2-lts/build
CACHE    := $(abspath $(dir $(lastword $(MAKEFILE_LIST)))/build-6.18.50-1-lts)
RELEASE  := 6.18.50-1-lts

.PHONY: prep all clean

prep:
	rm -rf $(CACHE)
	cp -a $(SRC_TREE) $(CACHE)
	rm -f  $(CACHE)/localversion.*
	echo $(RELEASE) > $(CACHE)/include/config/kernel.release
	printf '#define UTS_RELEASE "$(RELEASE)"\n' > $(CACHE)/include/generated/utsrelease.h

all: prep
	$(MAKE) -C $(CURDIR)/oxidefs-kmodule KDIR=$(CACHE)

clean:
	$(MAKE) -C $(CURDIR)/oxidefs-kmodule KDIR=$(CACHE) clean
