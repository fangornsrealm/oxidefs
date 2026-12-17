# OxideFS

A rust reimplementation of [OpenZFS](https://github.com/OpenZFS/OpenZFS).

It is work in progress. Don't use this in production.

This code is currently completely written by an LLM (Qwen3.8-27B). The concept of the technology is well designed by the original developers. The architecture of this project is as complete as we can think of it. Repeatedly guiding the LLM in the correct direction and finding deviations from the requested goals are our contributions.

## Discussion

We see the problems that coding agents produce especially for aspiring coders who have to fight to be ahead of the LLMs. We don't have a final opinion on the topic. And we don't participate in flame-wars.

But in our opinion this code base has a value either way. As an extreme thought experiment:

  Even if we decided that every line of code is replaced with manually written, hand optimized code. In our experience it is much easier and quicker to do that based on a working, well documented and well tested project.

Also we neither had the funding nor the will to pay hundreds of people and force them to type tens of thousands of lines of boring test code and documentation. Forcing our graphics cards to do the work did not feel bad.

## Documentation

To get a full picture what is already implemented read the `PLAN` files. They are sorted in implementation order.

### TLDR

- OxideFS can open and use an OpenZFS pool with supported features. OpenZFS can open and use an OxideFS pool.
- The fuse driver exist and use the identical API to OpenZFS. A Linux and FreeBSD kernel module is in development.
- The IO layer is fully implemented with all checksums, compression and encryption algorhithms.
- The SPA layer currently supports single disk, mirror, RAIDZ[123], DRAID[123], and spare VDEVs (log/L2ARC and the `indirect`/remove subsystem are parity-refused, per `63_PLAN_vdev_types.md`).
- The ARC layer provides the caching.
- The DMU layer is implemented and handles permanent storage and the in-memory storage the unit tests use. It implements send/receive including resume.
- The ZAP layer is implemented and handles larger operation of big chunks of storage.
- The ZIL layer is implemented and provides the buffer for atomic write operations.
- The DSL layer is implemented and provides the dataset handling with snapshots, clones, scrub and rebuild, quota, reservation
- ZPL and ZVOLS are working and provide the POSIX filesystem and block storage.

## What to do with it

The whole idea for the project is to get a new bubble of well documented, readable, extensively tested code that implements the functionality. Where possible at all it is implemented in safe rust. Only the interfaces to C kernel code use FFI. Unit tests, integration test, parity tests with OpenZFS and a debugging / performance test harness are available.

Nobody uses this code for anything in production - and nobody should at this point. The code does what it needs to do. But that's about it. It uses existing crates with existing code reviews (we assume) but a lot of code was written from scratch.

As an example: AES-GCM 256 uses an existing crate. The other encryption standards are partly cobbled together or complete rewrites. So I would not trust them to be cryptographically secure! They are written in safe rust. So the borrow checker takes a lot of the mechanical work away. But that does not mean that there are no attackable code snippets or timing disparities that could be abused for direct or side-channel attacks.

A second counter argument is that performance was - on purpose - not considered at all. Readability over clever code. The performance of this implementation is purely relying on the compiler's optimizer.

In any case it is a tested base line. People interested in improving it can just start doing what they do best. And the unit tests should cover enough to be confident not to ruin functionality. If you can think of optimizations or test cases that are not covered, feel encouraged to submit them.

If you are interested, enjoy yourself and start hacking. Everything is renamed so there are no name collisions. Theoretically you can do this on any machine that has ZFS installed and they will not interfere. But if you plan to develop, use a machine or VM that is not dependent on a working ZFS. So if ZFS hangs while working on OxideFS pool you are still able to recover the necessary evidence before you reboot the machine.

## Why does it exist

We love working with and on ZFS. But we don't trust ourselves when working on C-code where every line of code feels like a grenade with a flaky trigger. ;-)

We don't know where the project will go. It is freshly hatched a few weeks ago. We plan to use it to learn and improve ourselves for the forseeable future.

We see a lot of potential for people who start with computer science to find a running system where they can learn and make a difference.

We also see a lot of potential for experienced computer scientists in security, encryption and performance tuning. There is a lot of karma to farm. ;-)

We would like to reach a point where we can confidently recommend this as an alternative code base to use in production and still get the full feature set of ZFS.

We plan to implement all current features of OpenZFS. Besides that we are open for suggestions.

- Porting to other OS?

- Test new algorithms for detail implementations?

- Have a specialized storage application that would benefit from a special access to raw block storage but still want all the other features of ZFS?

- Need a pool sized database where streaming data is categorized and stored for later analysis?

- ...

What would you do with self-healing, composable for the purpose block storage?

## Development

The cross compatibility tests need a working installation of OpenZFS. Be advised that it has happened three times that the ZFS kernel module hung in one of the tests. That has not happened since the parity tests do work cleanly. Nevertheless. Don't use a system with active ZFS storage to develop this! We use VMs with Arch Linux and LTS kernels (6.18.x) and OpenZFS 2.4.4 for development.

We are working on making the kernel module and the code overall usable on different versions of the kernel and have parity with different versions of OpenZFS. Not to speak of a FreeBSD port and possible other ports. Also we work on getting a machine online to test other OSes and versions. But possibilities to test are and will stay very limited. So if you use a different OS / version please test and if possible come back with fixes. Your contribution is appreciated.

## License

The Original code is licensed [CDDL](file:///LICENSE). We are not lawyers. We don't see obvious ways to change the license. So this codebase also is licensed CDDL.
