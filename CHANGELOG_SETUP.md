
We are doing test driven development. We are aiming for a reference implementation in safe rust. When possible at all we will implement safe rust and thread-safe rust, performance be damned. Providing a known working, readable implementation and tests will make later performance tuning much easier anyway where it is still necessary after the optimizer has done it's work.

Take the tasks listed below and make detailed plans for each of them Write the plan into a file and prepare the smaller jobs to be marked as done when they are implemented and tested working.

Main goal is to create a linux kernel module in rust that implements all necessary functions for a linux filesytem with the proper C API. The module should be able to be loaded into the kernel by insmod or by libfuse as a Filesystem in Userspace. Use safe rust and thread-safe rust wherever it is possible. We use the C code of zfs (/ssd/srs/rust/zfs) as basis. we need to create a workspace project because ultimately the kernel module, the assisting libraries and the cmd/* programs belong together and have to be developed in unison. To avoid name collisions let's call the rust version OxideFS and the cli tools opool and ofs (later on odb and other tools). For the momemt we are going to ignore all the code that we do not need for a minimum viable product as defined by:

- create, status, destroy, import and export a pool
- single disk or mirror vdevs, attach disk to single disk, add another vdev
- create, list, destroy, mount, unmount dataset, 
- create, clone, destroy snapshot, 
- send / receive
- scrub / resilver

The following tasks should prepare us for effectively working with the giant C codebase: 

Create lookup table of all the structures and their children structures they own or have a pointer to. Sort it by the parent structure and store it to a file as a JSON format "parent: [ child1, child2, child2 ]". The children should appear in the order of their appearance in the struct. Duplicate structures should be preserved in the list.

Find the structs and functions exported to the linux kernel via EXPORT_SYMBOL macro. Store the list to a file sorted by the source file they are exported in. Write the list to a file.

Find the configurables of the C kernel module and write them into a file together with the path of the file they are exported in. Write the list to a file.

Modify the linux kernel module so it exports the functions from the file with the exported symbols and the configurables to the kernel.

Identify the structures that appear in the functions from the file with the exported functions. These structures need the identical C API to interface with the kernel. Create an identical rust representation of these structures. Additinally create a safe rust implementation of these structures where all pointers are replaced by Option<Arc<Mutex<child>>> to make the struct thread safe. The safe rust struct should have member functions to convert between the safe rust and the C API version.

Identify the structures that are intended for direct IO to the zpool. These structures need the identical C API to interface with the kernel. Create an identical rust representation of these structures. Additinally create a safe rust implementation of these structures where all pointers are replaced by Option<Arc<Mutex<child>>> to make the struct thread safe. The safe rust struct should have member functions to convert between the safe rust and the C API version.

From the existing safe rust structures recursively go through their children from the parent : children lookup table and create a safe rust implementation of the structures. Keep a list of already implemented structures in a file. All pointers are replaced by  Option<Arc<Mutex<child>>> to make the struct thread safe.

We will develop the code strictly by testing. We start with functinality of the opool cli tool which calls functions in the oxidefs fuse module C API, which calls safe rust functions in the module, which calls other functins in the module, and so on until the functionality is implemented and known to be working.
