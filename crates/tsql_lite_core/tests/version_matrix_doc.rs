use std::path::PathBuf;

use tsql_lite_core::version_matrix::render_version_matrix_markdown;

fn matrix_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("docs")
        .join("version-matrix.md")
}

#[test]
fn version_matrix_doc_is_up_to_date() {
    let generated = render_version_matrix_markdown();
    let path = matrix_path();

    if std::env::var_os("UPDATE_DOCS").is_some() {
        std::fs::write(&path, &generated).expect("write docs/version-matrix.md");
        return;
    }

    let existing = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "missing {} ({e}); run: UPDATE_DOCS=1 cargo test -p tsql-lite-core --test version_matrix_doc",
            path.display()
        )
    });

    assert_eq!(
        existing, generated,
        "docs/version-matrix.md is out of date with the live registries; run: UPDATE_DOCS=1 cargo test -p tsql-lite-core --test version_matrix_doc"
    );
}
