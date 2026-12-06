use crate::paths::{executable_in_path, AppPaths};
use crate::t3_state::antigravity_busy;
use serde_json::Value;
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub fn ensure_idle(paths: &AppPaths) -> Result<(), &'static str> {
    match t3_busy(paths) {
        Some(true) => return Err("T3 has active Antigravity work"),
        None => return Err("T3 Antigravity activity is unknown"),
        Some(false) => {}
    }
    match local_orca_busy(paths) {
        Some(true) => Err("Orca has active Antigravity work"),
        None => Err("Orca Antigravity activity is unknown"),
        Some(false) => Ok(()),
    }
}

fn t3_busy(paths: &AppPaths) -> Option<bool> {
    if !paths.t3_home.try_exists().ok()? {
        return Some(false);
    }

    // New or queued runs may use a custom instance ID before a provider thread exists.
    let mut profile_dirs = HashSet::new();
    if paths.profiles_root.try_exists().ok()? {
        for entry in paths.profiles_root.read_dir().ok()? {
            let entry = entry.ok()?;
            if entry.metadata().ok()?.is_dir() {
                profile_dirs.insert(entry.file_name().into_string().ok()?);
            }
        }
    }
    antigravity_busy(&paths.t3_state_db, &profile_dirs)
}

fn local_orca_busy(paths: &AppPaths) -> Option<bool> {
    let names = if cfg!(windows) {
        &["orca-ide.exe", "orca.exe"][..]
    } else {
        &["orca-ide", "orca"][..]
    };
    let bin = names
        .iter()
        .map(|name| paths.home_dir.join(".local/bin").join(name))
        .find(|path| path.is_file())
        .or_else(|| {
            executable_in_path(names).filter(|path| {
                // The Linux screen reader also uses the name orca.
                !cfg!(target_os = "linux")
                    || ![Path::new("/usr/bin/orca"), Path::new("/bin/orca")]
                        .contains(&path.as_path())
            })
        });
    let Some(bin) = bin else {
        // A configured installation without a callable CLI is unknown.
        let markers = [
            paths.home_dir.join(".config/orca"),
            paths.home_dir.join(".orca"),
            paths.home_dir.join("Library/Application Support/Orca"),
            paths.home_dir.join("AppData/Roaming/Orca"),
            paths.home_dir.join("AppData/Local/Orca"),
        ];
        for marker in markers {
            if marker.try_exists().ok()? {
                return None;
            }
        }
        return Some(false);
    };
    orca_busy(&read_orca_agents(&bin)?)
}

fn read_orca_agents(bin: &Path) -> Option<Value> {
    const OUTPUT_LIMIT: u64 = 8 * 1024 * 1024;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut cmd = Command::new(bin);
    cmd.args(["agent", "list", "--environment", "local", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout.take(OUTPUT_LIMIT + 1).read_to_end(&mut bytes);
        let _ = send.send(
            result
                .ok()
                .filter(|&count| count as u64 <= OUTPUT_LIMIT)
                .map(|_| bytes),
        );
    });

    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let bytes = receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()??;
    serde_json::from_slice(&bytes).ok()
}

fn orca_busy(response: &Value) -> Option<bool> {
    let result = response.get("result")?;
    if !response.get("ok")?.as_bool()?
        || result.get("truncated")?.as_bool()?
        || result.pointer("/hostScope/hostIds")?.as_array()?.as_slice() != [Value::from("local")]
        || !result
            .pointer("/hostScope/omittedHostIds")?
            .as_array()?
            .is_empty()
    {
        return None;
    }
    for row in result.get("agents")?.as_array()? {
        if row.get("hostId")?.as_str()? != "local" {
            return None;
        }
        if row.get("agent")?.as_str()? == "antigravity" {
            match row.get("state")?.as_str()? {
                "done" => {}
                "working" | "blocked" | "waiting" => return Some(true),
                _ => return None,
            }
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn result(agents: Value, truncated: bool) -> Value {
        json!({"ok": true, "result": {
            "hostScope": {"hostIds": ["local"], "omittedHostIds": []},
            "truncated": truncated,
            "agents": agents
        }})
    }

    #[test]
    fn orca_activity_requires_a_complete_local_inventory() {
        let row = |agent, state| json!({"agent":agent, "hostId":"local", "state":state});
        assert_eq!(
            orca_busy(&result(
                json!([row("codex", "working"), row("antigravity", "done")]),
                false
            )),
            Some(false)
        );
        for state in ["working", "blocked", "waiting"] {
            assert_eq!(
                orca_busy(&result(json!([row("antigravity", state)]), false)),
                Some(true)
            );
        }
        assert_eq!(
            orca_busy(&result(json!([row("antigravity", "new-state")]), false)),
            None
        );
        assert_eq!(orca_busy(&result(json!([]), true)), None);
        assert_eq!(orca_busy(&json!({"ok": false})), None);
        assert_eq!(
            orca_busy(&result(
                json!([{"agent":"antigravity","hostId":"remote","state":"done"}]),
                false
            )),
            None
        );
    }
}
