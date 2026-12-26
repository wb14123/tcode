use crate::protocol::ClientMessage;

#[test]
fn set_token_limit_round_trips_a_value() -> anyhow::Result<()> {
    let msg = ClientMessage::SetTokenLimit {
        limit_percent: Some(80),
    };
    let json = serde_json::to_string(&msg)?;
    assert_eq!(json, r#"{"SetTokenLimit":{"limit_percent":80}}"#);

    let parsed: ClientMessage = serde_json::from_str(&json)?;
    match parsed {
        ClientMessage::SetTokenLimit { limit_percent } => assert_eq!(limit_percent, Some(80)),
        other => anyhow::bail!("expected SetTokenLimit, got {other:?}"),
    }
    Ok(())
}

#[test]
fn set_token_limit_round_trips_a_clear() -> anyhow::Result<()> {
    let msg = ClientMessage::SetTokenLimit {
        limit_percent: None,
    };
    let json = serde_json::to_string(&msg)?;
    assert_eq!(json, r#"{"SetTokenLimit":{"limit_percent":null}}"#);

    let parsed: ClientMessage = serde_json::from_str(&json)?;
    match parsed {
        ClientMessage::SetTokenLimit { limit_percent } => assert_eq!(limit_percent, None),
        other => anyhow::bail!("expected SetTokenLimit, got {other:?}"),
    }
    Ok(())
}

/// A clear written without the field still parses as a clear.
#[test]
fn set_token_limit_accepts_a_missing_limit_percent_field() -> anyhow::Result<()> {
    let parsed: ClientMessage = serde_json::from_str(r#"{"SetTokenLimit":{}}"#)?;
    match parsed {
        ClientMessage::SetTokenLimit { limit_percent } => assert_eq!(limit_percent, None),
        other => anyhow::bail!("expected SetTokenLimit, got {other:?}"),
    }
    Ok(())
}
