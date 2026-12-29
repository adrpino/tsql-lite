use std::fmt::Write as _;

use crate::executor::aggregates::REGISTERED_AGGREGATES;
use crate::executor::metadata::system_vars::registered_system_variable_names;
use crate::executor::scalar::builtin_registry::registered_builtin_entries;
use crate::version::SqlServerVersion;

struct FeatureRow {
    name: &'static str,
    min_version: SqlServerVersion,
    note: &'static str,
}

const TVF_FEATURES: &[FeatureRow] = &[
    FeatureRow {
        name: "OPENJSON",
        min_version: SqlServerVersion::Sql2019,
        note: "Default schema and explicit `WITH (...)` schema",
    },
    FeatureRow {
        name: "STRING_SPLIT(s, sep)",
        min_version: SqlServerVersion::Sql2019,
        note: "2-arg form",
    },
    FeatureRow {
        name: "STRING_SPLIT(s, sep, enable_ordinal)",
        min_version: SqlServerVersion::Sql2022,
        note: "3-arg form (`Msg 8144` on 2019)",
    },
    FeatureRow {
        name: "GENERATE_SERIES(start, stop [, step])",
        min_version: SqlServerVersion::Sql2022,
        note: "`Msg 208` on 2019",
    },
    FeatureRow {
        name: "OPENXML",
        min_version: SqlServerVersion::Sql2019,
        note: "With `sp_xml_preparedocument` / `sp_xml_removedocument`",
    },
    FeatureRow {
        name: "FN_LISTEXTENDEDPROPERTY",
        min_version: SqlServerVersion::Sql2019,
        note: "Database, schema, object, and column extended properties",
    },
];

const OVERLOAD_SYNTAX_AND_TYPES: &[FeatureRow] = &[
    FeatureRow {
        name: "ISJSON(expr, type)",
        min_version: SqlServerVersion::Sql2022,
        note: "2-arg form (`VALUE`/`ARRAY`/`OBJECT`/`SCALAR`, `Msg 174` on 2019)",
    },
    FeatureRow {
        name: "LTRIM(s, chars) / RTRIM(s, chars)",
        min_version: SqlServerVersion::Sql2022,
        note: "2-arg forms (`Msg 174` on 2019)",
    },
    FeatureRow {
        name: "TRIM(chars FROM s)",
        min_version: SqlServerVersion::Sql2019,
        note: "Standard SQL Server 2017+ syntax",
    },
    FeatureRow {
        name: "TRIM(s, chars)",
        min_version: SqlServerVersion::Sql2022,
        note: "2-arg comma form (`Msg 174` on 2019)",
    },
    FeatureRow {
        name: "TRIM(LEADING|TRAILING|BOTH ...)",
        min_version: SqlServerVersion::Sql2022,
        note: "Mode keyword form (`Msg 102` on 2019)",
    },
    FeatureRow {
        name: "WINDOW w AS (...)",
        min_version: SqlServerVersion::Sql2022,
        note: "Named window clause (`Msg 102` on 2019)",
    },
    FeatureRow {
        name: "IGNORE NULLS / RESPECT NULLS",
        min_version: SqlServerVersion::Sql2022,
        note: "Window null-treatment clause (`Msg 10753` on 2019)",
    },
    FeatureRow {
        name: "VECTOR(n)",
        min_version: SqlServerVersion::Sql2025,
        note: "`Msg 2715` on DDL/`DECLARE`, `Msg 243` on `CAST` before 2025",
    },
];

const WINDOW_FUNCTIONS: &[FeatureRow] = &[
    FeatureRow { name: "ROW_NUMBER", min_version: SqlServerVersion::Sql2019, note: "" },
    FeatureRow { name: "RANK", min_version: SqlServerVersion::Sql2019, note: "" },
    FeatureRow { name: "DENSE_RANK", min_version: SqlServerVersion::Sql2019, note: "" },
    FeatureRow { name: "NTILE", min_version: SqlServerVersion::Sql2019, note: "" },
    FeatureRow { name: "LAG", min_version: SqlServerVersion::Sql2019, note: "" },
    FeatureRow { name: "LEAD", min_version: SqlServerVersion::Sql2019, note: "" },
    FeatureRow { name: "FIRST_VALUE", min_version: SqlServerVersion::Sql2019, note: "" },
    FeatureRow { name: "LAST_VALUE", min_version: SqlServerVersion::Sql2019, note: "" },
    FeatureRow { name: "PERCENT_RANK", min_version: SqlServerVersion::Sql2019, note: "" },
    FeatureRow { name: "CUME_DIST", min_version: SqlServerVersion::Sql2019, note: "" },
    FeatureRow { name: "PERCENTILE_CONT", min_version: SqlServerVersion::Sql2019, note: "" },
    FeatureRow { name: "PERCENTILE_DISC", min_version: SqlServerVersion::Sql2019, note: "" },
];

