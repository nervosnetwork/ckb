use super::*;

use crate::store::SQLXPool;
use ckb_app_config::RichIndexerConfig;

const MEMORY_DB: &str = "sqlite://?mode=memory";

async fn connect_sqlite_memory() -> SQLXPool {
    let mut pool = SQLXPool::default();
    let config = RichIndexerConfig {
        store: MEMORY_DB.into(),
        ..Default::default()
    };
    pool.connect(&config).await.unwrap();
    pool
}

#[tokio::test]
async fn empty_transaction_list_skips_spent_cell_reset() {
    let storage = connect_sqlite_memory().await;
    let mut tx = storage.transaction().await.unwrap();

    SQLXPool::new_query("DROP TABLE input")
        .execute(tx.as_mut())
        .await
        .unwrap();

    reset_spent_cells(&[], &mut tx).await.unwrap();

    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn test_script_exists_in_output_finds_type_script_reference() {
    let storage = connect_sqlite_memory().await;
    let mut tx = storage.transaction().await.unwrap();

    SQLXPool::new_query(
        r#"
        INSERT INTO output (
            tx_id,
            output_index,
            capacity,
            lock_script_id,
            type_script_id
        )
        VALUES ($1, $2, $3, $4, $5)
        "#,
    )
    .bind(1_i64)
    .bind(0_i64)
    .bind(100_i64)
    .bind(7_i64)
    .bind(42_i64)
    .execute(tx.as_mut())
    .await
    .unwrap();

    assert!(script_exists_in_output(7, &mut tx).await.unwrap());
    assert!(script_exists_in_output(42, &mut tx).await.unwrap());
    assert!(!script_exists_in_output(99, &mut tx).await.unwrap());

    tx.rollback().await.unwrap();
}
