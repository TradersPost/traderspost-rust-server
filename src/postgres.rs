//! Where the sign-ins are kept, in PostgreSQL. To keep them somewhere else, write the five functions of `Store` for it and give that in `main.rs`.

use std::time::{Duration, SystemTime};

use sqlx::postgres::{PgPool, PgPoolOptions};
use traderspost_relay::{Store, StoreError, async_trait};

/// Keeps values and claims in one table. What it gets is encrypted already. The times are those of the database, which all processes share.
pub struct Postgres(PgPool);

impl Postgres {
    pub async fn open(address: &str) -> sqlx::Result<Self> {
        let pool = PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(10))
            .connect(address)
            .await?;
        // The lock is for processes that start at the same time.
        let mut once = pool.begin().await?;
        for statement in [
            "SELECT pg_advisory_xact_lock(hashtext('traderspost_server'))",
            "CREATE TABLE IF NOT EXISTS traderspost_server (key text PRIMARY KEY, value bytea, holder text, ends timestamptz NOT NULL)",
            "CREATE INDEX IF NOT EXISTS traderspost_server_ends ON traderspost_server (ends)",
        ] {
            sqlx::query(statement).execute(&mut *once).await?;
        }
        once.commit().await?;

        Ok(Postgres(pool))
    }
}

#[async_trait]
impl Store for Postgres {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let value = sqlx::query_scalar("SELECT value FROM traderspost_server WHERE key = $1 AND ends > now()");

        Ok(value.bind(key).fetch_optional(&self.0).await?)
    }

    async fn put(&self, key: &str, value: &[u8], ends: SystemTime) -> Result<(), StoreError> {
        let old = "DELETE FROM traderspost_server WHERE ends < now() - interval '1 minute'";
        sqlx::query(old).execute(&self.0).await?;
        let put = sqlx::query(
            "INSERT INTO traderspost_server (key, value, ends) VALUES ($1, $2, to_timestamp($3))
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, ends = EXCLUDED.ends",
        );
        let ends = ends.duration_since(SystemTime::UNIX_EPOCH)?.as_secs_f64();
        put.bind(key).bind(value).bind(ends).execute(&self.0).await?;

        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<bool, StoreError> {
        let was = sqlx::query_scalar("DELETE FROM traderspost_server WHERE key = $1 RETURNING ends > now()");

        Ok(was.bind(key).fetch_optional(&self.0).await?.unwrap_or(false))
    }

    async fn keys(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        let keys = sqlx::query_scalar("SELECT key FROM traderspost_server WHERE starts_with(key, $1) AND ends > now()");

        Ok(keys.bind(prefix).fetch_all(&self.0).await?)
    }

    /// It is one statement, so that two processes cannot both get the key.
    async fn claim(&self, key: &str, holder: &str, lasts: Duration) -> Result<bool, StoreError> {
        let claim = sqlx::query(
            "INSERT INTO traderspost_server AS held (key, holder, ends)
             VALUES ('claim ' || $1, $2, now() + make_interval(secs => $3))
             ON CONFLICT (key) DO UPDATE SET holder = EXCLUDED.holder, ends = EXCLUDED.ends
             WHERE held.holder = EXCLUDED.holder OR held.ends <= now()",
        );
        let done = claim
            .bind(key)
            .bind(holder)
            .bind(lasts.as_secs_f64())
            .execute(&self.0)
            .await?;

        Ok(done.rows_affected() == 1)
    }
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::sync::Arc;

    use futures_util::future::join_all;
    use traderspost_relay::MemoryStore;

    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    /// The one in memory and, with TEST_DATABASE_URL, the one in PostgreSQL. Add yours: all must do the same.
    async fn stores() -> Vec<Arc<dyn Store>> {
        let mut all: Vec<Arc<dyn Store>> = vec![Arc::new(MemoryStore::new())];
        match env::var("TEST_DATABASE_URL") {
            Ok(address) => {
                // Like processes that start at the same time.
                for opened in join_all((0..5).map(|_| Postgres::open(&address))).await {
                    all.push(Arc::new(opened.unwrap()));
                }
                all.truncate(2);
            }
            Err(_) => println!("PostgreSQL is not tested: TEST_DATABASE_URL is not set."),
        }

        all
    }

    fn new_key() -> String {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap();

        format!("test/{}/", now.as_nanos())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_keeps_what_it_should() {
        for store in stores().await {
            let (key, old) = (format!("{}a", new_key()), new_key());
            let now = SystemTime::now();
            assert_eq!(store.get(&key).await.unwrap(), None);
            store.put(&key, b"one", now + HOUR).await.unwrap();
            store.put(&key, b"two", now + HOUR).await.unwrap();
            store.put(&old, b"gone", now - Duration::from_secs(1)).await.unwrap();
            assert_eq!(store.get(&key).await.unwrap().unwrap(), b"two");
            assert_eq!(store.get(&old).await.unwrap(), None);
            assert!(!store.delete(&old).await.unwrap());
            assert_eq!(store.keys(&key[..key.len() - 1]).await.unwrap(), [key.as_str()]);
            // Of many at the same time one takes it, and one gets the claim.
            let many = (0..20).map(|number| {
                let (store, key) = (store.clone(), key.clone());
                tokio::spawn(async move {
                    let holder = format!("holder {number}");
                    let (took, claimed) = tokio::join!(store.delete(&key), store.claim(&key, &holder, HOUR));

                    (took.unwrap(), claimed.unwrap())
                })
            });
            let many: Vec<_> = join_all(many).await.into_iter().map(Result::unwrap).collect();
            assert_eq!(many.iter().filter(|(took, _)| *took).count(), 1);
            assert_eq!(many.iter().filter(|(_, claimed)| *claimed).count(), 1);
            assert_eq!(store.get(&key).await.unwrap(), None); // a claim is not a value
        }
    }

    #[tokio::test]
    async fn a_claim_can_be_longer_given_back_and_run_out() {
        for store in stores().await {
            let key = new_key();
            let short = Duration::from_millis(300);
            for (holder, lasts, wanted) in [
                ("one", HOUR, true),
                ("two", HOUR, false),
                ("two", Duration::ZERO, false),
                ("one", HOUR, true),
                ("one", Duration::ZERO, true),
                ("two", short, true),
                ("one", HOUR, false),
            ] {
                assert_eq!(
                    store.claim(&key, holder, lasts).await.unwrap(),
                    wanted,
                    "{holder} {lasts:?}"
                );
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert!(store.claim(&key, "one", HOUR).await.unwrap(), "it did not run out");
        }
    }
}
