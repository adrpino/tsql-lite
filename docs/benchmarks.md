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
| `bench_18_delete_1_row_from_indexed_table` | 191.5 us | **197.9 us** | 217.5 us | 398.9 us |
| `bench_19_offset_10_fetch_5_from_5000_rows` | 376.4 us | **379.3 us** | 385.8 us | 441 us |
| `bench_20_distinct_aggregates_2500_rows` | 542.9 us | **545.8 us** | 553.1 us | 624 us |
| `bench_21_update_1500_child_rows_non_fk_col` | 1.867 ms | **1.893 ms** | 1.902 ms | 1.969 ms |
| `bench_22_merge_500_into_500_with_not_matched_by_source` | 320 us | **326.1 us** | 333.6 us | 405.7 us |
| `bench_23_window_with_scalar_subquery_500_rows` | 616.3 us | **630.1 us** | 640.3 us | 752 us |
| `bench_24_query_cte_view_over_3000_rows` | 691.2 us | **740.9 us** | 734.6 us | 759 us |
| `bench_25_btree_seek_range_10000_entries` | 457.2 ns | **520.2 ns** | 703.3 ns | 2.207 us |
| `bench_26_parse_nested_trim_depth_16` | 5.124 us | **7.853 us** | 64.54 us | 566.1 us |
| `bench_27_object_id_sys_columns_500_rows` | 269.6 us | **270.7 us** | 288.5 us | 440.4 us |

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
| `v0.3.47` | `bench_18_delete_1_row_from_indexed_table` | 394.3 us | 197.9 us | **1.99x** | Capture deleted row values during visit instead of full-table `get_rows()` clone (+ `Storage::row_count` for `INSERT`) |
| `v0.3.47` | `bench_19_offset_10_fetch_5_from_5000_rows` | 486.0 us | 379.3 us | **1.28x** | Move `OFFSET`/`FETCH` window in place instead of cloning trailing slice via `.to_vec()` |
| `v0.3.47` | `bench_20_distinct_aggregates_2500_rows` | 49.75 ms | 545.8 us | **91.2x** | `SqlHashKey`-based O(N) `dedup_aggregate_values` & `COUNT(DISTINCT)` (with mixed `Float`/DTO fallback) |
| `v0.3.47` | `bench_21_update_1500_child_rows_non_fk_col` | 11.50 ms | 1.893 ms | **6.08x** | Skip outgoing FK validation on `UPDATE` when referencing columns are unchanged |
| `v0.3.47` | `bench_22_merge_500_into_500_with_not_matched_by_source` | 164.5 ms | 326.1 us | **504.4x** | Hash-join equi-join `ON` predicates, hoisted `Arc<TableDef>` contexts, and single-pass `target_matched` |
| `v0.3.47` | `bench_23_window_with_scalar_subquery_500_rows` | 1.539 ms | 630.1 us | **2.44x** | Drop `window_context` on `RowContext::fork`, wrap `CteTable` in `Arc`, remove double subquery fork |
| `v0.3.47` | `bench_24_query_cte_view_over_3000_rows` | 901.9 us | 740.9 us | **1.22x** | Read-only `try_execute_readonly_with_cte` skips `catalog`/`storage` `clone_boxed()` for CTE views & iTVFs |
| `v0.3.47` | `bench_25_btree_seek_range_10000_entries` | 29.85 us | 520.2 ns | **57.4x** | Use `BTreeMap::range` instead of scanning the full B-tree |
| `v0.3.48` | `bench_26_parse_nested_trim_depth_16` | 5.883 ms | 7.853 us | **749x** | Single-pass `TRIM(...)` parsing eliminates exponential O(2^d) backtracking |
| `v0.3.48` | `bench_27_object_id_sys_columns_500_rows` | 394.6 us | 270.7 us | **1.46x** | `virtual_table_exists` skips both `TableDef` allocation and row materialization |
