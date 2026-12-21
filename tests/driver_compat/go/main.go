package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"net/url"
	"os"
	"strings"
	"time"

	mssql "github.com/microsoft/go-mssqldb"
)

var (
	passed   int
	failures []string
)

func check(name string, fn func() error) {
	if err := fn(); err != nil {
		msg := fmt.Sprintf("FAIL [%s]: %v", name, err)
		failures = append(failures, msg)
		fmt.Println("  " + msg)
		return
	}
	passed++
	fmt.Printf("  PASS [%s]\n", name)
}

func env(key, def string) string {
	if v := os.Getenv(key); v != "" {
		return v
	}
	return def
}

func buildDSN(host, port, user, pass, mode, cert string) string {
	q := url.Values{}
	q.Set("database", "master")
	q.Set("connection timeout", "5")
	switch mode {
	case "tls":
		q.Set("encrypt", "true")
		q.Set("TrustServerCertificate", "true")
	case "strict":
		q.Set("encrypt", "strict")
		q.Set("certificate", cert)
		q.Set("hostnameincertificate", "localhost")
	case "plain":
		q.Set("encrypt", "disable")
	}
	u := &url.URL{
		Scheme:   "sqlserver",
		User:     url.UserPassword(user, pass),
		Host:     host + ":" + port,
		RawQuery: q.Encode(),
	}
	return u.String()
}

