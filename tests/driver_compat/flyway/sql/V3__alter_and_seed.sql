ALTER TABLE dbo.fw_tenants ADD tier NVARCHAR(32) NOT NULL DEFAULT N'standard';
GO

INSERT INTO dbo.fw_tenants (tenant_id, slug, name) VALUES (1, N'alpha', N'Alpha Inc');
INSERT INTO dbo.fw_accounts (account_id, tenant_id, balance) VALUES (10, 1, 250.5000);
INSERT INTO dbo.fw_accounts (account_id, tenant_id, balance) VALUES (11, 1, 49.5000);
GO

MERGE dbo.fw_tenants AS tgt
USING (SELECT 1 AS tenant_id, N'enterprise' AS tier UNION ALL SELECT 2, N'free') AS src
ON tgt.tenant_id = src.tenant_id
WHEN MATCHED THEN UPDATE SET tgt.tier = src.tier
WHEN NOT MATCHED THEN INSERT (tenant_id, slug, name, tier) VALUES (src.tenant_id, N'beta', N'Beta LLC', src.tier);
GO
