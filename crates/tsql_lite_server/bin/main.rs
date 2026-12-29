use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use tsql_lite_core::{Database, PersistentDatabase, SqlServerVersion};
use tsql_lite_server::{playground, Credentials, ServerConfig, TdsServer};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Handle --healthcheck synchronously before starting the Tokio runtime
    // so container probes finish in <1 ms without spawning worker threads.
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.iter().any(|a| a == "--healthcheck") {
        run_healthcheck(&raw_args);
    }

    // Deeply nested SQL batches and dynamic EXEC(...) scripts need more than
    // the default 2 MiB worker stack used by #[tokio::main].
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(16 * 1024 * 1024)
        .build()?;
    rt.block_on(async_main())
}

fn run_healthcheck(args: &[String]) -> ! {
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 1433;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" | "-h" => {
                i += 1;
                if let Some(h) = args.get(i) {
                    host = h.clone();
                }
            }
            "--port" | "-p" => {
                i += 1;
                if let Some(p) = args.get(i).and_then(|s| s.parse::<u16>().ok()) {
                    port = p;
                }
            }
            _ => {}
        }
        i += 1;
    }

    let ok = (host.as_str(), port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
        .is_some_and(|addr| TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok());

    std::process::exit(if ok { 0 } else { 1 });
}

