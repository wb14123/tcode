use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use clap::Parser;
use tcode_runtime::protocol::{RuntimeOwnerKind, ServerMessage, SessionRuntimeInfo};
use tcode_runtime::session::Session;
use tcode_runtime::session::{SessionMode, read_session_mode};

use super::test_support::{HomeGuard, TestDir};

#[test]
fn browser_without_vnc_parses() -> anyhow::Result<()> {
    let cli = crate::Cli::try_parse_from(["tcode", "browser"])?;
    let Some(crate::Commands::Browser { vnc, .. }) = cli.command else {
        anyhow::bail!("expected browser command");
    };
    assert!(!vnc);
    Ok(())
}

#[test]
fn browser_vnc_uses_default_options() -> anyhow::Result<()> {
    let cli = crate::Cli::try_parse_from(["tcode", "browser", "--vnc"])?;
    let Some(crate::Commands::Browser {
        vnc,
        vnc_port,
        vnc_bind_host,
        vnc_size,
    }) = cli.command
    else {
        anyhow::bail!("expected browser command");
    };
    assert!(vnc);
    assert_eq!(vnc_port, 6080);
    assert_eq!(vnc_bind_host, Ipv4Addr::LOCALHOST);
    assert_eq!(
        vnc_size,
        crate::VncSize {
            width: 1440,
            height: 900,
        }
    );
    Ok(())
}

#[test]
fn browser_vnc_accepts_all_options() -> anyhow::Result<()> {
    let cli = crate::Cli::try_parse_from([
        "tcode",
        "browser",
        "--vnc",
        "--vnc-port",
        "6090",
        "--vnc-bind-host",
        "0.0.0.0",
        "--vnc-size",
        "1920x1080",
    ])?;
    let Some(crate::Commands::Browser {
        vnc,
        vnc_port,
        vnc_bind_host,
        vnc_size,
    }) = cli.command
    else {
        anyhow::bail!("expected browser command");
    };
    assert!(vnc);
    assert_eq!(vnc_port, 6090);
    assert_eq!(vnc_bind_host, Ipv4Addr::UNSPECIFIED);
    assert_eq!(
        vnc_size,
        crate::VncSize {
            width: 1920,
            height: 1080,
        }
    );
    Ok(())
}

#[test]
fn browser_vnc_options_require_vnc() {
    for (flag, value) in [
        ("--vnc-port", "6080"),
        ("--vnc-port", "6090"),
        ("--vnc-bind-host", "127.0.0.1"),
        ("--vnc-bind-host", "0.0.0.0"),
        ("--vnc-size", "1440x900"),
        ("--vnc-size", "1920x1080"),
    ] {
        let result = crate::Cli::try_parse_from(["tcode", "browser", flag, value]);
        let Err(error) = result else {
            panic!("{flag} {value} must require --vnc");
        };
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert!(error.to_string().contains("--vnc"));
    }
}

#[test]
fn browser_vnc_rejects_invalid_ports() {
    for port in ["0", "65536", "invalid"] {
        assert!(
            crate::Cli::try_parse_from(["tcode", "browser", "--vnc", "--vnc-port", port]).is_err(),
            "port {port} must fail"
        );
    }
}

#[test]
fn browser_vnc_accepts_port_limits() -> anyhow::Result<()> {
    for port in [1, u16::MAX] {
        let cli = crate::Cli::try_parse_from([
            "tcode",
            "browser",
            "--vnc",
            "--vnc-port",
            &port.to_string(),
        ])?;
        let Some(crate::Commands::Browser { vnc_port, .. }) = cli.command else {
            anyhow::bail!("expected browser command");
        };
        assert_eq!(vnc_port, port);
    }
    Ok(())
}

#[test]
fn browser_vnc_rejects_invalid_sizes() {
    for size in [
        "1440",
        "1440X900",
        "0x900",
        "1440x0",
        "8193x900",
        "1440x8193",
    ] {
        assert!(
            crate::Cli::try_parse_from(["tcode", "browser", "--vnc", "--vnc-size", size]).is_err(),
            "size {size} must fail"
        );
    }
}

#[test]
fn browser_vnc_bind_host_requires_ipv4() {
    for host in ["::1", "localhost", "invalid"] {
        assert!(
            crate::Cli::try_parse_from(["tcode", "browser", "--vnc", "--vnc-bind-host", host])
                .is_err(),
            "host {host} must fail"
        );
    }
}

