//! Reading the cloud's answer to a batch.

use dira_contract::SyncAck;

/// Read a 2xx body as the acknowledgement of `batch_id`.
///
/// Anything else is an error, and the batch stays owed: a proxy page, an empty
/// body and another service's JSON all come with a 200 (DIRASH-0079).
pub fn parse_ack(body: &str, batch_id: &str) -> Result<SyncAck, String> {
    let ack: SyncAck = serde_json::from_str(body).map_err(|e| e.to_string())?;
    if ack.batch_id != batch_id {
        return Err("it answers another batch".into());
    }
    Ok(ack)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_ack_for_this_batch_counts() {
        let ack = parse_ack(
            r#"{"batchId":"01ABC","recordsMissing":2,"accepted":0,"dataEpoch":"ep-1"}"#,
            "01ABC",
        )
        .unwrap();
        assert_eq!(ack.records_missing, 2);
        assert_eq!(ack.accepted, Some(0), "a reported 0 is a fact");
        assert_eq!(ack.duplicates, None, "unreported is not 0");
        assert_eq!(ack.data_epoch.as_deref(), Some("ep-1"));
        for body in [
            "",
            "{}",
            "null",
            "<html>Welcome</html>",
            // What a 0.x cloud answered.
            r#"{"status":"accepted","batchId":"01ABC","sync":{}}"#,
            r#"{"batchId":"01OTHER","recordsMissing":0}"#,
        ] {
            assert!(parse_ack(body, "01ABC").is_err(), "{body}");
        }
    }
}