async fn async_main() -> Result<(), Box<dyn std::error::Error>> {
    init_logger();

    let mut args: Vec<String> = std::env::args().collect();
    args.remove(0); // remove program name

    let mut config = ServerConfig::default();
    let mut playground_mode = false;
    let mut memory_mode = false;
    let mut database_arg_provided = false;
    let mut init_sql_path: Option<PathBuf> = None;

    // Apply environment-variable defaults before parsing CLI flags (CLI wins).
    if let Ok(v) = std::env::var("TSQL_LITE_HOST") {
        if !v.trim().is_empty() {
            config.host = v;
        }
    }
    if let Ok(v) = std::env::var("TSQL_LITE_PORT") {
        if let Ok(p) = v.trim().parse::<u16>() {
            config.port = p;
        }
    }
    if let Ok(v) = std::env::var("TSQL_LITE_DB") {
        if !v.trim().is_empty() {
            config.database = v;
            database_arg_provided = true;
        }
    }
    if let Ok(v) = std::env::var("TSQL_LITE_DATA_DIR") {
        if !v.trim().is_empty() {
            config.data_dir = Some(PathBuf::from(v));
        }
    }
    if let Ok(v) = std::env::var("TSQL_LITE_MEMORY") {
        memory_mode = tsql_lite_server::init_sql::parse_env_bool(&v);
    }
    if let Ok(v) = std::env::var("TSQL_LITE_NO_TLS") {
        if tsql_lite_server::init_sql::parse_env_bool(&v) {
            config.tls_enabled = false;
        }
    }
    if let Ok(v) = std::env::var("TSQL_LITE_INIT_SQL") {
        if !v.trim().is_empty() {
            init_sql_path = Some(PathBuf::from(v));
        }
    }
    if let Ok(v) = std::env::var("TSQL_LITE_SQL_VERSION") {
        if !v.trim().is_empty() {
            match v.parse::<SqlServerVersion>() {
                Ok(ver) => config.sql_version = ver,
                Err(e) => {
                    eprintln!("Error: TSQL_LITE_SQL_VERSION: {}", e);
                    std::process::exit(1);
                }
            }
        }
    }
    let env_user = std::env::var("TSQL_LITE_USER")
        .ok()
        .filter(|v| !v.is_empty());
    let env_pass = std::env::var("TSQL_LITE_PASSWORD")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("MSSQL_SA_PASSWORD").ok().filter(|v| !v.is_empty()));
    if env_user.is_some() || env_pass.is_some() {
        config.auth = Some(Credentials {
            user: env_user.unwrap_or_else(|| "sa".to_string()),
            password: env_pass.unwrap_or_default(),
        });
    }

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" | "-h" => {
                i += 1;
                config.host = args.get(i).cloned().unwrap_or_default();
            }
            "--port" | "-p" => {
                i += 1;
                config.port = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(1433);
            }
            "--user" | "-u" => {
                i += 1;
                let user = args.get(i).cloned().unwrap_or_default();
                if config.auth.is_none() {
                    config.auth = Some(Credentials {
                        user: user.clone(),
                        password: String::new(),
                    });
                } else if let Some(ref mut creds) = config.auth {
                    creds.user = user;
                }
            }
            "--password" | "-P" => {
                i += 1;
                let pass = args.get(i).cloned().unwrap_or_default();
                if config.auth.is_none() {
                    config.auth = Some(Credentials {
                        user: String::new(),
                        password: pass,
                    });
                } else if let Some(ref mut creds) = config.auth {
                    creds.password = pass;
                }
            }
            "--database" | "-d" => {
                i += 1;
                config.database = args.get(i).cloned().unwrap_or_default();
                database_arg_provided = true;
            }
            "--data-dir" => {
                i += 1;
                if let Some(path) = args.get(i) {
                    config.data_dir = Some(PathBuf::from(path));
                } else {
                    eprintln!("Error: --data-dir requires a path argument.");
                    std::process::exit(1);
                }
            }
            "--pool-min" => {
                i += 1;
                config.pool_min_size = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(config.pool_min_size);
            }
            "--pool-max" => {
                i += 1;
                config.pool_max_size = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(config.pool_max_size);
            }
            "--pool-idle-timeout" => {
                i += 1;
                config.pool_idle_timeout_secs = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(config.pool_idle_timeout_secs);
            }
            "--tls" | "-t" => {
                config.tls_enabled = true;
            }
            "--no-tls" => {
                config.tls_enabled = false;
            }
            "--tls-cert" => {
                i += 1;
                config.tls_cert_path = args.get(i).cloned();
            }
            "--tls-key" => {
                i += 1;
                config.tls_key_path = args.get(i).cloned();
            }
            "--tls-gen" => {
                let cert_path = "tls_cert.pem";
                let key_path = "tls_key.pem";
                println!("Generating self-signed TLS certificate...");
                tsql_lite_server::tls::generate_self_signed_cert(cert_path, key_path)?;
                println!("Generated {} and {}", cert_path, key_path);
                config.tls_cert_path = Some(cert_path.to_string());
                config.tls_key_path = Some(key_path.to_string());
                config.tls_enabled = true;
            }
            "--playground" => {
                playground_mode = true;
            }
            "--memory" => {
                memory_mode = true;
            }
            "--init-sql" => {
                i += 1;
                if let Some(path) = args.get(i) {
                    init_sql_path = Some(PathBuf::from(path));
                } else {
                    eprintln!("Error: --init-sql requires a file or directory path.");
                    std::process::exit(1);
                }
            }
            "--sql-version" => {
                i += 1;
                if let Some(raw) = args.get(i) {
                    match raw.parse::<SqlServerVersion>() {
                        Ok(ver) => config.sql_version = ver,
                        Err(e) => {
                            eprintln!("Error: --sql-version: {}", e);
                            std::process::exit(1);
                        }
                    }
                } else {
                    eprintln!("Error: --sql-version requires 2019, 2022, or 2025.");
                    std::process::exit(1);
                }
            }
            "--help" => {
                print_help();
                return Ok(());
            }
            _ => {
                eprintln!("Unknown argument: {}", args[i]);
                print_help();
                std::process::exit(1);
            }
        }
        i += 1;
    }

    if let Some(ref creds) = config.auth {
        if creds.user.is_empty() && creds.password.is_empty() {
            config.auth = None;
        }
    }

    if config.tls_enabled && config.tls_cert_path.is_none() {
        eprintln!("Error: TLS is enabled but no certificate specified.");
        eprintln!("Use --tls-gen to generate a self-signed certificate, or --tls-cert and --tls-key to specify existing files.");
        std::process::exit(1);
    }

    // In playground mode, default to a user database so SSMS Object Explorer
    // can enumerate it as a regular database node. Respect explicit --database.
    if playground_mode && !database_arg_provided {
        config.database = "tsql_lite".to_string();
    }

    log::info!("tsql-lite-server v{}", env!("CARGO_PKG_VERSION"));
    log::info!("Host: {}", config.host);
    log::info!("Port: {}", config.port);
    log::info!(
        "Auth: {}",
        if config.auth.is_some() {
            "enabled"
        } else {
            "disabled (accept any login)"
        }
    );
    log::info!(
        "TLS: {}",
        if config.tls_enabled {
            format!("enabled ({})", config.tls_cert_path.as_ref().unwrap())
        } else {
            "disabled".to_string()
        }
    );
    log::info!("Database: {}", config.database);
    log::info!(
        "SQL Server version: {} ({}, max compat {})",
        config.sql_version,
        config.sql_version.product_version(),
        config.sql_version.max_compat_level()
    );
    let storage_description = if memory_mode {
        "memory (ephemeral)".to_string()
    } else {
        format!("persistent ({})", config.resolved_data_dir().display())
    };
    log::info!("Storage: {}", storage_description);
    log::info!(
        "Session pool: min={}, max={}, idle_timeout={}s",
        config.pool_min_size,
        config.pool_max_size,
        config.pool_idle_timeout_secs
    );

    let server = if memory_mode {
        let db = Database::with_version(config.sql_version);
        if playground_mode {
            log::info!("Starting in PLAYGROUND mode...");
            log::info!("Seeding database with sample tables, views, and data...");
            if let Err(e) = playground::seed_playground(&db) {
                log::warn!("Some playground seed operations failed: {}", e);
            }
            log::info!("Playground database ready");
            log::info!("Sample tables: dbo.Customers, dbo.Products, dbo.Orders, dbo.OrderItems, dbo.Employees, dbo.Categories");
            log::info!("Sample views: dbo.vCustomerOrders, dbo.vOrderDetails, dbo.vProductSales, dbo.vEmployeeHierarchy, dbo.vMonthlySales");
        }
        if let Some(ref path) = init_sql_path {
            let n = tsql_lite_server::init_sql::run_init_sql(&db, path)?;
            log::info!("init-sql complete ({} batches from {})", n, path.display());
        }
        TdsServer::new_with_database(db, config)
    } else {
        let db = PersistentDatabase::new_persistent_with_version(
            &config.resolved_data_dir(),
            config.sql_version,
        )?;
        if playground_mode {
            log::info!("Starting in PLAYGROUND mode...");
            log::info!("Seeding database with sample tables, views, and data...");
            if let Err(e) = playground::seed_playground(&db) {
                log::warn!("Some playground seed operations failed: {}", e);
            }
            log::info!("Playground database ready");
            log::info!("Sample tables: dbo.Customers, dbo.Products, dbo.Orders, dbo.OrderItems, dbo.Employees, dbo.Categories");
            log::info!("Sample views: dbo.vCustomerOrders, dbo.vOrderDetails, dbo.vProductSales, dbo.vEmployeeHierarchy, dbo.vMonthlySales");
        }
        if let Some(ref path) = init_sql_path {
            let n = tsql_lite_server::init_sql::run_init_sql(&db, path)?;
            log::info!("init-sql complete ({} batches from {})", n, path.display());
        }
        TdsServer::new_with_database(db, config)
    };
    server.run().await?;

    Ok(())
}