struct MissingRow {
    name: &'static str,
    category: &'static str,
    note: &'static str,
}

const KNOWN_MISSING: &[MissingRow] = &[
    MissingRow { name: "OPENROWSET", category: "TVF", note: "External data source" },
    MissingRow { name: "OPENQUERY", category: "TVF", note: "Linked server" },
    MissingRow { name: "OPENDATASOURCE", category: "TVF", note: "External data source" },
    MissingRow { name: "CHANGETABLE", category: "TVF", note: "Change Tracking" },
    MissingRow { name: "CONTAINSTABLE", category: "TVF", note: "Full-text search TVF (predicate only)" },
    MissingRow { name: "FREETEXTTABLE", category: "TVF", note: "Full-text search TVF (predicate only)" },
    MissingRow { name: "CERT_ID", category: "Scalar", note: "Certificate crypto surface" },
    MissingRow { name: "Multi-login auth", category: "Server", note: "Single CLI `--user`/`--password`" },
    MissingRow { name: "Concurrent MARS", category: "TDS", note: "Atomic framing only; no concurrent `SMP_DATA` execution" },
    MissingRow { name: "ENVCHANGE_DATABASE on reset", category: "TDS", note: "`sp_reset_connection` / `STATUS_RESET`" },
    MissingRow { name: "Cost-based optimizer / SHOWPLAN", category: "Engine", note: "No physical B-tree clustering or partition routing" },
    MissingRow { name: "BULK INSERT native/FORMATFILE", category: "DML", note: "CSV/UTF-8/widechar file load works" },
];

fn ver_cell(min_ver: SqlServerVersion, target: SqlServerVersion) -> &'static str {
    if target >= min_ver {
        "YES"
    } else {
        "gated"
    }
}

fn ver_label(ver: SqlServerVersion) -> &'static str {
    match ver {
        SqlServerVersion::Sql2019 => "2019",
        SqlServerVersion::Sql2022 => "2022",
        SqlServerVersion::Sql2025 => "2025",
    }
}

