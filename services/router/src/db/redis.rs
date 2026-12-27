use redis::aio::ConnectionManager;
use redis::Client;
use serde::de::DeserializeOwned;

pub async fn new_client(url: &str) -> anyhow::Result<ConnectionManager> {
    let client = Client::open(url)?;
    let conn = ConnectionManager::new(client).await?;
    Ok(conn)
}

/// Reads a JSON snapshot written by the realtime ingester. `Ok(None)` = key absent or expired.
pub async fn get_json<T: DeserializeOwned>(
    conn: &ConnectionManager,
    key: &str,
) -> anyhow::Result<Option<T>> {
    let mut conn = conn.clone(); // cheap: shares the underlying connection
    let raw: Option<String> = redis::cmd("GET").arg(key).query_async(&mut conn).await?;
    Ok(match raw {
        Some(s) => Some(serde_json::from_str(&s)?),
        None => None,
    })
}