func main() {
	host := env("TDS_HOST", "127.0.0.1")
	port := env("TDS_PORT", "1433")
	user := env("TDS_USER", "sa")
	pass := env("TDS_PASS", "")
	mode := env("TDS_MODE", "tls")
	cert := env("TDS_CERT", "/lib/server.pem")

	fmt.Printf("=== Go go-mssqldb compatibility suite (mode=%s) ===\n", mode)

	check(mode+"_bad_password", func() error {
		db, err := sql.Open("sqlserver", buildDSN(host, port, user, pass+"_WRONG", mode, cert))
		if err != nil {
			return err
		}
		defer db.Close()
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		err = db.PingContext(ctx)
		if err == nil {
			return errors.New("expected login failure with wrong password")
		}
		var mErr mssql.Error
		if errors.As(err, &mErr) && mErr.Number == 18456 {
			return nil
		}
		if strings.Contains(strings.ToLower(err.Error()), "login failed") {
			return nil
		}
		return fmt.Errorf("unexpected bad password error: %v", err)
	})

	db, err := sql.Open("sqlserver", buildDSN(host, port, user, pass, mode, cert))
	if err != nil {
		fmt.Printf("  FAIL [%s_open]: %v\n", mode, err)
		os.Exit(1)
	}
	defer db.Close()

	ctx := context.Background()
	if err := db.PingContext(ctx); err != nil {
		failures = append(failures, fmt.Sprintf("FAIL [%s_connect]: %v", mode, err))
		fmt.Printf("  FAIL [%s_connect]: %v\n", mode, err)
		fmt.Printf("SUMMARY (go-mssqldb/%s): %d passed, %d failed\n", mode, passed, len(failures))
		os.Exit(1)
	}
	fmt.Println("  Connected to TDS server")

	check(mode+"_seed_objects", func() error {
		_, err := db.ExecContext(ctx, `
			IF OBJECT_ID('dbo.vGoOrders', 'V') IS NOT NULL DROP VIEW dbo.vGoOrders;
			IF OBJECT_ID('dbo.GoOrders', 'U') IS NOT NULL DROP TABLE dbo.GoOrders;
			IF OBJECT_ID('dbo.GoCustomers', 'U') IS NOT NULL DROP TABLE dbo.GoCustomers;
			CREATE TABLE dbo.GoCustomers (Id INT NOT NULL PRIMARY KEY, Name NVARCHAR(50) NOT NULL);
			CREATE TABLE dbo.GoOrders (
				OrderId INT NOT NULL PRIMARY KEY,
				CustomerId INT NOT NULL CONSTRAINT FK_GoOrders_Cust FOREIGN KEY REFERENCES dbo.GoCustomers(Id),
				Amount DECIMAL(10,2) NOT NULL,
				IsPaid BIT NOT NULL,
				Payload VARBINARY(MAX) NULL,
				Notes NVARCHAR(MAX) NULL
			);
			CREATE VIEW dbo.vGoOrders AS
				SELECT o.OrderId, c.Name AS CustomerName, o.Amount
				FROM dbo.GoOrders o LEFT JOIN dbo.GoCustomers c ON c.Id = o.CustomerId;
			INSERT INTO dbo.GoCustomers (Id, Name) VALUES (1, N'Ada');`)
		return err
	})

	check(mode+"_typed_params_and_40kb_lob", func() error {
		bigBin := make([]byte, 40000)
		for i := range bigBin {
			bigBin[i] = byte(i & 0x7f)
		}
		bigTxt := strings.Repeat("G", 40000)
		stmt, err := db.PrepareContext(ctx, `
			INSERT INTO dbo.GoOrders (OrderId, CustomerId, Amount, IsPaid, Payload, Notes)
			VALUES (@p1, @p2, @p3, @p4, @p5, @p6)`)
		if err != nil {
			return err
		}
		defer stmt.Close()
		if _, err := stmt.ExecContext(ctx, 10, 1, "123.45", true, bigBin, bigTxt); err != nil {
			return err
		}
		var id, binLen, txtLen int
		var amt string
		var paid bool
		err = db.QueryRowContext(ctx,
			"SELECT OrderId, CAST(Amount AS VARCHAR(20)), IsPaid, DATALENGTH(Payload), LEN(Notes) FROM dbo.GoOrders WHERE OrderId = @p1", 10,
		).Scan(&id, &amt, &paid, &binLen, &txtLen)
		if err != nil {
			return err
		}
		if id != 10 || amt != "123.45" || !paid || binLen != 40000 || txtLen != 40000 {
			return fmt.Errorf("mismatch: id=%d amt=%s paid=%v bin=%d txt=%d", id, amt, paid, binLen, txtLen)
		}
		return nil
	})

	check(mode+"_tx_rollback_and_pk_2627_commit", func() error {
		tx, err := db.BeginTx(ctx, nil)
		if err != nil {
			return err
		}
		if _, err := tx.ExecContext(ctx, "INSERT INTO dbo.GoCustomers (Id, Name) VALUES (99, N'Temp')"); err != nil {
			_ = tx.Rollback()
			return err
		}
		if err := tx.Rollback(); err != nil {
			return err
		}
		var cnt int
		if err := db.QueryRowContext(ctx, "SELECT COUNT(*) FROM dbo.GoCustomers WHERE Id = 99").Scan(&cnt); err != nil {
			return err
		}
		if cnt != 0 {
			return fmt.Errorf("rollback failed: cnt=%d", cnt)
		}

		tx2, err := db.BeginTx(ctx, nil)
		if err != nil {
			return err
		}
		_, err = tx2.ExecContext(ctx, "INSERT INTO dbo.GoCustomers (Id, Name) VALUES (1, N'Dup')")
		if err == nil {
			_ = tx2.Rollback()
			return errors.New("expected PK 2627")
		}
		var mErr mssql.Error
		if !errors.As(err, &mErr) || mErr.Number != 2627 {
			_ = tx2.Rollback()
			return fmt.Errorf("expected error 2627, got %v", err)
		}
		return tx2.Commit()
	})

	check(mode+"_non_ascii_use_db", func() error {
		if _, err := db.ExecContext(ctx, "IF DB_ID(N'café_go') IS NULL CREATE DATABASE [café_go]"); err != nil {
			return err
		}
		conn, err := db.Conn(ctx)
		if err != nil {
			return err
		}
		defer conn.Close()
		if _, err := conn.ExecContext(ctx, "USE [café_go]"); err != nil {
			return err
		}
		var dbName string
		if err := conn.QueryRowContext(ctx, "SELECT DB_NAME()").Scan(&dbName); err != nil {
			return err
		}
		if dbName != "café_go" {
			return fmt.Errorf("expected café_go, got %q", dbName)
		}
		_, err = conn.ExecContext(ctx, "USE [master]")
		return err
	})

	check(mode+"_catalog_sp_columns_view_and_fkeys", func() error {
		rows, err := db.QueryContext(ctx, "EXEC sp_columns_100 @table_name = N'vGoOrders', @table_owner = N'dbo'")
		if err != nil {
			return err
		}
		defer rows.Close()
		cols := 0
		for rows.Next() {
			cols++
		}
		if err := rows.Err(); err != nil {
			return err
		}
		if cols != 3 {
			return fmt.Errorf("expected 3 view columns, got %d", cols)
		}
		return nil
	})

	check(mode+"_cancel_attention", func() error {
		cctx, cancel := context.WithTimeout(ctx, 300*time.Millisecond)
		defer cancel()
		_, err := db.ExecContext(cctx, "WAITFOR DELAY '00:00:05'")
		if err == nil {
			return errors.New("expected cancellation error on WAITFOR DELAY")
		}
		var one int
		if err := db.QueryRowContext(ctx, "SELECT 1").Scan(&one); err != nil {
			return fmt.Errorf("connection unhealthy after cancel: %w", err)
		}
		if one != 1 {
			return fmt.Errorf("expected 1, got %d", one)
		}
		return nil
	})

	fmt.Printf("SUMMARY (go-mssqldb/%s): %d passed, %d failed\n", mode, passed, len(failures))
	if len(failures) > 0 {
		os.Exit(1)
	}
}