fn init_logger() {
    tsql_lite_server::logging::init_async_stderr_logger(log::LevelFilter::Debug);
}

fn print_help() {
    println!("tsql-lite-server - TDS 7.4 SQL Server emulator");
    println!();
    println!("USAGE:");
    println!("  tsql-lite-server [OPTIONS]");
    println!();
    println!("OPTIONS:");
    println!("  --host, -h <HOST>       Hostname to bind to (default: 127.0.0.1)");
    println!("  --port, -p <PORT>       Port to listen on (default: 1433)");
    println!("  --user, -u <USER>       Username for authentication (optional)");
    println!("  --password, -P <PASS>   Password for authentication (optional)");
    println!("  --database, -d <DB>     Default database name (default: master)");
    println!("  --data-dir <PATH>       Directory for persistent storage");
    println!("  --pool-min <N>          Minimum pooled sessions to keep ready (default: 1)");
    println!("  --pool-max <N>          Maximum pooled sessions allowed (default: 50)");
    println!("  --pool-idle-timeout <S> Idle timeout in seconds for extra sessions (default: 300)");
    println!("  --tls, -t               Enable TLS (default: enabled)");
    println!("  --no-tls                Disable TLS");
    println!("  --tls-cert <PATH>       TLS certificate file (required if TLS enabled)");
    println!("  --tls-key <PATH>        TLS private key file (required if TLS enabled)");
    println!("  --tls-gen               Generate self-signed TLS certificate");
    println!("  --playground            Start with sample tables, views, and data");
    println!("  --memory                Use ephemeral in-memory storage instead of disk");
    println!("  --init-sql <PATH>       Run a .sql file or directory of *.sql files at startup");
    println!("  --sql-version <VER>     SQL Server version to emulate: 2019, 2022, 2025 (default: 2022)");
    println!("  --healthcheck           Probe TCP connectivity to --host/--port and exit 0/1");
    println!("  --help                  Show this help message");
    println!();
    println!("ENVIRONMENT VARIABLES (CLI flags take precedence):");
    println!("  TSQL_LITE_HOST, TSQL_LITE_PORT, TSQL_LITE_USER, TSQL_LITE_PASSWORD,");
    println!("  MSSQL_SA_PASSWORD (password alias; defaults user to 'sa'),");
    println!("  TSQL_LITE_DB, TSQL_LITE_DATA_DIR, TSQL_LITE_MEMORY, TSQL_LITE_NO_TLS,");
    println!("  TSQL_LITE_INIT_SQL, TSQL_LITE_SQL_VERSION");
    println!();
    println!("EXAMPLES:");
    println!("  tsql-lite-server                         # TLS enabled, no auth");
    println!("  tsql-lite-server --tls-gen               # Generate cert and start server");
    println!("  tsql-lite-server --port 14330            # No auth, port 14330");
    println!("  tsql-lite-server --pool-min 2 --pool-max 100 --pool-idle-timeout 60");
    println!("  tsql-lite-server -u sa -P Test@12345     # With auth");
    println!("  tsql-lite-server --playground            # Playground mode with sample data");
    println!("  tsql-lite-server --playground --no-tls   # Playground without TLS");
    println!();
    println!("PLAYGROUND MODE:");
    println!("  When --playground is enabled, the server starts with pre-loaded");
    println!("  sample tables (Customers, Products, Orders, etc.) and views for");
    println!("  testing SQL Server clients without manual setup.");
    println!();
    println!("NOTES:");
    println!("  - TLS is enabled by default");
    println!("  - Storage defaults to ProgramData on Windows and ./tsql_lite_data elsewhere");
    println!("  - Use --data-dir to override the persistent storage path");
    println!("  - Use --tls-gen to generate a self-signed certificate for testing");
}