#[test]
fn vnc_size_accepts_valid_dimensions() -> anyhow::Result<()> {
    for (value, width, height) in [
        ("1440x900", 1440, 900),
        ("1x1", 1, 1),
        ("8192x8192", 8192, 8192),
        ("1x8192", 1, 8192),
        ("8192x1", 8192, 1),
    ] {
        let size = value
            .parse::<crate::VncSize>()
            .map_err(anyhow::Error::msg)?;
        assert_eq!(size, crate::VncSize { width, height });
    }
    Ok(())
}

#[test]
fn vnc_size_rejects_zero_and_above_limit_dimensions() {
    for value in [
        "0x900",
        "1440x0",
        "0x0",
        "8193x900",
        "1440x8193",
        "4294967295x900",
        "1440x4294967295",
        "4294967296x900",
        "1440x4294967296",
    ] {
        assert!(
            value.parse::<crate::VncSize>().is_err(),
            "size {value} must fail"
        );
    }
}

#[test]
fn vnc_size_rejects_malformed_values() {
    for value in [
        "",
        "1440",
        "1440X900",
        "1440x",
        "x900",
        "1440xx900",
        "1440x900x24",
        "-1x900",
        "1440x-1",
        " 1440x900",
        "1440x900 ",
        "widthxheight",
        "1.5x900",
    ] {
        assert!(
            value.parse::<crate::VncSize>().is_err(),
            "size {value} must fail"
        );
    }
}

#[test]
fn remote_without_password_parses() {
    let cli = crate::Cli::try_parse_from(["tcode", "remote", "--port", "1234"])
        .expect("remote --port should parse");
    match cli.command {
        Some(crate::Commands::Remote { port, host, .. }) => {
            assert_eq!(port, 1234);
            assert_eq!(host, IpAddr::V4(Ipv4Addr::LOCALHOST));
        }
        _ => panic!("expected remote command"),
    }
}

