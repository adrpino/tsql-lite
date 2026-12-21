# Benchmarks (`engine_bench`)

All figures below were measured on `tsql-lite-core` `v0.3.46` (`perf/single-row-unique-key-cache`, commit `aa47ca8`) on Apple Silicon with:

```bash
cargo bench -p tsql-lite-core --bench engine_bench -- --sample-count 10 --sample-size 1
```

## Full Suite Results (10 samples)

| Benchmark | Fastest | Median | Mean | Slowest |
|---|---:|---:|---:|---:|
| `bench_01_cold_db_new_and_select_1` | 6.332 us | **7.707 us** | 20.23 us | 129.1 us |
| `bench_02_parse_complex_procedure` | 9.332 us | **11.41 us** | 21.09 us | 103.9 us |
| `bench_03_insert_500_rows` | 1.411 ms | **1.429 ms** | 1.472 ms | 1.705 ms |
| `bench_04_pk_point_lookup` | 11.66 us | **11.97 us** | 20.53 us | 92.83 us |
| `bench_05_join_group_by_order_by` | 258.8 us | **273 us** | 278.8 us | 338.5 us |
| `bench_06_hash_in_subquery` | 111.8 us | **118.9 us** | 131.8 us | 234.4 us |
| `bench_07_procedural_while_loop` | 59.95 us | **65.89 us** | 68.01 us | 88.7 us |
| `bench_08_for_json_path` | 37.74 us | **41.91 us** | 52.77 us | 160.7 us |
| `bench_09_read_committed_select_in_tx` | 3.249 us | **3.728 us** | 5.158 us | 17.83 us |
| `bench_10_top_row_number_const_order_cross_join` | 1.302 ms | **1.326 ms** | 1.337 ms | 1.451 ms |
| `bench_11_window_row_number_const_order_2000_rows` | 1.286 ms | **1.299 ms** | 1.303 ms | 1.322 ms |
| `bench_12_create_unique_index_1500_rows` | 261.4 us | **272.1 us** | 281.1 us | 330.8 us |
| `bench_13_insert_1500_rows_with_unique_index` | 612.5 us | **634.4 us** | 639.2 us | 684.5 us |
| `bench_14_update_1500_rows_with_incoming_fk_catalog` | 1.696 ms | **1.719 ms** | 1.734 ms | 1.865 ms |
| `bench_15_not_exists_join_sys_objects` | 4.043 ms | **4.069 ms** | 4.127 ms | 4.44 ms |
| `bench_16_sys_all_columns_cross_join_top_1500` | 1.557 ms | **1.635 ms** | 1.645 ms | 1.791 ms |
| `bench_17_insert_900_single_rows_into_pk_table` | 913 us | **949.6 us** | 953.3 us | 1.021 ms |
| `bench_17b_insert_900_single_rows_no_pk` *(floor)* | 715.7 us | **735.4 us** | 734.6 us | 761.2 us |
| `bench_17c_insert_2500_single_rows_into_pk_table` | 2.526 ms | **2.572 ms** | 2.571 ms | 2.638 ms |

## Recent Optimization History (Before / After Medians)

| Release | Benchmark | Before | After | Speedup | Change |
|---|---|---:|---:|---:|---|
| `v0.3.44` | `bench_12_create_unique_index_1500_rows` | 19.17 ms | 272.1 us | **70.5x** | Hash-set duplicate detection instead of pairwise scan |
| `v0.3.44` | `bench_13_insert_1500_rows_with_unique_index` | 20.13 ms | 634.4 us | **31.7x** | Statement-scoped `UniqueIndexBatchValidator` |
| `v0.3.44` | `bench_14_update_1500_rows_with_incoming_fk_catalog` | 42.61 ms | 1.719 ms | **24.8x** | Single-pass incoming FK plan + O(1) `UniqueBatchValidator` UPDATE checks |
| `v0.3.45` | `bench_15_not_exists_join_sys_objects` | 6.076 ms | 4.069 ms | **1.49x** | Schema-only semi-join shape probing + `Arc`-shared statement-scoped virtual table cache |
| `v0.3.45` | `bench_16_sys_all_columns_cross_join_top_1500` | 2.801 ms | 1.635 ms | **1.71x** | Statement-scoped `SharedVirtualRows` (`Arc<Vec<Arc<StoredRow>>>`) |
| `v0.3.46` | `bench_17_insert_900_single_rows_into_pk_table` | 18.24 ms | 949.6 us | **19.2x** | Lazy per-table `InMemoryStorage.unique_cache` + `enforce_unique_indexes_on_single_insert` |
| `v0.3.46` | `bench_17c_insert_2500_single_rows_into_pk_table` | 116.6 ms | 2.572 ms | **45.3x** | O(N^2) -> O(N) scaling (`is_empty()` fast path keeps `bench_17b` at baseline) |
