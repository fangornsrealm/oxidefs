/*
 * One-off: sizeof/offsetof for dsl_dataset_phys_t / dsl_dir_phys_t from the
 * REAL fork headers (the l3x `dd_clones` / `ds_next_clones_obj` offset
 * question). Build like abi_probe.c.
 */
#define	_GNU_SOURCE
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

#include <sys/dsl_dataset.h>
#include <sys/dsl_dir.h>

int main(void)
{
	printf("sizeof_dsl_dataset_phys_t=%zu\n", sizeof (dsl_dataset_phys_t));
	printf("ds_dir_obj=%zu\n", offsetof (dsl_dataset_phys_t, ds_dir_obj));
	printf("ds_prev_snap_obj=%zu\n", offsetof (dsl_dataset_phys_t, ds_prev_snap_obj));
	printf("ds_prev_snap_txg=%zu\n", offsetof (dsl_dataset_phys_t, ds_prev_snap_txg));
	printf("ds_next_snap_obj=%zu\n", offsetof (dsl_dataset_phys_t, ds_next_snap_obj));
	printf("ds_snapnames_zapobj=%zu\n", offsetof (dsl_dataset_phys_t, ds_snapnames_zapobj));
	printf("ds_num_children=%zu\n", offsetof (dsl_dataset_phys_t, ds_num_children));
	printf("ds_creation_time=%zu\n", offsetof (dsl_dataset_phys_t, ds_creation_time));
	printf("ds_creation_txg=%zu\n", offsetof (dsl_dataset_phys_t, ds_creation_txg));
	printf("ds_deadlist_obj=%zu\n", offsetof (dsl_dataset_phys_t, ds_deadlist_obj));
	printf("ds_referenced_bytes=%zu\n", offsetof (dsl_dataset_phys_t, ds_referenced_bytes));
	printf("ds_compressed_bytes=%zu\n", offsetof (dsl_dataset_phys_t, ds_compressed_bytes));
	printf("ds_uncompressed_bytes=%zu\n", offsetof (dsl_dataset_phys_t, ds_uncompressed_bytes));
	printf("ds_unique_bytes=%zu\n", offsetof (dsl_dataset_phys_t, ds_unique_bytes));
	printf("ds_fsid_guid=%zu\n", offsetof (dsl_dataset_phys_t, ds_fsid_guid));
	printf("ds_guid=%zu\n", offsetof (dsl_dataset_phys_t, ds_guid));
	printf("ds_flags=%zu\n", offsetof (dsl_dataset_phys_t, ds_flags));
	printf("ds_bp=%zu\n", offsetof (dsl_dataset_phys_t, ds_bp));
	printf("ds_next_clones_obj=%zu\n", offsetof (dsl_dataset_phys_t, ds_next_clones_obj));
	printf("ds_props_obj=%zu\n", offsetof (dsl_dataset_phys_t, ds_props_obj));
	printf("ds_userrefs_obj=%zu\n", offsetof (dsl_dataset_phys_t, ds_userrefs_obj));
	printf("ds_pad=%zu\n", offsetof (dsl_dataset_phys_t, ds_pad));

	printf("sizeof_dsl_dir_phys_t=%zu\n", sizeof (dsl_dir_phys_t));
	printf("dd_creation_time=%zu\n", offsetof (dsl_dir_phys_t, dd_creation_time));
	printf("dd_head_dataset_obj=%zu\n", offsetof (dsl_dir_phys_t, dd_head_dataset_obj));
	printf("dd_parent_obj=%zu\n", offsetof (dsl_dir_phys_t, dd_parent_obj));
	printf("dd_origin_obj=%zu\n", offsetof (dsl_dir_phys_t, dd_origin_obj));
	printf("dd_child_dir_zapobj=%zu\n", offsetof (dsl_dir_phys_t, dd_child_dir_zapobj));
	printf("dd_used_bytes=%zu\n", offsetof (dsl_dir_phys_t, dd_used_bytes));
	printf("dd_props_zapobj=%zu\n", offsetof (dsl_dir_phys_t, dd_props_zapobj));
	printf("dd_flags=%zu\n", offsetof (dsl_dir_phys_t, dd_flags));
	printf("dd_used_breakdown=%zu\n", offsetof (dsl_dir_phys_t, dd_used_breakdown));
	printf("dd_clones=%zu\n", offsetof (dsl_dir_phys_t, dd_clones));
	printf("dd_pad=%zu\n", offsetof (dsl_dir_phys_t, dd_pad));
	return (0);
}
