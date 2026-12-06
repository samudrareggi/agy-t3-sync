use crate::config::{load_config, load_state, save_state, RotateState};
use crate::log::{sanitize_error_line, write_sync_log};
use crate::paths::{find_antigravity_tools_bin, AppPaths};
use crate::quota::{
    load_accounts, refresh_account_quota, refresh_all_quotas, select_candidate_excluding,
};
use crate::rotation_activity::ensure_idle;
use crate::t3_state::now_epoch_secs;
use crate::token::{collect_excluded_profile_accounts, invoke_sync};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn run_switch_with_timeout(
    bin: &std::path::Path,
    target_email: &str,
    timeout: Duration,
) -> Result<(i32, String), String> {
    let mut cmd = Command::new(bin);
    cmd.args(["switch", target_email, "--target", "agy"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_handle = thread::spawn(move || -> String {
        let mut buf = String::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_string(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || -> String {
        let mut buf = String::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_string(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err("command timed out after 30s".to_string());
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => break Err(e.to_string()),
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();

    match status {
        Ok(exit) => Ok((exit.code().unwrap_or(-1), format!("{stderr}\n{stdout}"))),
        Err(msg) => Err(msg),
    }
}

pub struct SwitchRequest<'a> {
    pub target_email: &'a str,
    pub reason: &'a str,
    pub from_label: &'a str,
    pub from_pct: &'a str,
    pub to_pct: &'a str,
}

fn perform_switch(
    paths: &AppPaths,
    req: &SwitchRequest<'_>,
    quiet: bool,
    state: &mut RotateState,
) -> bool {
    let Some(bin) = find_antigravity_tools_bin(paths) else {
        state.last_rotate_attempt_at = now_epoch_secs();
        let _ = save_state(paths, state);
        write_sync_log(
            paths,
            "[rotate] antigravity-tools binary not found in PATH or standard directories",
            quiet,
        );
        return false;
    };

    match run_switch_with_timeout(&bin, req.target_email, Duration::from_secs(30)) {
        Ok((0, _)) => {
            let now = now_epoch_secs();
            state.last_rotate_at = now;
            state.last_rotate_attempt_at = now;
            state.last_rotate_from = req.from_label.to_string();
            state.last_rotate_to = req.target_email.to_string();
            state.last_rotate_reason = req.reason.to_string();
            let _ = save_state(paths, state);

            write_sync_log(
                paths,
                &format!(
                    "[rotate] {} ({}) -> {} ({}) [{}]",
                    req.from_label, req.from_pct, req.target_email, req.to_pct, req.reason
                ),
                quiet,
            );
            invoke_sync(paths, quiet);
            true
        }
        Ok((rc, output)) => {
            state.last_rotate_attempt_at = now_epoch_secs();
            let _ = save_state(paths, state);
            let err_detail = sanitize_error_line(&output);
            write_sync_log(
                paths,
                &format!(
                    "[rotate] switch to {} failed (rc={rc}): {err_detail}",
                    req.target_email
                ),
                quiet,
            );
            false
        }
        Err(msg) => {
            state.last_rotate_attempt_at = now_epoch_secs();
            let _ = save_state(paths, state);
            write_sync_log(
                paths,
                &format!(
                    "[rotate] switch to {} failed: {}",
                    req.target_email,
                    sanitize_error_line(&msg)
                ),
                quiet,
            );
            false
        }
    }
}

pub fn maybe_auto_rotate(paths: &AppPaths, quiet: bool, force_mode: Option<&str>) -> bool {
    rotate_with(
        paths,
        quiet,
        force_mode,
        refresh_all_quotas,
        || ensure_idle(paths),
        |request, state| perform_switch(paths, request, quiet, state),
    )
}

fn rotate_with(
    paths: &AppPaths,
    quiet: bool,
    force_mode: Option<&str>,
    refresh_all: impl FnOnce(&AppPaths, &str) -> bool,
    check_idle: impl FnOnce() -> Result<(), &'static str>,
    switch: impl FnOnce(&SwitchRequest<'_>, &mut RotateState) -> bool,
) -> bool {
    let cfg = load_config(paths);
    let mut state = load_state(paths);
    let now = now_epoch_secs();

    let groups = &cfg.monitored_groups;
    let threshold = cfg.quota_threshold;
    let server_url = &cfg.server_url;

    let (mut accounts, mut current, mut source_email) = if force_mode.is_none() {
        if !cfg.auto_rotate {
            return false;
        }
        let last_attempt = state.last_rotate_at.max(state.last_rotate_attempt_at);
        if last_attempt > 0.0 && (now - last_attempt) < cfg.cooldown_seconds as f64 {
            return false;
        }

        let (mut accs, mut cur, mut src_email) = load_accounts(paths, groups);
        if let Some(ref cur_acc) = cur {
            if (now - state.last_refresh_at) >= cfg.refresh_interval_seconds as f64
                && refresh_account_quota(paths, server_url, &cur_acc.id)
            {
                state.last_refresh_at = now_epoch_secs();
                let _ = save_state(paths, &state);
                (accs, cur, src_email) = load_accounts(paths, groups);
            }
        }
        (accs, cur, src_email)
    } else {
        load_accounts(paths, groups)
    };

    let reason: Option<&str> = match force_mode {
        Some("best") => Some("manual-best"),
        Some("next") => Some("manual-next"),
        _ => {
            let mode = cfg.rotate_mode.as_str();
            let mut trig = None;
            if matches!(mode, "quota" | "hybrid") {
                let depleted = current
                    .as_ref()
                    .is_none_or(|c| !c.eligible || c.monitored_pct.is_some_and(|p| p <= threshold));
                if depleted {
                    trig = Some("quota");
                }
            }
            if trig.is_none() && matches!(mode, "schedule" | "hybrid") && cfg.schedule_minutes > 0 {
                if state.last_rotate_at <= 0.0 {
                    state.last_rotate_at = now;
                    let _ = save_state(paths, &state);
                } else if (now - state.last_rotate_at) >= (cfg.schedule_minutes * 60) as f64 {
                    trig = Some("schedule");
                }
            }
            trig
        }
    };

    let Some(reason_str) = reason else {
        return false;
    };

    if refresh_all(paths, server_url) {
        state.last_refresh_at = now_epoch_secs();
        let _ = save_state(paths, &state);
        (accounts, current, source_email) = load_accounts(paths, groups);
    }

    if reason_str == "quota" && force_mode.is_none() {
        if let Some(ref c) = current {
            if c.eligible && c.monitored_pct.is_some_and(|p| p > threshold) {
                return false;
            }
        }
    }

    let from_label = current
        .as_ref()
        .map(|c| c.email.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| (!source_email.is_empty()).then_some(source_email.as_str()))
        .unwrap_or("(none)")
        .to_string();
    let from_pct = current
        .as_ref()
        .and_then(|c| c.monitored_pct)
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "n/a".to_string());

    let reserved_map: HashMap<String, Vec<String>> = if cfg.avoid_excluded_profile_accounts {
        match collect_excluded_profile_accounts(paths, &cfg) {
            Some(map) => map,
            None => {
                let verb = if force_mode.is_none() {
                    "deferred"
                } else {
                    "aborted"
                };
                write_sync_log(
                    paths,
                    &format!("[rotate] {verb}: T3 settings.json is unreadable or invalid"),
                    quiet,
                );
                return false;
            }
        }
    } else {
        HashMap::new()
    };

    let reserved_emails: HashSet<String> = reserved_map.keys().cloned().collect();
    if !reserved_map.is_empty() {
        for acc in &accounts {
            if acc.eligible && current.as_ref().is_none_or(|c| acc.id != c.id) {
                let norm_email = acc.email.trim().to_ascii_lowercase();
                if let Some(profiles) = reserved_map.get(&norm_email) {
                    write_sync_log(
                        paths,
                        &format!(
                            "[rotate] skipped candidate {} (reserved by excluded profile {})",
                            acc.email,
                            profiles.join(", ")
                        ),
                        quiet,
                    );
                }
            }
        }
    }

    let Some(cand) = select_candidate_excluding(
        &accounts,
        current.as_ref(),
        threshold,
        reason_str,
        &reserved_emails,
    ) else {
        state.last_rotate_attempt_at = now_epoch_secs();
        let _ = save_state(paths, &state);
        write_sync_log(
            paths,
            &format!(
                "[rotate] no better eligible candidate available (current={from_label} {from_pct})"
            ),
            quiet,
        );
        return false;
    };

    let to_pct = cand
        .monitored_pct
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "n/a".to_string());
    let target_email = cand.email.clone();

    let req = SwitchRequest {
        target_email: &target_email,
        reason: reason_str,
        from_label: &from_label,
        from_pct: &from_pct,
        to_pct: &to_pct,
    };
    if force_mode.is_none() {
        if let Err(reason) = check_idle() {
            write_sync_log(paths, &format!("[rotate] deferred: {reason}"), quiet);
            return false;
        }
    }
    switch(&req, &mut state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{save_config, Config};
    use std::fs;

    #[test]
    fn deferred_rotation_rechecks_quota_and_candidate_and_preserves_manual_switch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let paths = AppPaths::from_roots(
            root.into(),
            root.join("t3"),
            root.join("sync"),
            root.join("accounts"),
        );
        save_config(
            &paths,
            &Config {
                quota_threshold: 19,
                ..Config::default()
            },
        )
        .unwrap();
        fs::create_dir_all(&paths.accounts_dir).unwrap();
        let write_accounts = |current, first, second| {
            let account = |id, pct| {
                serde_json::json!({
                    "id": id, "email": format!("{id}@example.com"),
                    "token": {"refresh_token": "fixture"},
                    "quota": {"models": [{"name": "gemini", "percentage": pct}]}
                })
            };
            fs::write(&paths.accounts_index_path, serde_json::json!({
                "current_agy_account_id": "current",
                "accounts": [account("current", current), account("first", first), account("second", second)]
            }).to_string()).unwrap();
        };
        write_accounts(19, 80, 60);
        for blocked in [Err("busy"), Err("unknown")] {
            assert!(!rotate_with(
                &paths,
                true,
                None,
                |_, _| false,
                || blocked,
                |_, _| { panic!("deferred rotation reached the account write") }
            ));
            assert_eq!(load_state(&paths).last_rotate_attempt_at, 0.0);
        }

        write_accounts(20, 80, 90);
        assert!(!rotate_with(
            &paths,
            true,
            None,
            |_, _| false,
            || Ok(()),
            |_, _| { panic!("recovered quota reached the account write") }
        ));
        write_accounts(19, 80, 90);
        assert!(rotate_with(
            &paths,
            true,
            None,
            |_, _| false,
            || Ok(()),
            |req, _| {
                assert_eq!(req.target_email, "second@example.com");
                true
            }
        ));
        assert!(rotate_with(
            &paths,
            true,
            Some("best"),
            |_, _| false,
            || { panic!("manual rotation must bypass the guard") },
            |req, _| {
                assert_eq!(req.target_email, "second@example.com");
                true
            }
        ));
    }

    #[test]
    fn rotation_avoids_accounts_pinned_to_excluded_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let paths = AppPaths::from_roots(
            root.into(),
            root.join("t3"),
            root.join("sync"),
            root.join("accounts"),
        );

        let primary_hash = crate::token::sha256_hex("antigravity");
        let secondary_hash = crate::token::sha256_hex("antigravity_secondary");
        fs::create_dir_all(paths.t3_settings_path.parent().unwrap()).unwrap();
        fs::write(
            &paths.t3_settings_path,
            serde_json::json!({
                "providerInstances": {
                    "antigravity": { "driver": "antigravity", "enabled": true },
                    "antigravity_secondary": { "driver": "antigravity", "displayName": "AltProfile", "enabled": true }
                }
            })
            .to_string(),
        )
        .unwrap();

        let primary_acp = paths
            .profiles_root
            .join(&primary_hash)
            .join("antigravity-acp");
        fs::create_dir_all(&primary_acp).unwrap();
        fs::write(
            primary_acp.join("settings.json"),
            r#"{"auth":{"type":"oauth-personal"}}"#,
        )
        .unwrap();

        let secondary_acp = paths
            .profiles_root
            .join(&secondary_hash)
            .join("antigravity-acp");
        fs::create_dir_all(&secondary_acp).unwrap();
        fs::write(
            secondary_acp.join("settings.json"),
            r#"{"auth":{"type":"oauth-personal"}}"#,
        )
        .unwrap();
        fs::write(
            secondary_acp.join("antigravity-oauth-token"),
            r#"{"token":{"refresh_token":"rt-sec"},"id_token_email":"pinned@example.com"}"#,
        )
        .unwrap();

        fs::create_dir_all(&paths.accounts_dir).unwrap();
        let mk_acc = |id: &str, email: &str, pct: i32| {
            serde_json::json!({
                "id": id,
                "email": email,
                "token": {"refresh_token": "fixture"},
                "quota": {"models": [{"name": "gemini", "percentage": pct}]}
            })
        };

        // Case 1: Only healthy candidate is pinned on excluded profile -> must skip rotation
        fs::write(
            &paths.accounts_index_path,
            serde_json::json!({
                "current_agy_account_id": "cur",
                "accounts": [
                    mk_acc("cur", "cur@example.com", 5),
                    mk_acc("pinned", "pinned@example.com", 95)
                ]
            })
            .to_string(),
        )
        .unwrap();

        save_config(
            &paths,
            &Config {
                quota_threshold: 10,
                exclude_profiles: vec!["antigravity_secondary".into()],
                avoid_excluded_profile_accounts: true,
                ..Config::default()
            },
        )
        .unwrap();

        assert!(!rotate_with(
            &paths,
            true,
            None,
            |_, _| false,
            || Ok(()),
            |_, _| panic!("must not rotate onto an account pinned to an excluded profile")
        ));

        // Reset cooldown for next sub-case
        save_state(&paths, &RotateState::default()).unwrap();

        // Case 2: Add an unreserved third account (70%) -> skips pinned (95%) and picks free (70%)
        fs::write(
            &paths.accounts_index_path,
            serde_json::json!({
                "current_agy_account_id": "cur",
                "accounts": [
                    mk_acc("cur", "cur@example.com", 5),
                    mk_acc("pinned", "pinned@example.com", 95),
                    mk_acc("free", "free@example.com", 70)
                ]
            })
            .to_string(),
        )
        .unwrap();

        assert!(rotate_with(
            &paths,
            true,
            None,
            |_, _| false,
            || Ok(()),
            |req, _| {
                assert_eq!(req.target_email, "free@example.com");
                true
            }
        ));

        // Case 3: When avoid_excluded_profile_accounts is disabled, pinned account (95%) is eligible
        save_state(&paths, &RotateState::default()).unwrap();
        save_config(
            &paths,
            &Config {
                quota_threshold: 10,
                exclude_profiles: vec!["antigravity_secondary".into()],
                avoid_excluded_profile_accounts: false,
                ..Config::default()
            },
        )
        .unwrap();
        assert!(rotate_with(
            &paths,
            true,
            None,
            |_, _| false,
            || Ok(()),
            |req, _| {
                assert_eq!(req.target_email, "pinned@example.com");
                true
            }
        ));
    }
}
