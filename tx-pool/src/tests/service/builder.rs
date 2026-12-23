use super::*;

impl TxPoolServiceBuilder {
    pub(crate) fn pool_for_test(&self) -> Arc<Pool> {
        Arc::clone(&self.pool)
    }
}

#[tokio::test]
async fn cancelling_a_publisher_wait_preserves_its_join() {
    let (release, held) = tokio::sync::oneshot::channel();
    let mut publisher = Some(tokio::spawn(async move {
        held.await.unwrap();
        Ok(())
    }));
    {
        let wait = publisher_wait(&mut publisher);
        tokio::pin!(wait);
        assert!(futures_util::poll!(wait).is_pending());
    }
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), publisher_wait(&mut publisher))
        .await
        .expect("the cancelled wait must leave a joinable publisher")
        .unwrap()
        .unwrap();
}
