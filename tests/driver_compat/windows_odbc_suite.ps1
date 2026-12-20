param(
  [string]$HostAddr = "127.0.0.1",
  [int]$Port = 1433,
  [string]$User = "sa",
  [string]$Password = "",
  [string]$Database = "master",
  [ValidateSet("tls", "no-tls")]
  [string]$ServerMode = "tls"
)

if ([string]::IsNullOrEmpty($Password)) {
  throw "Password is required (-Password <pass>)."
}

$script:failures = 0

function Check-Case {
  param(
    [string]$Name,
    [string]$ConnStr,
    [scriptblock]$Body,
    [switch]$ExpectFail,
    [string]$ExpectMatch = ""
  )
  $conn = New-Object System.Data.Odbc.OdbcConnection($ConnStr)
  $conn.ConnectionTimeout = 5
  try {
    $conn.Open()
    if ($Body) { & $Body $conn }
    $ver = $conn.ServerVersion
    $conn.Close()
    if ($ExpectFail) {
      Write-Output "  FAIL [$Name]: expected failure but succeeded (ServerVersion=$ver)"
      $script:failures++
    } else {
      Write-Output "  PASS [$Name] (ServerVersion=$ver)"
    }
  } catch {
    $msg = $_.Exception.Message -replace "`r|`n", " "
    if ($_.Exception.InnerException) {
      $msg = "$msg | inner: $($_.Exception.InnerException.Message -replace '`r|`n', ' ')"
    }
    if ($ExpectFail -and ($ExpectMatch -eq "" -or $msg -match $ExpectMatch)) {
      Write-Output "  PASS [$Name] (expected error: $msg)"
    } else {
      Write-Output "  FAIL [$Name]: $msg"
      $script:failures++
    }
  } finally {
    $conn.Dispose()
  }
}

$select42 = {
  param($c)
  $cmd = $c.CreateCommand()
  $cmd.CommandText = "SELECT 42"
  $v = $cmd.ExecuteScalar()
  if ($v -ne 42) { throw "bad scalar: $v" }
}

$concurrentMars = {
  param($c)
  $cmd1 = $c.CreateCommand()
  $cmd1.CommandText = "SELECT Id FROM dbo.OdbcSuiteItems ORDER BY Id"
  $cmd2 = $c.CreateCommand()
  $cmd2.CommandText = "SELECT Title FROM dbo.OdbcSuiteItems ORDER BY Id"
  $r1 = $cmd1.ExecuteReader()
  $r2 = $cmd2.ExecuteReader()
  try {
    $ids = @()
    $titles = @()
    while ($r1.Read() -and $r2.Read()) {
      $ids += $r1.GetInt32(0)
      $titles += $r2.GetString(0)
    }
    if (($ids -join ",") -ne "1,2") { throw "unexpected MARS ids: $($ids -join ',')" }
    if (($titles -join ",") -ne "alpha,beta") { throw "unexpected MARS titles: $($titles -join ',')" }
  } finally {
    $r2.Close()
    $r1.Close()
  }
}

# 10 rows * 5,000 UTF-16 chars (~100 KB total) exercises SMP window credit (>4 packets) over TLS.
$largeMarsWindow = {
  param($c)
  $cmd = $c.CreateCommand()
  $cmd.CommandTimeout = 5
  $cmd.CommandText = "SELECT Id, Body FROM dbo.OdbcSuiteBulk ORDER BY Id"
  $r = $cmd.ExecuteReader()
  try {
    $cnt = 0
    $totalChars = 0
    while ($r.Read()) {
      $cnt++
      $totalChars += ([string]$r.GetString(1)).Length
    }
    if ($cnt -ne 10 -or $totalChars -ne 50000) {
      throw "expected 10 rows / 50000 chars, got $cnt rows / $totalChars chars"
    }
  } finally {
    $r.Close()
  }
}