/// Renders `docs/version-matrix.md` directly from the live engine registries so
/// runtime version gating and documentation cannot drift apart.
pub fn render_version_matrix_markdown() -> String {
    let scalars = registered_builtin_entries();
    let sys_vars = registered_system_variable_names();

    let mut c19 = 0usize;
    let mut c22 = 0usize;
    let mut c25 = 0usize;
    let mut count = |v: SqlServerVersion| match v {
        SqlServerVersion::Sql2019 => c19 += 1,
        SqlServerVersion::Sql2022 => c22 += 1,
        SqlServerVersion::Sql2025 => c25 += 1,
    };

    for &(_, v) in &scalars {
        count(v);
    }
    for agg in REGISTERED_AGGREGATES {
        count(agg.min_version);
    }
    for wf in WINDOW_FUNCTIONS {
        count(wf.min_version);
    }
    for tvf in TVF_FEATURES {
        count(tvf.min_version);
    }
    for syn in OVERLOAD_SYNTAX_AND_TYPES {
        count(syn.min_version);
    }
    for _ in &sys_vars {
        count(SqlServerVersion::Sql2019);
    }

    let total = c19 + c22 + c25;
    let mut out = String::with_capacity(16 * 1024);

    out.push_str("# SQL Server Version Matrix\n\n");
    out.push_str("<!-- GENERATED by crates/tsql_lite_core/tests/version_matrix_doc.rs — do not edit by hand. -->\n");
    out.push_str("<!-- Regenerate with: UPDATE_DOCS=1 cargo test -p tsql-lite-core --test version_matrix_doc -->\n\n");
    out.push_str("Generated directly from the live `tsql-lite-core` registries (`builtin_registry.rs`, `aggregates.rs`, `system_vars.rs`, and `version_matrix.rs`). Every `min_version` shown below is enforced at runtime by `SqlServerVersion` (`--sql-version 2019|2022|2025` / `Engine::with_version(...)`; default is **`2022`**).\n\n");

    out.push_str("## Summary Counts\n\n");
    out.push_str("| Engine Mode | Enabled Features | Gated Out | Known Missing |\n");
    out.push_str("| --- | ---: | ---: | ---: |\n");
    let _ = writeln!(out, "| `2019` (`15.0`, max compat `150`) | {c19} | {} | {} |", c22 + c25, KNOWN_MISSING.len());
    let _ = writeln!(out, "| `2022` (`16.0`, max compat `160`, **default**) | {} | {c25} | {} |", c19 + c22, KNOWN_MISSING.len());
    let _ = writeln!(out, "| `2025` (`17.0`, max compat `170`) | {total} | 0 | {} |", KNOWN_MISSING.len());
    let _ = writeln!(out, "\nBreakdown by introduced version: **2019**: {c19}, **2022-only**: {c22}, **2025-only / extensions**: {c25}, **total registered**: {total}.\n");

    out.push_str("\n> Note: `.bak` / MDF / LDF export always writes SQL Server 2022 format (`DatabaseVersion = 957`). The `2022` vs `2025` split has not yet been verified against a live SQL Server 2022 container; `2019` exclusions are verified live against SQL Server 2019.\n");

    out.push_str("\n## Aggregates\n\n| Name | Min Version | 2019 | 2022 | 2025 |\n| --- | :---: | :---: | :---: | :---: |\n");
    for agg in REGISTERED_AGGREGATES {
        let _ = writeln!(
            out,
            "| `{}` | `{}` | {} | {} | {} |",
            agg.name,
            ver_label(agg.min_version),
            ver_cell(agg.min_version, SqlServerVersion::Sql2019),
            ver_cell(agg.min_version, SqlServerVersion::Sql2022),
            ver_cell(agg.min_version, SqlServerVersion::Sql2025),
        );
    }

    out.push_str("\n## Window Functions\n\n| Name | Min Version | 2019 | 2022 | 2025 |\n| --- | :---: | :---: | :---: | :---: |\n");
    for wf in WINDOW_FUNCTIONS {
        let _ = writeln!(
            out,
            "| `{}` | `{}` | {} | {} | {} |",
            wf.name,
            ver_label(wf.min_version),
            ver_cell(wf.min_version, SqlServerVersion::Sql2019),
            ver_cell(wf.min_version, SqlServerVersion::Sql2022),
            ver_cell(wf.min_version, SqlServerVersion::Sql2025),
        );
    }

    out.push_str("\n## Built-in TVFs\n\n| Name | Min Version | 2019 | 2022 | 2025 | Notes |\n| --- | :---: | :---: | :---: | :---: | --- |\n");
    for row in TVF_FEATURES {
        let _ = writeln!(
            out,
            "| `{}` | `{}` | {} | {} | {} | {} |",
            row.name,
            ver_label(row.min_version),
            ver_cell(row.min_version, SqlServerVersion::Sql2019),
            ver_cell(row.min_version, SqlServerVersion::Sql2022),
            ver_cell(row.min_version, SqlServerVersion::Sql2025),
            row.note,
        );
    }

    out.push_str("\n## Versioned Overloads, Syntax & Data Types\n\n| Feature | Min Version | 2019 | 2022 | 2025 | Notes |\n| --- | :---: | :---: | :---: | :---: | --- |\n");
    for row in OVERLOAD_SYNTAX_AND_TYPES {
        let _ = writeln!(
            out,
            "| `{}` | `{}` | {} | {} | {} | {} |",
            row.name,
            ver_label(row.min_version),
            ver_cell(row.min_version, SqlServerVersion::Sql2019),
            ver_cell(row.min_version, SqlServerVersion::Sql2022),
            ver_cell(row.min_version, SqlServerVersion::Sql2025),
            row.note,
        );
    }

    out.push_str("\n## Scalar Built-in Functions\n\n| Name | Min Version | 2019 | 2022 | 2025 |\n| --- | :---: | :---: | :---: | :---: |\n");
    for (name, min_ver) in scalars {
        let _ = writeln!(
            out,
            "| `{name}` | `{}` | {} | {} | {} |",
            ver_label(min_ver),
            ver_cell(min_ver, SqlServerVersion::Sql2019),
            ver_cell(min_ver, SqlServerVersion::Sql2022),
            ver_cell(min_ver, SqlServerVersion::Sql2025),
        );
    }

    out.push_str("\n## System Variables (`@@`)\n\n| Name | Min Version | 2019 | 2022 | 2025 |\n| --- | :---: | :---: | :---: | :---: |\n");
    for name in sys_vars {
        let _ = writeln!(out, "| `{name}` | `2019` | YES | YES | YES |");
    }

    out.push_str("\n## Known Missing Features\n\n| Feature | Category | Notes |\n| --- | --- | --- |\n");
    for row in KNOWN_MISSING {
        let _ = writeln!(out, "| `{}` | {} | {} |", row.name, row.category, row.note);
    }

    out
}
