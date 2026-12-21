# Docker and Testcontainers

The tsql-lite image packages the pure-Rust TDS 7.x/8.0 server in a minimal
distroless container (`gcr.io/distroless/cc-debian12:nonroot`) on TCP port
`1433`. It is intended for local development and isolated integration tests;
check the [compatibility matrix](compatibility-matrix.md) for supported T-SQL
and TDS behavior.

## Run an isolated database

Once published by the [Docker workflow](../.github/workflows/docker.yml) on a
`v*` release tag, start an ephemeral instance:

```sh
docker run --rm --name tsql-lite -p 127.0.0.1:1433:1433 \
  ghcr.io/adrpino/tsql-lite:latest --memory
```

To build and run from this checkout instead of pulling a published image:

```sh
docker build -t tsql-lite:local .
docker run --rm -p 127.0.0.1:1433:1433 tsql-lite:local --memory
```

The container listens on `0.0.0.0:1433` internally. Bind the published port
to `127.0.0.1` on your host to avoid exposing this test server on the network.

**Security:** The image generates a self-signed certificate at startup and
starts with TLS enabled, but without authentication for isolated integration
tests. Set `Encrypt=True;TrustServerCertificate=True` in `.NET` test clients.
The server accepts any login while authentication is disabled; do not expose
it to an untrusted network. You may pass `--user sa --password ...` and
`--tls-cert ... --tls-key ...` when needed.

## Persist data

The image defaults to persistent storage in `/var/lib/tsql-lite`. Mount a
named volume when data must survive container removal:

```sh
docker volume create tsql-lite-data
docker run --rm --name tsql-lite -p 127.0.0.1:1433:1433 \
  -v tsql-lite-data:/var/lib/tsql-lite \
  ghcr.io/adrpino/tsql-lite:latest
```

For disposable tests, pass `--memory`: no database files are created. The
container runs as distroless `nonroot` (UID/GID `65532:65532`). If you
bind-mount a host directory, make it writable by that UID.

The image includes a `HEALTHCHECK` running `tsql-lite-server --healthcheck`
against port `1433`.

## Environment variables & startup seeding

All CLI flags have environment-variable defaults (CLI flags take precedence):

- `TSQL_LITE_HOST`, `TSQL_LITE_PORT`, `TSQL_LITE_DB`, `TSQL_LITE_DATA_DIR`
- `TSQL_LITE_USER` (defaults to `sa` when a password env var is set)
- `TSQL_LITE_PASSWORD` (alias: `MSSQL_SA_PASSWORD`)
- `TSQL_LITE_MEMORY` (`1`/`true`/`yes`/`on`), `TSQL_LITE_NO_TLS`
- `TSQL_LITE_INIT_SQL` (same as `--init-sql <file|dir>` — runs sorted `*.sql` files split on `GO` at startup)

Example with env vars and init SQL directory:

```sh
docker run --rm --name tsql-lite -p 127.0.0.1:1433:1433 \
  -e MSSQL_SA_PASSWORD="YourStrong!Password" \
  -e TSQL_LITE_MEMORY=true \
  -e TSQL_LITE_INIT_SQL=/init \
  -v ./init-sql:/init:ro \
  ghcr.io/adrpino/tsql-lite:latest
```

## Testcontainers for .NET

Use the generic `ContainerBuilder` rather than `MsSqlBuilder`: the latter
targets Microsoft's SQL Server image and assumes Microsoft-specific
environment variables and startup behavior.

```csharp
using DotNet.Testcontainers.Builders;
using Microsoft.Data.SqlClient;

await using var container = new ContainerBuilder()
    .WithImage("ghcr.io/adrpino/tsql-lite:latest")
    .WithPortBinding(1433, true)
    .WithCommand("--memory")
    .WithWaitStrategy(Wait.ForUnixContainer().UntilPortIsAvailable(1433))
    .Build();

await container.StartAsync();

var connectionString =
    $"Server={container.Hostname},{container.GetMappedPublicPort(1433)};" +
    "Database=master;User Id=sa;Password=test-only;" +
    "Encrypt=True;TrustServerCertificate=True;Connection Timeout=10;";

await using var connection = new SqlConnection(connectionString);
await connection.OpenAsync();
await using var command = new SqlCommand("SELECT 1", connection);
var value = await command.ExecuteScalarAsync();
if (Convert.ToInt32(value) != 1)
    throw new Exception("tsql-lite smoke query failed");
```

## Image tags and publishing

[`.github/workflows/docker.yml`](../.github/workflows/docker.yml) runs on
`v*` release tags and publishes a multi-arch manifest (`linux/amd64` and
`linux/arm64`) to `ghcr.io/adrpino/tsql-lite` using native runners (no QEMU
emulation):

- `ghcr.io/adrpino/tsql-lite:<semver>` (e.g. `0.3.41`)
- `ghcr.io/adrpino/tsql-lite:sha-<short>`
- `ghcr.io/adrpino/tsql-lite:latest`