$typedParamsAndTx = {
  param($c)
  $eAcute = [char]0x00E9
  $sample = "caf${eAcute}"

  $tx = $c.BeginTransaction()
  $tc = $c.CreateCommand()
  $tc.Transaction = $tx
  $tc.CommandText = "INSERT INTO dbo.OdbcSuiteItems (Id, Title, Amount) VALUES (99, N'rolled', 1.00)"
  [void]$tc.ExecuteNonQuery()
  $tx.Rollback()

  $chk = $c.CreateCommand()
  $chk.CommandText = "SELECT COUNT(*) FROM dbo.OdbcSuiteItems WHERE Id = 99"
  if ([int]$chk.ExecuteScalar() -ne 0) { throw "transaction rollback did not revert row 99" }

  $pc = $c.CreateCommand()
  $pc.CommandText = "INSERT INTO dbo.OdbcSuiteItems (Id, Title, Amount) VALUES (?, ?, ?)"
  $p1 = $pc.Parameters.Add("@p1", [System.Data.Odbc.OdbcType]::Int); $p1.Value = 100
  $p2 = $pc.Parameters.Add("@p2", [System.Data.Odbc.OdbcType]::NVarChar, 50); $p2.Value = $sample
  $p3 = $pc.Parameters.Add("@p3", [System.Data.Odbc.OdbcType]::Decimal); $p3.Precision = 10; $p3.Scale = 2; $p3.Value = [decimal]12.34
  [void]$pc.ExecuteNonQuery()

  $qc = $c.CreateCommand()
  $qc.CommandText = "SELECT Title, Amount FROM dbo.OdbcSuiteItems WHERE Id = 100"
  $r = $qc.ExecuteReader()
  try {
    if (-not $r.Read()) { throw "inserted param row 100 missing" }
    if ($r.GetString(0) -ne $sample) { throw "expected '$sample', got '$($r.GetString(0))'" }
    if ([decimal]$r.GetValue(1) -ne [decimal]12.34) { throw "expected 12.34, got $($r.GetValue(1))" }
  } finally {
    $r.Close()
  }

  $del = $c.CreateCommand()
  $del.CommandText = "DELETE FROM dbo.OdbcSuiteItems WHERE Id = 100"
  [void]$del.ExecuteNonQuery()
}

$nonAsciiDbName = "caf$([char]0x00E9)_db"
$nonAsciiUse = {
  param($c)
  $cmd = $c.CreateCommand()
  $cmd.CommandText = "USE [$nonAsciiDbName]"
  [void]$cmd.ExecuteNonQuery()
  $cmd.CommandText = "SELECT DB_NAME()"
  $got = [string]$cmd.ExecuteScalar()
  if ($got -ne $nonAsciiDbName) {
    throw "expected DB_NAME()='$nonAsciiDbName', got '$got'"
  }
}

# Auto-detect installed Microsoft ODBC Driver 17 / 18 matching the current process bitness.
$platform = if ([Environment]::Is64BitProcess) { "64-bit" } else { "32-bit" }
$installed = @(Get-OdbcDriver -Platform $platform -ErrorAction SilentlyContinue | ForEach-Object { $_.Name })
$drivers = @()
foreach ($candidate in @("ODBC Driver 17 for SQL Server", "ODBC Driver 18 for SQL Server")) {
  if ($installed -contains $candidate) {
    $drivers += $candidate
  }
}
if ($drivers.Count -eq 0) {
  throw "Neither ODBC Driver 17 nor 18 for SQL Server is installed for $platform."
}

Write-Output "=== Windows ODBC Suite ($ServerMode, $platform, $HostAddr,$Port, drivers=$($drivers -join ' | ')) ==="

$primaryDrv = $drivers[0]
$primaryBase = "Driver={$primaryDrv};Server=$HostAddr,$Port;Database=$Database;Uid=$User;Pwd=$Password;"
$seedEnc = if ($ServerMode -eq "tls") { "Encrypt=yes;TrustServerCertificate=yes;" } else { "Encrypt=no;TrustServerCertificate=yes;" }

