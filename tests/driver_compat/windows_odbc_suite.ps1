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

$d17 = "Driver={ODBC Driver 17 for SQL Server};Server=$HostAddr,$Port;Database=$Database;Uid=$User;Pwd=$Password;"
$d18 = "Driver={ODBC Driver 18 for SQL Server};Server=$HostAddr,$Port;Database=$Database;Uid=$User;Pwd=$Password;"

Write-Output "=== Windows ODBC Suite ($ServerMode, $HostAddr,$Port) ==="

Check-Case "odbc17_default" $d17 $select42
Check-Case "odbc17_mars_enc_no" ($d17 + "Encrypt=no;TrustServerCertificate=yes;MARS_Connection=yes;") $select42
Check-Case "odbc17_getschema_tables" ($d17 + "Encrypt=no;TrustServerCertificate=yes;") { param($c) $null = $c.GetSchema("Tables") }
Check-Case "odbc17_getschema_columns" ($d17 + "Encrypt=no;TrustServerCertificate=yes;") { param($c) $null = $c.GetSchema("Columns") }
Check-Case "odbc17_getschema_procedures" ($d17 + "Encrypt=no;TrustServerCertificate=yes;") { param($c) $null = $c.GetSchema("Procedures") }
Check-Case "odbc18_enc_no" ($d18 + "Encrypt=no;TrustServerCertificate=yes;") $select42
Check-Case "odbc18_getschema_tables" ($d18 + "Encrypt=no;TrustServerCertificate=yes;") { param($c) $null = $c.GetSchema("Tables") }
Check-Case "odbc18_getschema_columns" ($d18 + "Encrypt=no;TrustServerCertificate=yes;") { param($c) $null = $c.GetSchema("Columns") }
Check-Case "odbc17_bad_pw" "Driver={ODBC Driver 17 for SQL Server};Server=$HostAddr,$Port;Database=$Database;Uid=$User;Pwd=WrongPass;Encrypt=no;TrustServerCertificate=yes;" $null -ExpectFail -ExpectMatch "Login failed|28000"

if ($ServerMode -eq "tls") {
  Check-Case "odbc17_enc_yes_tsc" ($d17 + "Encrypt=yes;TrustServerCertificate=yes;") $select42
  Check-Case "odbc17_mars_enc_yes" ($d17 + "Encrypt=yes;TrustServerCertificate=yes;MARS_Connection=yes;") $select42
  Check-Case "odbc18_enc_yes_tsc" ($d18 + "Encrypt=yes;TrustServerCertificate=yes;") $select42
  Check-Case "odbc18_mars_enc_yes" ($d18 + "Encrypt=yes;TrustServerCertificate=yes;MARS_Connection=yes;") $select42
} else {
  Check-Case "odbc17_enc_yes_rejected" ($d17 + "Encrypt=yes;TrustServerCertificate=yes;") $null -ExpectFail -ExpectMatch "Encryption not supported"
  Check-Case "odbc18_enc_yes_rejected" ($d18 + "Encrypt=yes;TrustServerCertificate=yes;") $null -ExpectFail -ExpectMatch "Encryption not supported"
}

Write-Output "SUMMARY ($ServerMode): failures=$script:failures"
exit $script:failures
