# Benchmarks (`engine_bench`)

All figures below were measured on `tsql-lite-core` `v0.3.74` (`fix/scoping-binder-sqlsmith`, commit `48cef37`) on Apple Silicon with:

```bash
cargo bench -p tsql-lite-core --bench engine_bench -- --sample-count 10 --sample-size 1
```

## Full Suite Results (10 samples)

| Benchmark | Fastest | Median | Mean | Slowest |
|---|---:|---:|---:|---:|
| `bench_01_cold_db_new_and_select_1` | 5.457 us | **8.499 us** | 3.616 ms | 36.07 ms |
| `bench_02_parse_complex_procedure` | 10.66 us | **13.66 us** | 442.5 us | 4.287 ms |
| `bench_03_insert_500_rows` | 1.348 ms | **1.434 ms** | 2.198 ms | 9.136 ms |
| `bench_04_pk_point_lookup` | 11.95 us | **17.43 us** | 256.4 us | 2.393 ms |
| `bench_05_join_group_by_order_by` | 198.2 us | **205.8 us** | 294.5 us | 1.098 ms |
| `bench_06_hash_in_subquery` | 89.33 us | **96.41 us** | 157.4 us | 700.6 us |
| `bench_07_procedural_while_loop` | 74.33 us | **75.2 us** | 167.6 us | 983.4 us |
| `bench_08_for_json_path` | 47.2 us | **47.58 us** | 210.4 us | 1.67 ms |
| `bench_09_read_committed_select_in_tx` | 3.415 us | **3.645 us** | 4.52 us | 10.62 us |
| `bench_10_top_row_number_const_order_cross_join` | 1.231 ms | **1.327 ms** | 1.394 ms | 2.058 ms |
| `bench_11_window_row_number_const_order_2000_rows` | 1.232 ms | **1.265 ms** | 1.272 ms | 1.318 ms |
| `bench_12_create_unique_index_1500_rows` | 278.9 us | **286.4 us** | 306.1 us | 481.5 us |
| `bench_13_insert_1500_rows_with_unique_index` | 604 us | **623.7 us** | 629.5 us | 702.9 us |
| `bench_14_update_1500_rows_with_incoming_fk_catalog` | 1.522 ms | **1.58 ms** | 1.687 ms | 2.594 ms |
| `bench_15_not_exists_join_sys_objects` | 3.977 ms | **4.056 ms** | 4.085 ms | 4.377 ms |
| `bench_16_sys_all_columns_cross_join_top_1500` | 1.544 ms | **1.591 ms** | 1.643 ms | 1.989 ms |
| `bench_17_insert_900_single_rows_into_pk_table` | 869.5 us | **920.2 us** | 940.1 us | 1.18 ms |
| `bench_17b_insert_900_single_rows_no_pk` *(floor)* | 717.4 us | **750 us** | 755.6 us | 796.5 us |
| `bench_17c_insert_2500_single_rows_into_pk_table` | 2.455 ms | **2.525 ms** | 2.531 ms | 2.668 ms |
| `bench_18_delete_1_row_from_indexed_table` | 170.9 us | **190.2 us** | 189 us | 206.6 us |
| `bench_19_offset_10_fetch_5_from_5000_rows` | 362.8 us | **374.1 us** | 374 us | 390.2 us |
| `bench_20_distinct_aggregates_2500_rows` | 325.2 us | **341.6 us** | 344.9 us | 391 us |
| `bench_21_update_1500_child_rows_non_fk_col` | 1.503 ms | **1.607 ms** | 1.599 ms | 1.635 ms |
| `bench_22_merge_500_into_500_with_not_matched_by_source` | 324.3 us | **336.6 us** | 363.5 us | 599.8 us |
| `bench_23_window_with_scalar_subquery_500_rows` | 450.1 us | **486.9 us** | 486.3 us | 522.7 us |
| `bench_24_query_cte_view_over_3000_rows` | 690.5 us | **729 us** | 735.4 us | 780 us |
| `bench_25_btree_seek_range_10000_entries` | 374.7 ns | **437.7 ns** | 629.2 ns | 2.041 us |
| `bench_26_parse_nested_trim_depth_16` | 2.54 us | **2.645 us** | 4.37 us | 19.45 us |
| `bench_27_object_id_sys_columns_500_rows` | 170.1 us | **172.3 us** | 277 us | 1.211 ms |
| `bench_28_in_list_varchar_2000_rows` | 1.426 ms | **1.454 ms** | 1.461 ms | 1.504 ms |
| `bench_29_between_nullable_2000_rows` | 576.1 us | **598.1 us** | 603.8 us | 645.3 us |
| `bench_30_non_equi_right_join_100x200` | 2.86 ms | **3.028 ms** | 3.048 ms | 3.432 ms |
| `bench_31_non_equi_full_outer_join_100x200` | 2.805 ms | **3.025 ms** | 3.049 ms | 3.341 ms |
| `bench_32_window_rows_frame_1000_rows` | 1.632 ms | **1.706 ms** | 1.71 ms | 1.901 ms |
| `bench_33_projected_order_by_decimal_negate_1000_rows` | 190.3 us | **204.7 us** | 204.8 us | 221.9 us |
| `bench_34_scalar_subquery_correlated_500_rows` | 9.56 ms | **9.901 ms** | 9.835 ms | 9.991 ms |
| `bench_35_having_sum_and_case_1000_rows` | 84.49 us | **91.14 us** | 92.56 us | 116.4 us |
| `bench_36_cross_apply_1_to_1_500_rows` | 332.2 us | **348.2 us** | 350.5 us | 379.5 us |
| `bench_37_outer_apply_sparse_500_rows` | 4.085 ms | **4.25 ms** | 4.284 ms | 4.505 ms |
| `bench_38_btree_seek_varchar_10000_entries` | 165.7 ns | **166.7 ns** | 345.6 ns | 1.874 us |
| `bench_39_btree_seek_range_composite_5000_entries` | 3.165 us | **3.228 us** | 3.845 us | 8.999 us |
| `bench_40_btree_seek_range_full_10000_entries` | 263.3 us | **263.9 us** | 268.3 us | 283 us |
| `bench_41_persistent_db_varchar_index_seek_1000_rows` | 10.2 us | **11.64 us** | 28.77 us | 171.5 us |
| `bench_42_btree_seek_range_indices_full_10000_entries` | 56.87 us | **59.18 us** | 59.98 us | 70.12 us |
| `bench_43_try_catch_in_tx_50_loops_no_triggers` | 137 us | **141.4 us** | 187 us | 793.8 us |
| `bench_44_try_catch_in_tx_50_loops_persistent_no_triggers` | 849.5 us | **1.024 ms** | 1.048 ms | 1.435 ms |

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
| `v0.3.74` | `bench_36_cross_apply_1_to_1_500_rows` (`main` `35f8b45` A/B) | 380.6 us | 373.6 us | **1.02x** | `#[inline]` qualifier helpers, zero-alloc binder checks, single `WHERE` validation, and `FrameContext::skip_binding_check` inside `APPLY` loops (3-round interleaved median) |
| `v0.3.76` | `bench_44_try_catch_in_tx_50_loops_persistent_no_triggers` | 9.305 ms | 1.024 ms | **9.09x** | Guard `TRY...CATCH` `base_storage` snapshot seeding in `dispatch_paths.rs` behind enabled triggers or `ROLLBACK`/`CREATE TRIGGER` |
