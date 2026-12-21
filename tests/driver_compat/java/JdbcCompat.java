import java.math.BigDecimal;
import java.sql.Connection;
import java.sql.DatabaseMetaData;
import java.sql.DriverManager;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.Statement;
import java.sql.Types;
import java.util.ArrayList;
import java.util.List;
import java.util.UUID;

public class JdbcCompat {
    private static int passed = 0;
    private static final List<String> failures = new ArrayList<>();

    private interface TestFn {
        void run() throws Exception;
    }

    private static void check(String name, TestFn fn) {
        try {
            fn.run();
            passed++;
            System.out.println("  PASS [" + name + "]");
        } catch (Throwable t) {
            String msg = formatThrowable(t);
            failures.add("FAIL [" + name + "]: " + msg);
            System.out.println("  FAIL [" + name + "]: " + msg);
        }
    }

    private static String formatThrowable(Throwable t) {
        if (t instanceof SQLException se) {
            return String.format(
                "SQLException(code=%d, sqlState=%s): %s",
                se.getErrorCode(),
                se.getSQLState(),
                se.getMessage()
            );
        }
        return t.getClass().getSimpleName() + ": " + t.getMessage();
    }

    private static void assertTrue(boolean cond, String msg) {
        if (!cond) {
            throw new AssertionError(msg);
        }
    }

    private static int countRows(ResultSet rs) throws SQLException {
        int n = 0;
        while (rs.next()) {
            n++;
        }
        return n;
    }

