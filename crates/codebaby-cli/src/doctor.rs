//! 环境自检与远端 Runner 健康探活（`codebaby doctor`）。

use codebaby_core::doctor as core_doctor;
use codebaby_core::remote;
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoteDoctorOk {
    remote: String,
    #[serde(flatten)]
    health: remote::HealthResponse,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoteDoctorErr {
    ok: bool,
    remote: String,
    error: String,
}

pub(crate) fn run(
    env: Option<&str>,
    json: bool,
    remote_addr: Option<&str>,
    remote_token_env: Option<&str>,
) -> u8 {
    if let Some(addr) = remote_addr {
        return run_remote(addr, remote_token_env, json);
    }
    let r = core_doctor::run(std::path::Path::new("."), env);
    if json {
        println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
    } else {
        println!("\x1b[1mcodebaby doctor\x1b[0m");
        for c in &r.checks {
            let mark = match c.level {
                core_doctor::CheckLevel::Ok => "\x1b[32m✔\x1b[0m",
                core_doctor::CheckLevel::Warn => "\x1b[33m⚠\x1b[0m",
                core_doctor::CheckLevel::Error => "\x1b[31m✘\x1b[0m",
            };
            println!("  {mark} {}", c.message);
        }
    }
    if r.ok() {
        0
    } else {
        2
    }
}

fn check_remote_json(
    addr: &str,
    token_env: Option<&str>,
) -> Result<(String, remote::HealthResponse), (String, String)> {
    // 仅显式传入 `--remote` 时检查远端，忽略 `codebaby.json` 的默认 remote 配置
    let target = match remote::client::resolve_target(None, Some(addr), false, token_env) {
        Ok(Some(t)) => t,
        Ok(None) => unreachable!("显式传入 addr 时必定解析出 RemoteTarget"),
        Err(e) => return Err((addr.to_string(), format!("{e:#}"))),
    };
    let display = target.addr.display.clone();
    match remote::client::check_health(&target) {
        Ok(health) => Ok((display, health)),
        Err(e) => Err((display, format!("{e:#}"))),
    }
}

fn run_remote(addr: &str, token_env: Option<&str>, json: bool) -> u8 {
    match check_remote_json(addr, token_env) {
        Ok((display, health)) => {
            if json {
                let payload = RemoteDoctorOk {
                    remote: display,
                    health,
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).unwrap_or_default()
                );
            } else {
                println!("\x1b[1mcodebaby doctor --remote\x1b[0m \x1b[2m{display}\x1b[0m");
                println!(
                    "  \x1b[32m✔\x1b[0m 远端可用  version={}  protocol={}  platform={}/{}  jobs={}/{}",
                    health.version,
                    health.protocol,
                    health.os,
                    health.arch,
                    health.active_jobs,
                    health.max_jobs
                );
                let caps = &health.capabilities;
                let list = [
                    ("http", caps.http),
                    ("grpc", caps.grpc),
                    ("ws", caps.ws),
                    ("exec", caps.exec),
                    ("web", caps.web),
                    ("android", caps.android),
                    ("desktop", caps.desktop),
                    ("vnc", caps.vnc),
                ];
                let enabled: Vec<&str> =
                    list.iter().filter_map(|(k, on)| on.then_some(*k)).collect();
                let disabled: Vec<&str> = list
                    .iter()
                    .filter_map(|(k, on)| (!on).then_some(*k))
                    .collect();
                println!("  \x1b[32m✔\x1b[0m 支持协议: {}", enabled.join(", "));
                if !disabled.is_empty() {
                    println!("  \x1b[33m⚠\x1b[0m 未检测到工具链: {}", disabled.join(", "));
                }
            }
            0
        }
        Err((display, msg)) => {
            if json {
                let payload = RemoteDoctorErr {
                    ok: false,
                    remote: display,
                    error: msg,
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).unwrap_or_default()
                );
            } else {
                eprintln!("\x1b[31m✘ 远端检查失败（{display}）: {msg}\x1b[0m");
            }
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codebaby_core::remote::server::{serve, ServeConfig, ServeInfo};
    use codebaby_core::runner::CancelToken;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn remote_doctor_reports_health_and_redacts_token_on_error() {
        let srv_token = "srv-tok-secret-012345";
        let wrong_token = "wrong-tok-secret-99999";
        let cancel = CancelToken::new();
        let cancel_bg = cancel.clone();
        let (tx, rx) = mpsc::channel::<ServeInfo>();
        let join = std::thread::spawn(move || {
            serve(
                ServeConfig {
                    listen: "127.0.0.1:0".into(),
                    token: Some(srv_token.into()),
                    no_auth: false,
                    ..Default::default()
                },
                move |info| {
                    let _ = tx.send(info.clone());
                },
                Some(cancel_bg),
            )
        });
        let info = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("serve ready");

        let ok_var = "CODEBABY_TEST_DOC_OK_TOK";
        let bad_var = "CODEBABY_TEST_DOC_BAD_TOK";
        std::env::set_var(ok_var, srv_token);
        std::env::set_var(bad_var, wrong_token);

        let ok = check_remote_json(&info.listen_addr, Some(ok_var)).expect("valid token");
        assert_eq!(ok.0, info.listen_addr);
        assert!(ok.1.ok);
        assert_eq!(ok.1.protocol, remote::PROTOCOL_VERSION);

        let err = check_remote_json(&info.listen_addr, Some(bad_var)).unwrap_err();
        assert!(!err.1.contains(srv_token), "leaked server token: {}", err.1);
        assert!(
            !err.1.contains(wrong_token),
            "leaked client token: {}",
            err.1
        );

        std::env::remove_var(ok_var);
        std::env::remove_var(bad_var);
        cancel.cancel();
        let _ = join.join();
    }
}
