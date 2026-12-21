CREATE TABLE dbo.fw_tenants (
    tenant_id INT NOT NULL PRIMARY KEY,
    slug NVARCHAR(64) NOT NULL UNIQUE,
    name NVARCHAR(128) NOT NULL,
    is_active BIT NOT NULL DEFAULT 1
);

CREATE TABLE dbo.fw_accounts (
    account_id INT NOT NULL PRIMARY KEY,
    tenant_id INT NOT NULL CONSTRAINT FK_fw_acc_tenant FOREIGN KEY REFERENCES dbo.fw_tenants(tenant_id),
    balance DECIMAL(18, 4) NOT NULL DEFAULT 0,
    CONSTRAINT CK_fw_acc_nonneg CHECK (balance >= 0)
);

CREATE TABLE dbo.fw_ledger (
    account_id INT NOT NULL CONSTRAINT FK_fw_led_acc FOREIGN KEY REFERENCES dbo.fw_accounts(account_id),
    seq INT NOT NULL,
    delta DECIMAL(18, 4) NOT NULL,
    note NVARCHAR(200) NULL,
    PRIMARY KEY (account_id, seq)
);

CREATE TABLE dbo.fw_audit (
    audit_id INT IDENTITY(1,1) PRIMARY KEY,
    account_id INT NOT NULL,
    action NVARCHAR(32) NOT NULL
);

CREATE INDEX IX_fw_accounts_tenant ON dbo.fw_accounts(tenant_id);
