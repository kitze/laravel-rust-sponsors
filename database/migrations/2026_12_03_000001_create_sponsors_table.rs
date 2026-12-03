use laravel::db::{self, AnyTransaction, Driver, col};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("sponsors", |table| {
            table.id();
            table.string("external_id").length(64).unique();
            table.string("placement").length(32);
            table.string("duration").length(32);
            table.integer("duration_days").nullable();
            table.string("status").length(32);
            table.string("name").length(120);
            table.string("tagline").length(255);
            table.text("url");
            table.text("logo_url").nullable();
            table.string("badge").length(64).nullable();
            table.string("owner_email").length(255).nullable();
            table.string("owner_user_id").length(128).nullable();
            table.string("polar_checkout_id").length(128).nullable().unique();
            table.string("polar_order_id").length(128).nullable().unique();
            table.big_integer("expected_amount_cents").nullable();
            table.big_integer("paid_amount_cents").nullable();
            table.integer("weight").default(1);
            table.big_integer("starts_at").nullable();
            table.big_integer("ends_at").nullable();
            table.timestamps();

            table
                .index(["status", "placement", "starts_at", "ends_at"])
                .name("sponsors_active_window_idx");
            table
                .index(["owner_user_id", "created_at"])
                .name("sponsors_owner_created_idx");
            table
                .index(["status", "ends_at"])
                .name("sponsors_status_ends_idx");

            table.check(
                "sponsors_placement_check",
                col("placement").is_in(["spotlight", "grid"]),
            );
            table.check(
                "sponsors_status_check",
                col("status").is_in([
                    "pending",
                    "active",
                    "expired",
                    "canceled",
                    "rejected",
                    "refund_required",
                ]),
            );
            table.check(
                "sponsors_weight_check",
                col("weight").ge(1) & col("weight").le(100),
            );
            table.check(
                "sponsors_expected_amount_check",
                col("expected_amount_cents").is_null() | col("expected_amount_cents").ge(0),
            );
            table.check(
                "sponsors_paid_amount_check",
                col("paid_amount_cents").is_null() | col("paid_amount_cents").ge(0),
            );
            table.check(
                "sponsors_duration_days_check",
                col("duration_days").is_null()
                    | (col("duration_days").ge(1) & col("duration_days").le(3650)),
            );
            table.check(
                "sponsors_window_order_check",
                col("starts_at").is_null()
                    | col("ends_at").is_null()
                    | col("ends_at").gt(col("starts_at")),
            );
        })
        .await?;

    // Singleton lock rows serialize spotlight and grid activations on PostgreSQL
    // (exclusive row lock even when `sponsors` is empty) and upgrade immediately to a
    // write lock on SQLite.
    tx.schema()
        .create("sponsor_inventory_locks", |table| {
            table.string("lock_key").length(32).primary();
            table.big_integer("version").default(0);
        })
        .await?;

    db::query!(
        tx,
        "INSERT INTO sponsor_inventory_locks (lock_key, version)
         VALUES ('spotlight', 0), ('grid', 0)"
    )
    .insert()
    .await?;

    // Database-level backstop guaranteeing at most one active lifetime spotlight on
    // PostgreSQL and SQLite.
    if matches!(tx.driver(), Driver::Postgres | Driver::Sqlite) {
        db::query!(
            tx,
            "CREATE UNIQUE INDEX sponsors_active_lifetime_spotlight_uidx
             ON sponsors (placement)
             WHERE status = 'active' AND placement = 'spotlight' AND duration = 'lifetime'"
        )
        .statement()
        .await?;
    }

    Ok(())
}