#[test]
fn remote_host_flag_accepts_non_loopback_address() {
    let cli =
        crate::Cli::try_parse_from(["tcode", "remote", "--port", "1234", "--host", "0.0.0.0"])
            .expect("remote --host should parse as an IP address");

    match cli.command {
        Some(crate::Commands::Remote { host, .. }) => {
            assert_eq!(host, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        }
        _ => panic!("expected remote command"),
    }
}

#[test]
fn remote_allow_insecure_http_flag_is_accepted() {
    let cli =
        crate::Cli::try_parse_from(["tcode", "remote", "--port", "1234", "--allow-insecure-http"])
            .expect("remote --allow-insecure-http should parse");

    match cli.command {
        Some(crate::Commands::Remote {
            allow_insecure_http,
            ..
        }) => {
            assert!(allow_insecure_http);
        }
        _ => panic!("expected remote command"),
    }
}

#[test]
fn serve_initializes_requested_mode_when_only_stale_socket_exists() -> anyhow::Result<()> {
    let home_dir = TestDir::new("cli_runtime");
    let _home_guard = HomeGuard::set(home_dir.path());
    let session = Session::new("stales01".to_string())?;
    std::fs::write(session.socket_path(), b"stale socket placeholder")?;

    let mode = crate::session_mode_for_serve(&session, SessionMode::WebOnly)?;

    assert_eq!(mode, SessionMode::WebOnly);
    assert_eq!(
        read_session_mode(session.session_dir())?,
        SessionMode::WebOnly
    );
    Ok(())
}

#[test]
fn active_runtime_mode_validation_rejects_mismatch() {
    let info = SessionRuntimeInfo {
        active: true,
        owner_kind: RuntimeOwnerKind::Cli,
        session_mode: SessionMode::Normal,
        runtime_id: "runtime".to_string(),
        active_lease_count: 0,
        lease_timeout_seconds: 60,
    };

    let error = crate::validate_active_runtime_mode("session-id", &info, SessionMode::WebOnly)
        .expect_err("mode mismatch should be rejected");

    assert!(
        error.to_string().contains("session runtime mode mismatch"),
        "unexpected error: {error:#}"
    );
}

#[test]
fn active_runtime_mode_validation_accepts_match() {
    let info = SessionRuntimeInfo {
        active: true,
        owner_kind: RuntimeOwnerKind::Cli,
        session_mode: SessionMode::WebOnly,
        runtime_id: "runtime".to_string(),
        active_lease_count: 0,
        lease_timeout_seconds: 60,
    };

    crate::validate_active_runtime_mode("session-id", &info, SessionMode::WebOnly)
        .expect("matching mode should be accepted");
}

#[test]
fn heartbeat_interval_caps_at_default_for_normal_timeout() {
    assert_eq!(
        crate::cli_runtime::heartbeat_interval(Duration::from_secs(60)),
        Duration::from_secs(10)
    );
}

#[test]
fn heartbeat_interval_scales_down_for_short_timeout() {
    assert_eq!(
        crate::cli_runtime::heartbeat_interval(Duration::from_secs(9)),
        Duration::from_secs(3)
    );
}

#[test]
fn heartbeat_interval_never_returns_zero() {
    assert_eq!(
        crate::cli_runtime::heartbeat_interval(Duration::ZERO),
        Duration::from_secs(1)
    );
}

#[test]
fn heartbeat_retry_delay_backs_off_between_attempts() {
    assert_eq!(
        crate::cli_runtime::heartbeat_retry_delay(1),
        Duration::from_millis(500)
    );
    assert_eq!(
        crate::cli_runtime::heartbeat_retry_delay(2),
        Duration::from_secs(1)
    );
}

#[test]
fn heartbeat_response_treats_unexpected_messages_as_errors() {
    let ack_error = crate::cli_runtime::heartbeat_response_result(Some(ServerMessage::Ack))
        .expect_err("ack should be unexpected for heartbeat");
    assert!(
        ack_error
            .to_string()
            .contains("unexpected lease heartbeat response"),
        "unexpected error: {ack_error:#}"
    );

    let inactive_runtime = ServerMessage::SessionRuntimeInfo(SessionRuntimeInfo {
        active: false,
        owner_kind: RuntimeOwnerKind::Cli,
        session_mode: SessionMode::Normal,
        runtime_id: "runtime".to_string(),
        active_lease_count: 0,
        lease_timeout_seconds: 60,
    });

    let error = crate::cli_runtime::heartbeat_response_result(Some(inactive_runtime))
        .expect_err("inactive runtime info should be unexpected");

    assert!(
        error
            .to_string()
            .contains("unexpected lease heartbeat response"),
        "unexpected error: {error:#}"
    );
}

#[test]
fn set_token_limit_parses_valid_percentages() -> anyhow::Result<()> {
    for percent in [1u8, 80, 100] {
        let cli = crate::Cli::try_parse_from([
            "tcode",
            "--session=abc123xy",
            "set-token-limit",
            &percent.to_string(),
        ])?;
        let Some(crate::Commands::SetTokenLimit {
            percent: parsed,
            clear,
        }) = cli.command
        else {
            anyhow::bail!("expected set-token-limit command");
        };
        assert_eq!(parsed, Some(percent));
        assert!(!clear);
        assert_eq!(cli.session.as_deref(), Some("abc123xy"));
    }
    Ok(())
}

#[test]
fn set_token_limit_parses_clear() -> anyhow::Result<()> {
    let cli =
        crate::Cli::try_parse_from(["tcode", "--session=abc123xy", "set-token-limit", "--clear"])?;
    let Some(crate::Commands::SetTokenLimit { percent, clear }) = cli.command else {
        anyhow::bail!("expected set-token-limit command");
    };
    assert_eq!(percent, None);
    assert!(clear);
    Ok(())
}

#[test]
fn set_token_limit_rejects_invalid_values() {
    for args in [
        vec!["tcode", "set-token-limit", "0"],
        vec!["tcode", "set-token-limit", "101"],
        vec!["tcode", "set-token-limit", "255"],
        vec!["tcode", "set-token-limit", "256"],
        vec!["tcode", "set-token-limit", "abc"],
        vec!["tcode", "set-token-limit", "80%"],
        vec!["tcode", "set-token-limit", ""],
        vec!["tcode", "set-token-limit", "--", "-1"],
    ] {
        let result = crate::Cli::try_parse_from(&args);
        let Err(error) = result else {
            panic!("args {args:?} must fail");
        };
        assert!(
            error
                .to_string()
                .contains("token limit must be an integer from 1 to 100"),
            "unexpected error for {args:?}: {error}"
        );
    }
}

#[test]
fn set_token_limit_requires_a_value_or_clear() {
    let result = crate::Cli::try_parse_from(["tcode", "set-token-limit"]);
    let Err(error) = result else {
        panic!("a missing value without --clear must fail");
    };
    assert_eq!(
        error.kind(),
        clap::error::ErrorKind::MissingRequiredArgument
    );
}

#[test]
fn set_token_limit_rejects_a_value_with_clear() {
    let result = crate::Cli::try_parse_from(["tcode", "set-token-limit", "80", "--clear"]);
    let Err(error) = result else {
        panic!("a value with --clear must fail");
    };
    assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
}

#[test]
fn token_limit_session_accepts_a_root_id_and_rejects_a_subagent_id() {
    crate::ensure_token_limit_session("abc123xy").expect("a root session id must be accepted");
    let error = crate::ensure_token_limit_session("abc123xy/subagent-conv")
        .expect_err("a subagent session id must be rejected");
    assert_eq!(
        error.to_string(),
        "only root sessions can set a token limit"
    );
}
