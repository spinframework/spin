use spin_sdk::redis::{Connection, Error};
use spin_sdk::redis_subscriber;

const REDIS_URL: &str = "redis://127.0.0.1:56379";

#[redis_subscriber]
async fn on_message(_message: Vec<u8>) -> Result<(), Error> {
    let conn = Connection::open(REDIS_URL).await?;
    conn.incr("bench:redis_trigger_count").await?;
    Ok(())
}
