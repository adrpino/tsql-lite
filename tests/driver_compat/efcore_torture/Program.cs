using Microsoft.Data.SqlClient;
using Microsoft.EntityFrameworkCore;

var connStr = args.Length > 0
    ? args[0]
    : throw new ArgumentException("Usage: EfTorture <connectionString>");

var passed = 0;
var failures = new List<string>();

async Task Check(string name, Func<Task> fn)
{
    try
    {
        await fn();
        passed++;
        Console.WriteLine($"  PASS [{name}]");
    }
    catch (Exception ex)
    {
        var msg = $"FAIL [{name}]: {ex.GetType().Name}: {ex.Message}";
        failures.Add(msg);
        Console.WriteLine("  " + msg);
    }
}

Console.WriteLine("=== EF Core 8 Torture Suite ===");

var opts = new DbContextOptionsBuilder<AppDb>()
    .UseSqlServer(connStr)
    .Options;

await Check("ef_generate_create_script_and_apply", async () =>
{
    await using var db = new AppDb(opts);
    await using var conn = new SqlConnection(connStr);
    await conn.OpenAsync();
    // Clean slate
    foreach (var drop in new[]
    {
        "IF OBJECT_ID('dbo.EfOrderItems', 'U') IS NOT NULL DROP TABLE dbo.EfOrderItems",
        "IF OBJECT_ID('dbo.EfOrders', 'U') IS NOT NULL DROP TABLE dbo.EfOrders",
        "IF OBJECT_ID('dbo.EfUsers', 'U') IS NOT NULL DROP TABLE dbo.EfUsers",
        "IF OBJECT_ID('dbo.EfOrgs', 'U') IS NOT NULL DROP TABLE dbo.EfOrgs",
        "IF OBJECT_ID('dbo.__EFMigrationsHistory', 'U') IS NOT NULL DROP TABLE dbo.__EFMigrationsHistory",
    })
    {
        await using var cmd = new SqlCommand(drop, conn);
        await cmd.ExecuteNonQueryAsync();
    }

    var script = db.Database.GenerateCreateScript();
    foreach (var batch in script.Split("\nGO", StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries))
    {
        var sql = batch.Trim();
        if (string.IsNullOrWhiteSpace(sql)) continue;
        await using var cmd = new SqlCommand(sql, conn);
        await cmd.ExecuteNonQueryAsync();
    }

    await using var histCmd = new SqlCommand(
        "CREATE TABLE dbo.__EFMigrationsHistory (MigrationId NVARCHAR(150) NOT NULL PRIMARY KEY, ProductVersion NVARCHAR(32) NOT NULL);" +
        "INSERT INTO dbo.__EFMigrationsHistory VALUES (N'20261221_Init', N'8.0.10');",
        conn);
    await histCmd.ExecuteNonQueryAsync();
});

await Check("ef_complex_graph_crud_and_cascade", async () =>
{
    await using var db = new AppDb(opts);
    var org = new Org { Slug = "acme", Name = "Acme Corp" };
    var mgr = new User { Org = org, Email = "mgr@acme.io", DisplayName = "Mgr" };
    var dev = new User { Org = org, Email = "dev@acme.io", DisplayName = "Dev", Manager = mgr };
    var order = new Order
    {
        Org = org,
        User = dev,
        Total = 199.9875m,
        Notes = new string('E', 35_000),
        Items = new List<OrderItem>
        {
            new() { LineNo = 1, Sku = "SKU-A", Amount = 100.0000m },
            new() { LineNo = 2, Sku = "SKU-B", Amount = 99.9875m },
        }
    };
    db.Orgs.Add(org);
    db.Users.AddRange(mgr, dev);
    db.Orders.Add(order);
    await db.SaveChangesAsync();

    var loaded = await db.Orders
        .Include(o => o.Org)
        .Include(o => o.User).ThenInclude(u => u!.Manager)
        .Include(o => o.Items)
        .SingleAsync(o => o.Id == order.Id);
    if (loaded.Total != 199.9875m || loaded.Items.Count != 2 || loaded.Notes?.Length != 35_000)
        throw new Exception($"unexpected order state: total={loaded.Total} items={loaded.Items.Count} notes={loaded.Notes?.Length}");
    if (loaded.User?.Manager?.Email != "mgr@acme.io")
        throw new Exception("self-referencing manager include failed");

    // Update + SaveChanges
    loaded.Total = 250.0000m;
    await db.SaveChangesAsync();

    // Cascade delete order -> deletes items
    db.Orders.Remove(loaded);
    await db.SaveChangesAsync();
    var remainingItems = await db.OrderItems.CountAsync();
    if (remainingItems != 0)
        throw new Exception($"cascade delete left {remainingItems} order items");
});