# Seed representative objects for GetSchema, MARS concurrency, and non-ASCII ENVCHANGE checks.
Check-Case "seed_objects" ($primaryBase + $seedEnc) {
  param($c)
  $cmd = $c.CreateCommand()
  $cmd.CommandText = @"
IF OBJECT_ID('dbo.vOdbcSuiteItems', 'V') IS NOT NULL DROP VIEW dbo.vOdbcSuiteItems;
IF OBJECT_ID('dbo.OdbcSuiteItems', 'U') IS NOT NULL DROP TABLE dbo.OdbcSuiteItems;
IF OBJECT_ID('dbo.OdbcSuiteBulk', 'U') IS NOT NULL DROP TABLE dbo.OdbcSuiteBulk;
IF OBJECT_ID('dbo.usp_OdbcSuiteHello', 'P') IS NOT NULL DROP PROCEDURE dbo.usp_OdbcSuiteHello;
CREATE TABLE dbo.OdbcSuiteItems (Id INT PRIMARY KEY, Title NVARCHAR(50), Amount DECIMAL(10, 2));
INSERT INTO dbo.OdbcSuiteItems (Id, Title, Amount) VALUES (1, N'alpha', 10.50), (2, N'beta', 20.75);
CREATE TABLE dbo.OdbcSuiteBulk (Id INT PRIMARY KEY, Body NVARCHAR(MAX));
"@
  [void]$cmd.ExecuteNonQuery()
  for ($i = 1; $i -le 10; $i++) {
    $cmd.CommandText = "INSERT INTO dbo.OdbcSuiteBulk (Id, Body) VALUES ($i, REPLICATE(N'z', 5000))"
    [void]$cmd.ExecuteNonQuery()
  }
  $cmd.CommandText = "CREATE VIEW dbo.vOdbcSuiteItems AS SELECT Id, Title FROM dbo.OdbcSuiteItems"
  [void]$cmd.ExecuteNonQuery()
  $cmd.CommandText = "CREATE PROCEDURE dbo.usp_OdbcSuiteHello @Name NVARCHAR(50) AS SELECT @Name"
  [void]$cmd.ExecuteNonQuery()
  $cmd.CommandText = "IF DB_ID(N'$nonAsciiDbName') IS NULL CREATE DATABASE [$nonAsciiDbName]"
  [void]$cmd.ExecuteNonQuery()
}

