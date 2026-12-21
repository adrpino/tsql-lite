CREATE OR ALTER VIEW dbo.v_fw_report AS
SELECT tenant_id, slug, total_balance FROM dbo.v_fw_tenant_balance;
GO
