# Benchmarks (`engine_bench`)

All figures below were measured on `tsql-lite-core` `v0.3.49` (`fix/update-merge-inline-index`, commit `32b80d8`) on Apple Silicon with:

```bash
cargo bench -p tsql-lite-core --bench engine_bench -- --sample-count 10 --sample-size 1
```

## Full Suite Results (10 samples)

| Benchmark | Fastest | Median | Mean | Slowest |
|---|---:|---:|---:|---:|
| `bench_01_cold_db_new_and_select_1` | 7.583 us | **12.95 us** | 139.3 us | 1.275 ms |
| `bench_02_parse_complex_procedure` | 12.83 us | **16.41 us** | 53 us | 381.3 us |
| `bench_03_insert_500_rows` | 1.5 ms | **1.685 ms** | 1.762 ms | 2.388 ms |
| `bench_04_pk_point_lookup` | 13.91 us | **14.2 us** | 30.68 us | 174.9 us |
| `bench_05_join_group_by_order_by` | 276.9 us | **286.7 us** | 303.9 us | 460 us |
| `bench_06_hash_in_subquery` | 122 us | **127.1 us** | 137.9 us | 237.1 us |
| `bench_07_procedural_while_loop` | 64.58 us | **64.95 us** | 74.63 us | 157.3 us |
| `bench_08_for_json_path` | 43.54 us | **44.1 us** | 58.91 us | 190.2 us |
| `bench_09_read_committed_select_in_tx` | 3.749 us | **3.978 us** | 4.641 us | 9.832 us |
| `bench_10_top_row_number_const_order_cross_join` | 1.372 ms | **1.408 ms** | 1.44 ms | 1.644 ms |
| `bench_11_window_row_number_const_order_2000_rows` | 1.395 ms | **1.426 ms** | 1.428 ms | 1.481 ms |
| `bench_12_create_unique_index_1500_rows` | 297.3 us | **303.8 us** | 307.7 us | 343.7 us |
| `bench_13_insert_1500_rows_with_unique_index` | 675.4 us | **692.8 us** | 708.8 us | 778.6 us |
| `bench_14_update_1500_rows_with_incoming_fk_catalog` | 1.741 ms | **1.785 ms** | 1.793 ms | 1.97 ms |
| `bench_15_not_exists_join_sys_objects` | 4.137 ms | **4.204 ms** | 4.216 ms | 4.334 ms |
| `bench_16_sys_all_columns_cross_join_top_1500` | 1.763 ms | **1.785 ms** | 1.808 ms | 2.046 ms |
| `bench_17_insert_900_single_rows_into_pk_table` | 940 us | **964.6 us** | 975.9 us | 1.064 ms |
| `bench_17b_insert_900_single_rows_no_pk` *(floor)* | 744 us | **762.7 us** | 767.9 us | 820.2 us |
| `bench_17c_insert_2500_single_rows_into_pk_table` | 2.562 ms | **2.582 ms** | 2.589 ms | 2.647 ms |
| `bench_18_delete_1_row_from_indexed_table` | 192.3 us | **200.9 us** | 202.4 us | 217.8 us |
| `bench_19_offset_10_fetch_5_from_5000_rows` | 381.8 us | **385 us** | 386.5 us | 397.2 us |
| `bench_20_distinct_aggregates_2500_rows` | 551 us | **555.9 us** | 560.9 us | 609.2 us |
| `bench_21_update_1500_child_rows_non_fk_col` | 1.803 ms | **1.861 ms** | 1.873 ms | 1.941 ms |
| `bench_22_merge_500_into_500_with_not_matched_by_source` | 363.4 us | **388.1 us** | 390.2 us | 438.2 us |
| `bench_23_window_with_scalar_subquery_500_rows` | 608.8 us | **617.6 us** | 624.9 us | 703.2 us |
| `bench_24_query_cte_view_over_3000_rows` | 742.7 us | **754.7 us** | 756.6 us | 777.1 us |
| `bench_25_btree_seek_range_10000_entries` | 458.7 ns | **458.7 ns** | 671 ns | 2.166 us |
| `bench_26_parse_nested_trim_depth_16` | 2.957 us | **3.103 us** | 4.37 us | 15.2 us |
| `bench_27_object_id_sys_columns_500_rows` | 187.1 us | **189.7 us** | 194.7 us | 239.5 us |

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
| `v0.3.49` | `bench_22_merge_500_into_500_with_not_matched_by_source` | 326.1 us | 388.1 us | *+62 us* | Adds atomic `NOT NULL` / `CHECK` / `PK` / `UNIQUE` / unique-index validation (still **424x** faster than `v0.3.46`'s 164.5 ms) |