await Check("ef_tx_rollback_and_unique_violation", async () =>
{
    await using var db = new AppDb(opts);
    await using var tx = await db.Database.BeginTransactionAsync();
    db.Orgs.Add(new Org { Slug = "temp-rb", Name = "Temp" });
    await db.SaveChangesAsync();
    await tx.RollbackAsync();

    if (await db.Orgs.AnyAsync(o => o.Slug == "temp-rb"))
        throw new Exception("rollback did not revert org");

    var dupHit = false;
    try
    {
        db.Orgs.Add(new Org { Slug = "acme", Name = "Dup" });
        await db.SaveChangesAsync();
    }
    catch (DbUpdateException ex) when (ex.InnerException is SqlException se && (se.Number == 2601 || se.Number == 2627))
    {
        dupHit = true;
    }
    if (!dupHit)
        throw new Exception("expected unique constraint 2601/2627 on duplicate Org.Slug");
});

await Check("ef_8_parallel_tasks_stress", async () =>
{
    var tasks = Enumerable.Range(0, 8).Select(async wid =>
    {
        await using var db = new AppDb(opts);
        for (var i = 0; i < 8; i++)
        {
            var org = new Org { Slug = $"p-{wid}-{i}-{Guid.NewGuid():N}"[..24], Name = $"Parallel {wid}-{i}" };
            db.Orgs.Add(org);
            await db.SaveChangesAsync();
            var cnt = await db.Orgs.CountAsync(o => o.Id == org.Id);
            if (cnt != 1) throw new Exception($"worker {wid}-{i} lost inserted row");
        }
    });
    await Task.WhenAll(tasks);
});

Console.WriteLine($"SUMMARY (efcore_torture): {passed} passed, {failures.Count} failed");
if (failures.Count > 0) Environment.Exit(1);

public class Org
{
    public int Id { get; set; }
    public string Slug { get; set; } = "";
    public string Name { get; set; } = "";
}

public class User
{
    public int Id { get; set; }
    public int OrgId { get; set; }
    public Org? Org { get; set; }
    public int? ManagerId { get; set; }
    public User? Manager { get; set; }
    public string Email { get; set; } = "";
    public string DisplayName { get; set; } = "";
}

public class Order
{
    public int Id { get; set; }
    public int OrgId { get; set; }
    public Org? Org { get; set; }
    public int UserId { get; set; }
    public User? User { get; set; }
    public decimal Total { get; set; }
    public string? Notes { get; set; }
    public List<OrderItem> Items { get; set; } = new();
}

public class OrderItem
{
    public int OrderId { get; set; }
    public int LineNo { get; set; }
    public string Sku { get; set; } = "";
    public decimal Amount { get; set; }
}

public class AppDb : DbContext
{
    public AppDb(DbContextOptions<AppDb> opts) : base(opts) { }
    public DbSet<Org> Orgs => Set<Org>();
    public DbSet<User> Users => Set<User>();
    public DbSet<Order> Orders => Set<Order>();
    public DbSet<OrderItem> OrderItems => Set<OrderItem>();

    protected override void OnModelCreating(ModelBuilder b)
    {
        b.Entity<Org>(e =>
        {
            e.ToTable("EfOrgs", "dbo");
            e.HasKey(x => x.Id);
            e.Property(x => x.Slug).HasMaxLength(64).IsRequired();
            e.HasIndex(x => x.Slug).IsUnique();
        });
        b.Entity<User>(e =>
        {
            e.ToTable("EfUsers", "dbo");
            e.HasKey(x => x.Id);
            e.HasOne(x => x.Org).WithMany().HasForeignKey(x => x.OrgId).OnDelete(DeleteBehavior.Restrict);
            e.HasOne(x => x.Manager).WithMany().HasForeignKey(x => x.ManagerId).OnDelete(DeleteBehavior.NoAction);
        });
        b.Entity<Order>(e =>
        {
            e.ToTable("EfOrders", "dbo");
            e.HasKey(x => x.Id);
            e.Property(x => x.Total).HasPrecision(18, 4);
            e.HasOne(x => x.Org).WithMany().HasForeignKey(x => x.OrgId).OnDelete(DeleteBehavior.Restrict);
            e.HasOne(x => x.User).WithMany().HasForeignKey(x => x.UserId).OnDelete(DeleteBehavior.Restrict);
            e.HasMany(x => x.Items).WithOne().HasForeignKey(i => i.OrderId).OnDelete(DeleteBehavior.Cascade);
        });
        b.Entity<OrderItem>(e =>
        {
            e.ToTable("EfOrderItems", "dbo");
            e.HasKey(x => new { x.OrderId, x.LineNo });
            e.Property(x => x.Amount).HasPrecision(18, 4);
        });
    }
}