    public static void main(String[] args) {
        String host = System.getProperty("jdbc.host", "127.0.0.1");
        String port = System.getProperty("jdbc.port", "1433");
        String user = System.getProperty("jdbc.user", "sa");
        String pass = System.getProperty("jdbc.pass", "");
        String mode = System.getProperty("jdbc.mode", "tls"); // "tls" | "strict" | "plain"

        String serverCert = System.getProperty("jdbc.serverCert", "/lib/server.crt");
        String encProps = switch (mode) {
            case "tls" -> "encrypt=true;trustServerCertificate=true;";
            case "strict" -> "encrypt=strict;serverCertificate=" + serverCert + ";hostNameInCertificate=localhost;";
            case "plain" -> "encrypt=false;";
            default -> throw new IllegalArgumentException("Unknown jdbc.mode: " + mode);
        };
        String baseUrl = String.format(
            "jdbc:sqlserver://%s:%s;databaseName=master;%sloginTimeout=5;",
            host, port, encProps
        );
        System.out.println("=== mssql-jdbc compatibility suite (mode=" + mode + ") ===");

        // 1. Bad password error (expect SQL Server error 18456 or SQLState 28000 / S0001).
        check(mode + "_bad_password", () -> {
            try (Connection c = DriverManager.getConnection(baseUrl, user, pass + "_WRONG")) {
                throw new AssertionError("expected login failure with wrong password");
            } catch (SQLException e) {
                int code = e.getErrorCode();
                String state = e.getSQLState() == null ? "" : e.getSQLState();
                assertTrue(
                    code == 18456 || state.equals("28000") || state.equals("S0001")
                        || e.getMessage().toLowerCase().contains("login failed"),
                    "unexpected bad password error: code=" + code + " state=" + state + " msg=" + e.getMessage()
                );
            }
        });

        try (Connection conn = DriverManager.getConnection(baseUrl, user, pass)) {
            DatabaseMetaData md = conn.getMetaData();
            System.out.println("  Connected: " + md.getDatabaseProductName() + " " + md.getDatabaseProductVersion());

            // 2. Seed schema with PK, FK, non-clustered index, view, and stored proc.
            check(mode + "_seed_objects", () -> {
                try (Statement st = conn.createStatement()) {
                    st.execute("IF OBJECT_ID('dbo.vJdbcOrders', 'V') IS NOT NULL DROP VIEW dbo.vJdbcOrders");
                    st.execute("IF OBJECT_ID('dbo.JdbcOrders', 'U') IS NOT NULL DROP TABLE dbo.JdbcOrders");
                    st.execute("IF OBJECT_ID('dbo.JdbcCustomers', 'U') IS NOT NULL DROP TABLE dbo.JdbcCustomers");
                    st.execute("IF OBJECT_ID('dbo.usp_JdbcEcho', 'P') IS NOT NULL DROP PROCEDURE dbo.usp_JdbcEcho");
                    st.execute(
                        "CREATE TABLE dbo.JdbcCustomers (" +
                        "  Id INT NOT NULL PRIMARY KEY," +
                        "  Name NVARCHAR(50) NOT NULL," +
                        "  Email VARCHAR(100) NULL" +
                        ")"
                    );
                    st.execute(
                        "CREATE TABLE dbo.JdbcOrders (" +
                        "  OrderId INT NOT NULL PRIMARY KEY," +
                        "  CustomerId INT NOT NULL," +
                        "  Amount DECIMAL(10, 2) NOT NULL," +
                        "  IsPaid BIT NOT NULL," +
                        "  RefId UNIQUEIDENTIFIER NULL," +
                        "  Payload VARBINARY(MAX) NULL," +
                        "  Notes NVARCHAR(MAX) NULL," +
                        "  CreatedAt DATETIME2 NULL," +
                        "  CONSTRAINT FK_JdbcOrders_Customer FOREIGN KEY (CustomerId) REFERENCES dbo.JdbcCustomers(Id)" +
                        ")"
                    );
                    st.execute("CREATE INDEX IX_JdbcOrders_Customer ON dbo.JdbcOrders (CustomerId)");
                    st.execute(
                        "CREATE VIEW dbo.vJdbcOrders AS " +
                        "SELECT o.OrderId, c.Name AS CustomerName, o.Amount " +
                        "FROM dbo.JdbcOrders o LEFT JOIN dbo.JdbcCustomers c ON c.Id = o.CustomerId"
                    );
                    st.execute(
                        "CREATE PROCEDURE dbo.usp_JdbcEcho @Msg NVARCHAR(50) AS SELECT @Msg AS Echo"
                    );
                    st.execute(
                        "INSERT INTO dbo.JdbcCustomers (Id, Name, Email) VALUES (1, N'Ada', 'ada@example.com')"
                    );
                }
            });

            // 3. Typed PreparedStatement round-trip including >32 KB payload.
            check(mode + "_typed_prepared_stmt_and_lob", () -> {
                UUID ref = UUID.randomUUID();
                byte[] bigBin = new byte[40_000];
                for (int i = 0; i < bigBin.length; i++) {
                    bigBin[i] = (byte) (i & 0x7F);
                }
                String bigTxt = "A".repeat(40_000);
                try (PreparedStatement ps = conn.prepareStatement(
                    "INSERT INTO dbo.JdbcOrders (OrderId, CustomerId, Amount, IsPaid, RefId, Payload, Notes, CreatedAt) " +
                    "VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
                )) {
                    ps.setInt(1, 100);
                    ps.setInt(2, 1);
                    ps.setBigDecimal(3, new BigDecimal("123.45"));
                    ps.setBoolean(4, true);
                    ps.setObject(5, ref);
                    ps.setBytes(6, bigBin);
                    ps.setString(7, bigTxt);
                    ps.setNull(8, Types.TIMESTAMP);
                    ps.executeUpdate();
                }
                try (PreparedStatement ps = conn.prepareStatement(
                    "SELECT OrderId, Amount, IsPaid, RefId, DATALENGTH(Payload), LEN(Notes), CreatedAt " +
                    "FROM dbo.JdbcOrders WHERE OrderId = ?"
                )) {
                    ps.setInt(1, 100);
                    try (ResultSet rs = ps.executeQuery()) {
                        assertTrue(rs.next(), "expected inserted row");
                        assertTrue(rs.getInt(1) == 100, "OrderId mismatch");
                        assertTrue(new BigDecimal("123.45").compareTo(rs.getBigDecimal(2)) == 0, "Amount mismatch");
                        assertTrue(rs.getBoolean(3), "IsPaid mismatch");
                        assertTrue(ref.toString().equalsIgnoreCase(rs.getString(4)), "RefId mismatch: " + rs.getString(4));
                        assertTrue(rs.getInt(5) == bigBin.length, "Payload len mismatch: " + rs.getInt(5));
                        assertTrue(rs.getInt(6) == bigTxt.length(), "Notes len mismatch: " + rs.getInt(6));
                        assertTrue(rs.getObject(7) == null, "CreatedAt should be NULL");
                    }
                }
            });

            // 4. Transactions commit/rollback + PK error 2627.
            check(mode + "_tx_rollback_and_pk_2627", () -> {
                conn.setAutoCommit(false);
                try {
                    try (Statement st = conn.createStatement()) {
                        st.execute("INSERT INTO dbo.JdbcCustomers (Id, Name) VALUES (99, N'Temp')");
                    }
                    conn.rollback();
                    try (Statement st = conn.createStatement();
                         ResultSet rs = st.executeQuery("SELECT COUNT(*) FROM dbo.JdbcCustomers WHERE Id = 99")) {
                        rs.next();
                        assertTrue(rs.getInt(1) == 0, "rollback did not revert insert");
                    }
                    try (Statement st = conn.createStatement()) {
                        st.execute("INSERT INTO dbo.JdbcCustomers (Id, Name) VALUES (1, N'Dup')");
                        throw new AssertionError("expected PK violation 2627");
                    } catch (SQLException e) {
                        assertTrue(e.getErrorCode() == 2627, "expected 2627, got " + e.getErrorCode() + ": " + e.getMessage());
                    }
                } finally {
                    conn.setAutoCommit(true);
                }
            });

            // 5. Non-ASCII database name USE.
            check(mode + "_non_ascii_use_db", () -> {
                try (Statement st = conn.createStatement()) {
                    st.execute("IF DB_ID(N'café_jdbc') IS NULL CREATE DATABASE [café_jdbc]");
                    st.execute("USE [café_jdbc]");
                    try (ResultSet rs = st.executeQuery("SELECT DB_NAME()")) {
                        rs.next();
                        assertTrue("café_jdbc".equals(rs.getString(1)), "unexpected DB_NAME: " + rs.getString(1));
                    }
                    st.execute("USE [master]");
                }
            });

            // 6. JDBC DatabaseMetaData RPC stress suite.
            check(mode + "_md_getCatalogs", () -> {
                try (ResultSet rs = md.getCatalogs()) {
                    boolean foundMaster = false;
                    while (rs.next()) {
                        if ("master".equalsIgnoreCase(rs.getString("TABLE_CAT"))) {
                            foundMaster = true;
                        }
                    }
                    assertTrue(foundMaster, "getCatalogs() missing 'master'");
                }
            });

            check(mode + "_md_getTables", () -> {
                boolean sawTable = false;
                boolean sawView = false;
                try (ResultSet rs = md.getTables("master", "dbo", "%Jdbc%", new String[]{"TABLE", "VIEW"})) {
                    while (rs.next()) {
                        String name = rs.getString("TABLE_NAME");
                        String type = rs.getString("TABLE_TYPE");
                        if ("JdbcOrders".equalsIgnoreCase(name) && "TABLE".equalsIgnoreCase(type)) sawTable = true;
                        if ("vJdbcOrders".equalsIgnoreCase(name) && "VIEW".equalsIgnoreCase(type)) sawView = true;
                    }
                }
                assertTrue(sawTable && sawView, "getTables missing JdbcOrders=" + sawTable + " vJdbcOrders=" + sawView);
            });

            check(mode + "_md_getColumns_table", () -> {
                boolean sawOrderId = false;
                boolean sawAmount = false;
                try (ResultSet rs = md.getColumns("master", "dbo", "JdbcOrders", "%")) {
                    while (rs.next()) {
                        String col = rs.getString("COLUMN_NAME");
                        if ("OrderId".equalsIgnoreCase(col)) {
                            sawOrderId = true;
                            assertTrue(rs.getInt("DATA_TYPE") == Types.INTEGER, "OrderId DATA_TYPE=" + rs.getInt("DATA_TYPE"));
                            assertTrue("NO".equalsIgnoreCase(rs.getString("IS_NULLABLE")), "OrderId should be NOT NULL");
                        }
                        if ("Amount".equalsIgnoreCase(col)) {
                            sawAmount = true;
                            assertTrue(rs.getInt("DECIMAL_DIGITS") == 2, "Amount scale=" + rs.getInt("DECIMAL_DIGITS"));
                        }
                    }
                }
                assertTrue(sawOrderId && sawAmount, "getColumns(JdbcOrders) missing OrderId/Amount");
            });

            check(mode + "_md_getColumns_view", () -> {
                int count = 0;
                boolean sawCustomerName = false;
                try (ResultSet rs = md.getColumns("master", "dbo", "vJdbcOrders", "%")) {
                    while (rs.next()) {
                        count++;
                        String col = rs.getString("COLUMN_NAME");
                        if ("CustomerName".equalsIgnoreCase(col)) {
                            sawCustomerName = true;
                            assertTrue("YES".equalsIgnoreCase(rs.getString("IS_NULLABLE")), "LEFT JOIN CustomerName should be nullable");
                        }
                    }
                }
                assertTrue(count == 3 && sawCustomerName, "getColumns(vJdbcOrders) count=" + count + " sawCustomerName=" + sawCustomerName);
            });

            check(mode + "_md_getPrimaryKeys", () -> {
                try (ResultSet rs = md.getPrimaryKeys("master", "dbo", "JdbcOrders")) {
                    assertTrue(rs.next(), "expected PK row");
                    assertTrue("OrderId".equalsIgnoreCase(rs.getString("COLUMN_NAME")), "PK col=" + rs.getString("COLUMN_NAME"));
                }
            });

            check(mode + "_md_getImportedKeys", () -> {
                try (ResultSet rs = md.getImportedKeys("master", "dbo", "JdbcOrders")) {
                    assertTrue(rs.next(), "expected FK row for JdbcOrders");
                    assertTrue("JdbcCustomers".equalsIgnoreCase(rs.getString("PKTABLE_NAME")), "PKTABLE_NAME=" + rs.getString("PKTABLE_NAME"));
                    assertTrue("Id".equalsIgnoreCase(rs.getString("PKCOLUMN_NAME")), "PKCOLUMN_NAME=" + rs.getString("PKCOLUMN_NAME"));
                    assertTrue("CustomerId".equalsIgnoreCase(rs.getString("FKCOLUMN_NAME")), "FKCOLUMN_NAME=" + rs.getString("FKCOLUMN_NAME"));
                }
            });

            check(mode + "_md_getExportedKeys", () -> {
                try (ResultSet rs = md.getExportedKeys("master", "dbo", "JdbcCustomers")) {
                    assertTrue(rs.next(), "expected exported FK row for JdbcCustomers");
                    assertTrue("JdbcOrders".equalsIgnoreCase(rs.getString("FKTABLE_NAME")), "FKTABLE_NAME=" + rs.getString("FKTABLE_NAME"));
                }
            });

            check(mode + "_md_getIndexInfo", () -> {
                boolean sawIdx = false;
                try (ResultSet rs = md.getIndexInfo("master", "dbo", "JdbcOrders", false, false)) {
                    while (rs.next()) {
                        String idxName = rs.getString("INDEX_NAME");
                        if ("IX_JdbcOrders_Customer".equalsIgnoreCase(idxName)) {
                            sawIdx = true;
                        }
                    }
                }
                assertTrue(sawIdx, "getIndexInfo missing IX_JdbcOrders_Customer");
            });

            check(mode + "_md_getProcedures", () -> {
                boolean sawProc = false;
                try (ResultSet rs = md.getProcedures("master", "dbo", "%JdbcEcho%")) {
                    while (rs.next()) {
                        if (rs.getString("PROCEDURE_NAME").startsWith("usp_JdbcEcho")) {
                            sawProc = true;
                        }
                    }
                }
                assertTrue(sawProc, "getProcedures missing usp_JdbcEcho");
            });

            check(mode + "_md_getProcedureColumns", () -> {
                boolean sawParam = false;
                try (ResultSet rs = md.getProcedureColumns("master", "dbo", "usp_JdbcEcho", "%")) {
                    while (rs.next()) {
                        String col = rs.getString("COLUMN_NAME");
                        if ("@Msg".equalsIgnoreCase(col)) {
                            sawParam = true;
                        }
                    }
                }
                assertTrue(sawParam, "getProcedureColumns missing @Msg");
            });

            check(mode + "_md_getTypeInfo", () -> {
                try (ResultSet rs = md.getTypeInfo()) {
                    int n = countRows(rs);
                    assertTrue(n >= 20, "expected >= 20 types from getTypeInfo(), got " + n);
                }
            });

            check(mode + "_md_getTablePrivileges", () -> {
                try (ResultSet rs = md.getTablePrivileges("master", "dbo", "JdbcOrders")) {
                    int n = countRows(rs);
                    assertTrue(n >= 1, "expected >= 1 privilege row from getTablePrivileges(), got " + n);
                }
            });

            check(mode + "_md_getColumnPrivileges", () -> {
                try (ResultSet rs = md.getColumnPrivileges("master", "dbo", "JdbcOrders", "OrderId")) {
                    int n = countRows(rs);
                    assertTrue(n >= 1, "expected >= 1 privilege row from getColumnPrivileges(), got " + n);
                }
            });
        } catch (Throwable t) {
            failures.add("FAIL [" + mode + "_connect]: " + formatThrowable(t));
            System.out.println("  FAIL [" + mode + "_connect]: " + formatThrowable(t));
        }

        System.out.println("SUMMARY (" + mode + "): " + passed + " passed, " + failures.size() + " failed");
        if (!failures.isEmpty()) {
            System.exit(1);
        }
    }
}