foreach ($drv in $drivers) {
  $tag = if ($drv -like "*18*") { "odbc18" } else { "odbc17" }
  $base = "Driver={$drv};Server=$HostAddr,$Port;Database=$Database;Uid=$User;Pwd=$Password;"

  if ($ServerMode -eq "tls") {
    Check-Case "${tag}_enc_no_select" ($base + "Encrypt=no;TrustServerCertificate=yes;") $select42
    Check-Case "${tag}_enc_yes_select" ($base + "Encrypt=yes;TrustServerCertificate=yes;") $select42
    Check-Case "${tag}_mars_concurrent" ($base + "Encrypt=yes;TrustServerCertificate=yes;MARS_Connection=yes;") $concurrentMars
    Check-Case "${tag}_mars_100kb_window" ($base + "Encrypt=yes;TrustServerCertificate=yes;MARS_Connection=yes;") $largeMarsWindow
    Check-Case "${tag}_typed_params_and_tx" ($base + "Encrypt=yes;TrustServerCertificate=yes;MARS_Connection=yes;") $typedParamsAndTx
    Check-Case "${tag}_non_ascii_use_db" ($base + "Encrypt=yes;TrustServerCertificate=yes;") $nonAsciiUse
  } else {
    Check-Case "${tag}_enc_no_select" ($base + "Encrypt=no;TrustServerCertificate=yes;") $select42
    Check-Case "${tag}_mars_concurrent" ($base + "Encrypt=no;TrustServerCertificate=yes;MARS_Connection=yes;") $concurrentMars
    Check-Case "${tag}_mars_100kb_window" ($base + "Encrypt=no;TrustServerCertificate=yes;MARS_Connection=yes;") $largeMarsWindow
    Check-Case "${tag}_typed_params_and_tx" ($base + "Encrypt=no;TrustServerCertificate=yes;") $typedParamsAndTx
    Check-Case "${tag}_non_ascii_use_db" ($base + "Encrypt=no;TrustServerCertificate=yes;") $nonAsciiUse
    Check-Case "${tag}_enc_yes_rejected" ($base + "Encrypt=yes;TrustServerCertificate=yes;") $null -ExpectFail -ExpectMatch "Encryption not supported"
  }

  Check-Case "${tag}_getschema_tables" ($base + $seedEnc) {
    param($c)
    $dt = $c.GetSchema("Tables")
    $names = @($dt.Rows | ForEach-Object { [string]$_["TABLE_NAME"] })
    if ($names -notcontains "OdbcSuiteItems") {
      throw "GetSchema(Tables) missing OdbcSuiteItems (got: $($names -join ', '))"
    }
    if ($names -contains "vOdbcSuiteItems") {
      throw "GetSchema(Tables) unexpectedly included view vOdbcSuiteItems"
    }
  }
  Check-Case "${tag}_getschema_views" ($base + $seedEnc) {
    param($c)
    $dt = $c.GetSchema("Views")
    $names = @($dt.Rows | ForEach-Object { [string]$_["TABLE_NAME"] })
    if ($names -notcontains "vOdbcSuiteItems") {
      throw "GetSchema(Views) missing vOdbcSuiteItems (got: $($names -join ', '))"
    }
    if ($names -contains "OdbcSuiteItems") {
      throw "GetSchema(Views) unexpectedly included base table OdbcSuiteItems"
    }
  }
  Check-Case "${tag}_getschema_columns" ($base + $seedEnc) {
    param($c)
    $dt = $c.GetSchema("Columns")
    $itemRows = @($dt.Rows | Where-Object { [string]$_["TABLE_NAME"] -eq "OdbcSuiteItems" })
    $cols = @($itemRows | ForEach-Object { [string]$_["COLUMN_NAME"] })
    foreach ($expected in @("Id", "Title", "Amount")) {
      if ($cols -notcontains $expected) {
        throw "GetSchema(Columns) missing $expected (got: $($cols -join ', '))"
      }
    }
    # Assert full SQL Server sp_columns_100 metadata exposed by .NET GetSchema("Columns").
    foreach ($reqCol in @("DATA_TYPE", "COLUMN_SIZE", "BUFFER_LENGTH", "DECIMAL_DIGITS", "NULLABLE", "IS_NULLABLE", "SS_DATA_TYPE")) {
      if (-not $dt.Columns.Contains($reqCol)) {
        throw "GetSchema(Columns) missing column $reqCol (got: $(($dt.Columns | ForEach-Object { $_.ColumnName }) -join ','))"
      }
    }
    $idRow = $itemRows | Where-Object { [string]$_["COLUMN_NAME"] -eq "Id" } | Select-Object -First 1
    if ([int]$idRow["DATA_TYPE"] -ne 4 -or [int]$idRow["COLUMN_SIZE"] -ne 10 -or [string]$idRow["IS_NULLABLE"] -ne "NO") {
      throw "unexpected Id column metadata: DATA_TYPE=$($idRow['DATA_TYPE']) COLUMN_SIZE=$($idRow['COLUMN_SIZE']) IS_NULLABLE=$($idRow['IS_NULLABLE'])"
    }
    $amtRow = $itemRows | Where-Object { [string]$_["COLUMN_NAME"] -eq "Amount" } | Select-Object -First 1
    if ([int]$amtRow["DATA_TYPE"] -ne 3 -or [int]$amtRow["DECIMAL_DIGITS"] -ne 2) {
      throw "unexpected Amount column metadata: DATA_TYPE=$($amtRow['DATA_TYPE']) DECIMAL_DIGITS=$($amtRow['DECIMAL_DIGITS'])"
    }
  }
  Check-Case "${tag}_getschema_procedures" ($base + $seedEnc) {
    param($c)
    $dt = $c.GetSchema("Procedures")
    $procs = @($dt.Rows | ForEach-Object { [string]$_["PROCEDURE_NAME"] })
    if ($procs -notcontains "usp_OdbcSuiteHello") {
      throw "GetSchema(Procedures) missing usp_OdbcSuiteHello (got: $($procs -join ', '))"
    }
  }
  Check-Case "${tag}_getschema_datatypes" ($base + $seedEnc) {
    param($c)
    $dt = $c.GetSchema("DataTypes")
    if ($dt.Rows.Count -lt 30) {
      throw "GetSchema(DataTypes) returned too few rows: $($dt.Rows.Count)"
    }
    $byName = @{}
    foreach ($row in $dt.Rows) {
      $byName[[string]$row["TypeName"]] = $row
    }
    # .NET maps ODBC SQL_* DATA_TYPE codes to System.Data.Odbc.OdbcType enum values.
    foreach ($expect in @(
      @{ Name = "int"; Type = [System.Data.Odbc.OdbcType]::Int },
      @{ Name = "nvarchar"; Type = [System.Data.Odbc.OdbcType]::NVarChar },
      @{ Name = "varchar"; Type = [System.Data.Odbc.OdbcType]::VarChar },
      @{ Name = "decimal"; Type = [System.Data.Odbc.OdbcType]::Decimal }
    )) {
      if (-not $byName.ContainsKey($expect.Name)) {
        throw "GetSchema(DataTypes) missing $($expect.Name)"
      }
      $got = [int]$byName[$expect.Name]["ProviderDbType"]
      $want = [int]$expect.Type
      if ($got -ne $want) {
        throw "expected ProviderDbType $want ($($expect.Type)) for $($expect.Name), got $got"
      }
    }
  }
  Check-Case "${tag}_bad_pw" ("Driver={$drv};Server=$HostAddr,$Port;Database=$Database;Uid=$User;Pwd=WrongPass;Encrypt=no;TrustServerCertificate=yes;") $null -ExpectFail -ExpectMatch "Login failed|28000"
}

