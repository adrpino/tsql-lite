use tsql_lite_core::{parse_sql, DbError, Engine};

fn make_abs_chain(depth: usize) -> String {
    let mut sql = "1".to_string();
    for _ in 0..depth {
        sql = format!("ABS({})", sql);
    }
    sql
}

#[test]
fn test_parser_recursion_limit() {
    // Run on a 16 MiB stack so unoptimized debug builds (e.g. macOS 2 MiB default)
    // hit the parser's recursion guard instead of overflowing the OS stack.
    let handle = std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let sql = format!("SELECT {}", make_abs_chain(64));
            let result = parse_sql(&sql);
            match result {
                Err(DbError::Parse(msg)) => {
                    assert!(msg.contains("recursion limit exceeded"));
                }
                _ => panic!("Expected parser recursion depth error, got {:?}", result),
            }
        })
        .expect("spawn test thread");
    handle.join().expect("parser recursion test panicked");
}

#[test]
fn test_executor_recursion_limit_safe() {
    let engine = Engine::new();

    // Test a depth that is safe for both parser and evaluator.
    let sql = format!("SELECT {}", make_abs_chain(2));

    let stmt = parse_sql(&sql).expect("Should pass parser at depth 2");
    let result = engine.execute(stmt);

    assert!(result.is_ok(), "Expected OK for depth 2, got {:?}", result);
}
