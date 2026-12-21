CREATE VIEW dbo.v_fw_tenant_balance AS
SELECT t.tenant_id, t.slug, COALESCE(SUM(a.balance), 0) AS total_balance
FROM dbo.fw_tenants t
LEFT JOIN dbo.fw_accounts a ON a.tenant_id = t.tenant_id
GROUP BY t.tenant_id, t.slug;
GO

CREATE TRIGGER dbo.TR_fw_accounts_insert
ON dbo.fw_accounts
AFTER INSERT
AS
BEGIN
    INSERT INTO dbo.fw_audit (account_id, action)
    SELECT account_id, N'CREATED' FROM inserted;
END;
GO

CREATE PROCEDURE dbo.usp_fw_open_account
    @tenant_id INT,
    @account_id INT,
    @initial DECIMAL(18, 4),
    @out_balance DECIMAL(18, 4) OUTPUT
AS
BEGIN
    INSERT INTO dbo.fw_accounts (account_id, tenant_id, balance)
    VALUES (@account_id, @tenant_id, @initial);
    SET @out_balance = @initial;
END;
GO