# Best-effort cleanup of seeded objects.
try {
  $cleanupConn = New-Object System.Data.Odbc.OdbcConnection($primaryBase + $seedEnc)
  $cleanupConn.Open()
  $cmd = $cleanupConn.CreateCommand()
  $cmd.CommandText = @"
IF OBJECT_ID('dbo.vOdbcSuiteItems', 'V') IS NOT NULL DROP VIEW dbo.vOdbcSuiteItems;
IF OBJECT_ID('dbo.OdbcSuiteItems', 'U') IS NOT NULL DROP TABLE dbo.OdbcSuiteItems;
IF OBJECT_ID('dbo.OdbcSuiteBulk', 'U') IS NOT NULL DROP TABLE dbo.OdbcSuiteBulk;
IF OBJECT_ID('dbo.usp_OdbcSuiteHello', 'P') IS NOT NULL DROP PROCEDURE dbo.usp_OdbcSuiteHello;
IF DB_ID(N'$nonAsciiDbName') IS NOT NULL DROP DATABASE [$nonAsciiDbName];
"@
  [void]$cmd.ExecuteNonQuery()
  $cleanupConn.Close()
  $cleanupConn.Dispose()
} catch {}

Write-Output "SUMMARY ($ServerMode, $platform): failures=$script:failures"
exit $script:failures
