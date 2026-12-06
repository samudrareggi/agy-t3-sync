use crate::config::{load_config, load_state, save_state, Config};
use crate::log::{ensure_private_dir, set_private_file_perms, write_private_bytes_atomic, write_sync_log};
use crate::paths::AppPaths;
use crate::t3_state::{now_epoch_secs, ManagedProfileScope};
use chrono::Local;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Clone, Debug)]
pub struct TokenInfo {
    pub email: String,
    pub refresh: String,
    pub raw: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct T3Profile {
    pub name: String,
    pub dir_hash: String,
    pub instance_id: Option<String>,
    pub display_name: Option<String>,
    pub acp_dir: PathBuf,
    pub token: PathBuf,
}

impl T3Profile {
    pub fn label(&self) -> String {
        match (self.display_name.as_deref(), self.instance_id.as_deref()) {
            (Some(dn), Some(id)) if dn.eq_ignore_ascii_case(id) => {
                format!("{dn} ({})", self.name)
            }
            (Some(dn), Some(id)) => format!("{dn} [{id}] ({})", self.name),
            (Some(dn), None) => format!("{dn} ({})", self.name),
            (None, Some(id)) => format!("{id} ({})", self.name),
            (None, None) => self.name.clone(),
        }
    }

    pub fn matches_selector(&self, selector: &str) -> bool {
        selector_matches_meta(
            selector,
            &self.dir_hash,
            self.instance_id.as_deref(),
            self.display_name.as_deref(),
            &HashSet::new(),
        )
    }

    fn is_managed(&self, cfg: &Config, ambiguous_prefixes: &HashSet<String>) -> bool {
        profile_meta_is_managed(
            cfg,
            &self.dir_hash,
            self.instance_id.as_deref(),
            self.display_name.as_deref(),
            ambiguous_prefixes,
        )
    }
}

#[derive(Clone, Debug)]
pub struct DiscoveredProfiles {
    pub managed: Vec<T3Profile>,
    pub excluded: Vec<T3Profile>,
    pub managed_dir_hashes: HashSet<String>,
    pub managed_instance_ids: HashSet<String>,
    pub has_provider_registry: bool,
    pub ambiguous_selectors: Vec<String>,
}

impl DiscoveredProfiles {
    pub fn activity_scope(&self, cfg: &Config) -> Option<ManagedProfileScope> {
        (cfg.has_profile_filters() || self.has_provider_registry).then(|| ManagedProfileScope {
            profile_dirs: self.managed_dir_hashes.clone(),
            instance_ids: self.managed_instance_ids.clone(),
        })
    }

    pub fn selector_is_ambiguous(&self, selector: &str) -> bool {
        let sel = selector.trim();
        self.ambiguous_selectors
            .iter()
            .any(|a| a.eq_ignore_ascii_case(sel))
    }

    pub fn selector_matches_profile(&self, profile: &T3Profile, selector: &str) -> bool {
        if self.selector_is_ambiguous(selector) {
            let sel = selector.trim();
            return profile
                .instance_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(sel))
                || profile
                    .display_name
                    .as_deref()
                    .is_some_and(|dn| dn.eq_ignore_ascii_case(sel))
                || profile.dir_hash.eq_ignore_ascii_case(sel);
        }
        profile.matches_selector(selector)
    }
}

#[derive(Clone, Debug)]
struct ProviderInstanceMeta {
    instance_id: String,
    display_name: Option<String>,
    enabled: bool,
}

enum ProviderRegistry {
    Missing,
    Loaded(HashMap<String, ProviderInstanceMeta>),
    Unreadable,
}

pub fn sha256_hex(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

fn is_hex_prefix_selector(sel: &str) -> bool {
    let s = sel.trim();
    s.len() >= 6 && s.len() < 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn selector_evaluable_without_registry(selector: &str) -> bool {
    let sel = selector.trim();
    sel.eq_ignore_ascii_case("antigravity")
        || (sel.len() >= 6 && sel.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn selector_matches_meta(
    selector: &str,
    dir_hash: &str,
    instance_id: Option<&str>,
    display_name: Option<&str>,
    ambiguous_prefixes: &HashSet<String>,
) -> bool {
    let sel = selector.trim();
    if sel.is_empty() {
        return false;
    }
    if instance_id.is_some_and(|id| id.eq_ignore_ascii_case(sel)) {
        return true;
    }
    if display_name.is_some_and(|dn| dn.eq_ignore_ascii_case(sel)) {
        return true;
    }
    let dir_lower = dir_hash.to_ascii_lowercase();
    let sel_lower = sel.to_ascii_lowercase();
    if dir_lower == sel_lower {
        return true;
    }
    if is_hex_prefix_selector(&sel_lower) {
        if ambiguous_prefixes.contains(&sel_lower) {
            return false;
        }
        return dir_lower.starts_with(&sel_lower);
    }
    false
}

fn profile_meta_is_managed(
    cfg: &Config,
    dir_hash: &str,
    instance_id: Option<&str>,
    display_name: Option<&str>,
    ambiguous_prefixes: &HashSet<String>,
) -> bool {
    if cfg.exclude_profiles.iter().any(|sel| {
        selector_matches_meta(sel, dir_hash, instance_id, display_name, ambiguous_prefixes)
    }) {
        return false;
    }
    if !cfg.sync_profiles.is_empty() {
        return cfg.sync_profiles.iter().any(|sel| {
            selector_matches_meta(sel, dir_hash, instance_id, display_name, ambiguous_prefixes)
        });
    }
    true
}

fn read_provider_registry(paths: &AppPaths) -> ProviderRegistry {
    match paths.t3_settings_path.try_exists() {
        Ok(false) => return ProviderRegistry::Missing,
        Err(_) => return ProviderRegistry::Unreadable,
        Ok(true) => {}
    }

    let Ok(raw) = fs::read_to_string(&paths.t3_settings_path) else {
        return ProviderRegistry::Unreadable;
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&raw) else {
        return ProviderRegistry::Unreadable;
    };

    let Some(instances_val) = root.get("providerInstances") else {
        return ProviderRegistry::Missing;
    };
    if instances_val.is_null() || instances_val.as_array().is_some_and(|arr| arr.is_empty()) {
        return ProviderRegistry::Missing;
    }
    let Some(instances) = instances_val.as_object() else {
        return ProviderRegistry::Unreadable;
    };

    let mut map = HashMap::new();
    for (instance_id, val) in instances {
        let Some(obj) = val.as_object() else {
            continue;
        };
        let hash = sha256_hex(instance_id);
        let driver = obj.get("driver").and_then(|v| v.as_str());
        let is_antigravity = driver.is_some_and(|d| d.eq_ignore_ascii_case("antigravity"))
            || (driver.is_none() && instance_id.eq_ignore_ascii_case("antigravity"))
            || paths.profiles_root.join(&hash).is_dir();
        if !is_antigravity {
            continue;
        }
        let enabled = obj.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
        let display_name = obj
            .get("displayName")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        map.insert(
            hash,
            ProviderInstanceMeta {
                instance_id: instance_id.clone(),
                display_name,
                enabled,
            },
        );
    }

    // Preserve the built-in default "antigravity" instance when T3 settings.json
    // has not customized it explicitly.
    map.entry(sha256_hex("antigravity"))
        .or_insert_with(|| ProviderInstanceMeta {
            instance_id: "antigravity".to_string(),
            display_name: None,
            enabled: true,
        });

    ProviderRegistry::Loaded(map)
}

pub fn read_token_info(path: &Path) -> Option<TokenInfo> {
    if !path.is_file() {
        return None;
    }
    let raw = fs::read(path).ok()?;
    let text = std::str::from_utf8(&raw).ok()?;
    let data: Value = serde_json::from_str(text).ok()?;
    let obj = data.as_object()?;
    let refresh = obj
        .get("token")
        .and_then(|v| v.as_object())
        .and_then(|t| t.get("refresh_token"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let email = obj
        .get("id_token_email")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Some(TokenInfo {
        email,
        refresh,
        raw,
    })
}

pub fn compute_source_fp(src: &TokenInfo) -> String {
    let mut hasher = Sha256::new();
    hasher.update(src.email.as_bytes());
    hasher.update(b"\0");
    hasher.update(src.refresh.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

pub fn sync_source_generation(paths: &AppPaths, src: &TokenInfo) -> f64 {
    let fp = compute_source_fp(src);
    let mut state = load_state(paths);
    if state.active_source_fp != fp {
        let since = if state.active_source_fp.is_empty() {
            if state.last_rotate_at > 0.0 {
                state.last_rotate_at
            } else {
                fs::metadata(&paths.source_token)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64())
                    .unwrap_or_else(now_epoch_secs)
            }
        } else {
            now_epoch_secs()
        };
        state.active_source_fp = fp;
        state.active_source_since = since;
        let _ = save_state(paths, &state);
    }
    state.active_source_since
}

pub fn discover_t3_profiles(paths: &AppPaths, cfg: &Config) -> Option<DiscoveredProfiles> {
    let registry = read_provider_registry(paths);
    let (registry_map, has_provider_registry) = match registry {
        ProviderRegistry::Unreadable => return None,
        ProviderRegistry::Missing => {
            if cfg.has_profile_filters()
                && cfg
                    .sync_profiles
                    .iter()
                    .chain(cfg.exclude_profiles.iter())
                    .any(|sel| !selector_evaluable_without_registry(sel))
            {
                return None;
            }
            (None, false)
        }
        ProviderRegistry::Loaded(map) => (Some(map), true),
    };

    let mut dirs: Vec<PathBuf> = Vec::new();
    if paths.profiles_root.is_dir() {
        let Ok(entries) = fs::read_dir(&paths.profiles_root) else {
            return None;
        };
        dirs = entries
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
    }

    let mut candidate_dir_hashes: HashSet<String> = dirs
        .iter()
        .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
        .map(|n| n.to_ascii_lowercase())
        .collect();
    if let Some(ref map) = registry_map {
        for (hash, meta) in map {
            if meta.enabled {
                candidate_dir_hashes.insert(hash.to_ascii_lowercase());
            }
        }
    }

    let mut ambiguous_prefixes = HashSet::new();
    let mut ambiguous_selectors: Vec<String> = Vec::new();
    for sel in cfg.sync_profiles.iter().chain(cfg.exclude_profiles.iter()) {
        let trimmed = sel.trim();
        let sel_lower = trimmed.to_ascii_lowercase();
        if is_hex_prefix_selector(&sel_lower) {
            let matches = candidate_dir_hashes
                .iter()
                .filter(|h| h.starts_with(&sel_lower))
                .count();
            if matches >= 2 {
                ambiguous_prefixes.insert(sel_lower);
                if !ambiguous_selectors
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(trimmed))
                {
                    ambiguous_selectors.push(trimmed.to_string());
                }
            }
        }
    }

    let default_hash = sha256_hex("antigravity");
    let mut managed = Vec::new();
    let mut excluded = Vec::new();
    let mut non_oauth_hashes = HashSet::new();

    for entry in dirs {
        let acp_dir = entry.join("antigravity-acp");
        let settings_path = acp_dir.join("settings.json");
        if !settings_path.is_file() {
            continue;
        }
        let auth_type: Option<String> = fs::read_to_string(&settings_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| {
                v.get("auth")?
                    .as_object()?
                    .get("type")?
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            });

        let dir_name = entry
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("profile");
        let dir_hash_lower = dir_name.to_ascii_lowercase();

        if let Some(ref t) = auth_type {
            if t != "oauth-personal" {
                non_oauth_hashes.insert(dir_hash_lower);
                continue;
            }
        }

        let (instance_id, display_name) = match &registry_map {
            Some(map) => match map.get(&dir_hash_lower) {
                Some(meta) if meta.enabled => {
                    (Some(meta.instance_id.clone()), meta.display_name.clone())
                }
                // Disabled or orphaned directory not registered in providerInstances.
                _ => continue,
            },
            None => {
                let id = dir_hash_lower
                    .eq_ignore_ascii_case(&default_hash)
                    .then(|| "antigravity".to_string());
                (id, None)
            }
        };

        let short_name: String = dir_name.chars().take(12).collect();
        let profile = T3Profile {
            name: short_name,
            dir_hash: dir_hash_lower,
            instance_id,
            display_name,
            token: acp_dir.join("antigravity-oauth-token"),
            acp_dir,
        };

        if profile.is_managed(cfg, &ambiguous_prefixes) {
            managed.push(profile);
        } else {
            excluded.push(profile);
        }
    }

    let mut managed_dir_hashes = HashSet::new();
    let mut managed_instance_ids = HashSet::new();
    for profile in &managed {
        managed_dir_hashes.insert(profile.dir_hash.clone());
        if let Some(ref id) = profile.instance_id {
            managed_instance_ids.insert(id.clone());
        }
    }

    // Include enabled, managed Antigravity instances from settings.json even before
    // their local profile folder exists so activity deferral covers newly queued runs.
    if let Some(map) = registry_map {
        for (hash, meta) in map {
            if !meta.enabled || non_oauth_hashes.contains(&hash) {
                continue;
            }
            if profile_meta_is_managed(
                cfg,
                &hash,
                Some(meta.instance_id.as_str()),
                meta.display_name.as_deref(),
                &ambiguous_prefixes,
            ) {
                managed_dir_hashes.insert(hash);
                managed_instance_ids.insert(meta.instance_id);
            }
        }
    }

    Some(DiscoveredProfiles {
        managed,
        excluded,
        managed_dir_hashes,
        managed_instance_ids,
        has_provider_registry,
        ambiguous_selectors,
    })
}

pub fn collect_excluded_profile_accounts(
    paths: &AppPaths,
    cfg: &Config,
) -> Option<HashMap<String, Vec<String>>> {
    let discovered = discover_t3_profiles(paths, cfg)?;
    let mut reserved: HashMap<String, Vec<String>> = HashMap::new();
    for profile in discovered.excluded {
        let Some(info) = read_token_info(&profile.token) else {
            continue;
        };
        let email = info.email.trim().to_ascii_lowercase();
        if !email.is_empty() && email.contains('@') {
            reserved.entry(email).or_default().push(profile.label());
        }
    }
    Some(reserved)
}

fn prune_old_backups(backup_dir: &Path, prefix: &str, max_keep: usize) {
    let Ok(entries) = fs::read_dir(backup_dir) else {
        return;
    };
    let mut matching: Vec<(String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let p = e.path();
            if !p.is_file() {
                return None;
            }
            let name = p.file_name()?.to_str()?.to_string();
            if name.starts_with(prefix) {
                Some((name, p))
            } else {
                None
            }
        })
        .collect();

    matching.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in matching.into_iter().skip(max_keep) {
        let _ = fs::remove_file(path);
    }
}

pub fn invoke_sync(paths: &AppPaths, quiet: bool) -> bool {
    let Some(src) = read_token_info(&paths.source_token) else {
        return false;
    };
    if src.refresh.is_empty() {
        return false;
    }

    sync_source_generation(paths, &src);
    let cfg = load_config(paths);
    let Some(discovered) = discover_t3_profiles(paths, &cfg) else {
        write_sync_log(
            paths,
            "[sync] skipped: T3 settings.json is unreadable or invalid",
            quiet,
        );
        return false;
    };
    let max_backups = cfg.max_backups;

    let mut changed = false;
    for profile in discovered.managed {
        let dst = read_token_info(&profile.token);
        if let Some(ref d) = dst {
            if d.refresh == src.refresh && d.email == src.email {
                continue;
            }
        }

        if ensure_private_dir(&paths.backup_dir).is_err() {
            continue;
        }
        let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();

        if profile.token.is_file() {
            if let Ok(existing) = fs::read(&profile.token) {
                let backup_name = format!("{}-antigravity-oauth-token.{stamp}", profile.name);
                let backup_path = paths.backup_dir.join(backup_name);
                let _ = write_private_bytes_atomic(&backup_path, &existing);
                prune_old_backups(
                    &paths.backup_dir,
                    &format!("{}-antigravity-oauth-token.", profile.name),
                    max_backups,
                );
            }
        }

        let legacy_path = profile.acp_dir.join("acp_token.json");
        if legacy_path.is_file() {
            let legacy_backup = paths
                .backup_dir
                .join(format!("{}-acp_token.json.{stamp}", profile.name));
            let moved = if fs::rename(&legacy_path, &legacy_backup).is_ok() {
                let _ = set_private_file_perms(&legacy_backup);
                true
            } else if let Ok(bytes) = fs::read(&legacy_path) {
                if write_private_bytes_atomic(&legacy_backup, &bytes).is_ok() {
                    let _ = fs::remove_file(&legacy_path);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if moved {
                write_sync_log(
                    paths,
                    &format!(
                        "[{}] moved legacy acp_token.json to backups",
                        profile.label()
                    ),
                    quiet,
                );
            }
        }

        if write_private_bytes_atomic(&profile.token, &src.raw).is_ok() {
            let from_email = dst
                .as_ref()
                .map(|d| d.email.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("(none)");
            let to_email = if src.email.is_empty() {
                "(unknown)"
            } else {
                src.email.as_str()
            };
            write_sync_log(
                paths,
                &format!("[{}] {from_email} -> {to_email}", profile.label()),
                quiet,
            );
            changed = true;
        }
    }

    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_updates_oauth_personal_skips_api_key_and_prunes_backups() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let t3_home = home.join(".t3");
        let base_dir = home.join(".config").join("agy-t3-sync");
        let tools_dir = home.join(".antigravity_tools");
        let paths = AppPaths::from_roots(home.clone(), t3_home.clone(), base_dir, tools_dir);

        // Source token
        fs::create_dir_all(paths.source_token.parent().unwrap()).unwrap();
        let src_json = r#"{"token":{"access_token":"a","refresh_token":"rt-new","token_type":"Bearer"},"auth_method":"consumer","id_token_email":"new@example.com"}"#;
        fs::write(&paths.source_token, src_json).unwrap();

        // oauth-personal profile with old token and legacy acp_token.json
        let p1 = paths.profiles_root.join("aaaa1111bbbb2222").join("antigravity-acp");
        fs::create_dir_all(&p1).unwrap();
        fs::write(p1.join("settings.json"), r#"{"auth":{"type":"oauth-personal"}}"#).unwrap();
        fs::write(
            p1.join("antigravity-oauth-token"),
            r#"{"token":{"refresh_token":"rt-old"},"id_token_email":"old@example.com"}"#,
        )
        .unwrap();
        fs::write(p1.join("acp_token.json"), r#"{"legacy":true}"#).unwrap();

        // Seed 4 pre-existing backups to test pruning down to max_backups=3
        ensure_private_dir(&paths.backup_dir).unwrap();
        for idx in 1..=4 {
            fs::write(
                paths
                    .backup_dir
                    .join(format!("aaaa1111bbbb-antigravity-oauth-token.2025010{idx}-000000")),
                b"{}",
            )
            .unwrap();
        }

        // gemini-api-key profile must be skipped
        let p2 = paths.profiles_root.join("cccc3333dddd4444").join("antigravity-acp");
        fs::create_dir_all(&p2).unwrap();
        fs::write(p2.join("settings.json"), r#"{"auth":{"type":"gemini-api-key"}}"#).unwrap();

        assert!(invoke_sync(&paths, true));
        assert_eq!(fs::read_to_string(p1.join("antigravity-oauth-token")).unwrap(), src_json);
        assert!(!p1.join("acp_token.json").exists());
        assert!(!p2.join("antigravity-oauth-token").exists());

        let token_backups: Vec<_> = fs::read_dir(&paths.backup_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("aaaa1111bbbb-antigravity-oauth-token.")
            })
            .collect();
        assert_eq!(token_backups.len(), 3);

        // Second sync with unchanged source is a no-op
        assert!(!invoke_sync(&paths, true));
    }

    #[test]
    fn settings_registry_resolves_metadata_skips_orphaned_and_disabled_and_scopes_sync() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let paths = AppPaths::from_roots(
            home.clone(),
            home.join(".t3"),
            home.join(".config").join("agy-t3-sync"),
            home.join(".antigravity_tools"),
        );

        let primary_hash = sha256_hex("antigravity");
        let secondary_hash = sha256_hex("antigravity_secondary");
        let disabled_hash = sha256_hex("antigravity_disabled");
        let orphan_hash = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        fs::create_dir_all(paths.t3_settings_path.parent().unwrap()).unwrap();
        fs::write(
            &paths.t3_settings_path,
            serde_json::json!({
                "providerInstances": {
                    "antigravity": { "driver": "antigravity", "enabled": true },
                    "antigravity_secondary": { "driver": "antigravity", "displayName": "Secondary.Profile", "enabled": true },
                    "antigravity_disabled": { "driver": "antigravity", "displayName": "Disabled", "enabled": false },
                    "codex": { "driver": "codex", "enabled": true }
                }
            })
            .to_string(),
        )
        .unwrap();

        let mk_profile = |hash: &str, token_json: Option<&str>| {
            let acp = paths.profiles_root.join(hash).join("antigravity-acp");
            fs::create_dir_all(&acp).unwrap();
            fs::write(
                acp.join("settings.json"),
                r#"{"auth":{"type":"oauth-personal"}}"#,
            )
            .unwrap();
            if let Some(tok) = token_json {
                fs::write(acp.join("antigravity-oauth-token"), tok).unwrap();
            }
            acp
        };

        let p_primary = mk_profile(&primary_hash, None);
        let pinned_tok =
            r#"{"token":{"refresh_token":"rt-pinned"},"id_token_email":"  Pinned@Example.COM "}"#;
        let p_secondary = mk_profile(&secondary_hash, Some(pinned_tok));
        let p_disabled = mk_profile(&disabled_hash, None);
        let p_orphan = mk_profile(orphan_hash, None);

        // Source token
        fs::create_dir_all(paths.source_token.parent().unwrap()).unwrap();
        let src_json = r#"{"token":{"access_token":"a","refresh_token":"rt-main"},"id_token_email":"main@example.com"}"#;
        fs::write(&paths.source_token, src_json).unwrap();

        // Configure exclude_profiles by displayName (case-insensitive) and verify exclude wins over sync_profiles
        let cfg = Config {
            sync_profiles: vec!["antigravity".into(), "antigravity_secondary".into()],
            exclude_profiles: vec!["secondary.profile".into()],
            ..Config::default()
        };
        crate::config::save_config(&paths, &cfg).unwrap();

        let discovered = discover_t3_profiles(&paths, &cfg).unwrap();
        assert!(discovered.has_provider_registry);
        assert_eq!(discovered.managed.len(), 1);
        assert_eq!(discovered.excluded.len(), 1);
        assert_eq!(
            discovered.managed[0].instance_id.as_deref(),
            Some("antigravity")
        );
        assert_eq!(
            discovered.excluded[0].instance_id.as_deref(),
            Some("antigravity_secondary")
        );
        assert_eq!(
            discovered.excluded[0].display_name.as_deref(),
            Some("Secondary.Profile")
        );

        // Selector matching checks: instance_id, display_name, full hash, >=6 hex prefix, reject <6 prefix
        let sec = &discovered.excluded[0];
        assert!(sec.matches_selector("ANTIGRAVITY_SECONDARY"));
        assert!(sec.matches_selector(" secondary.profile "));
        assert!(sec.matches_selector(&secondary_hash));
        assert!(sec.matches_selector(&secondary_hash[..6]));
        assert!(!sec.matches_selector(&secondary_hash[..5]));

        // Excluded profile account collection normalizes email
        let reserved = collect_excluded_profile_accounts(&paths, &cfg).unwrap();
        assert!(reserved.contains_key("pinned@example.com"));

        // invoke_sync updates ONLY managed primary; excluded, disabled, and orphaned remain untouched
        assert!(invoke_sync(&paths, true));
        assert_eq!(
            fs::read_to_string(p_primary.join("antigravity-oauth-token")).unwrap(),
            src_json
        );
        assert_eq!(
            fs::read_to_string(p_secondary.join("antigravity-oauth-token")).unwrap(),
            pinned_tok
        );
        assert!(!p_disabled.join("antigravity-oauth-token").exists());
        assert!(!p_orphan.join("antigravity-oauth-token").exists());

        // Malformed settings.json fails closed: discover returns None and sync refuses to write
        fs::write(&paths.t3_settings_path, "{ invalid json").unwrap();
        assert!(discover_t3_profiles(&paths, &cfg).is_none());
        let src_json_2 = r#"{"token":{"access_token":"b","refresh_token":"rt-main-2"},"id_token_email":"main2@example.com"}"#;
        fs::write(&paths.source_token, src_json_2).unwrap();
        assert!(!invoke_sync(&paths, true));
        assert_eq!(
            fs::read_to_string(p_primary.join("antigravity-oauth-token")).unwrap(),
            src_json
        );
    }

    #[test]
    fn registry_guards_handle_empty_array_builtin_default_and_missing_registry_selectors() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let paths = AppPaths::from_roots(
            home.clone(),
            home.join(".t3"),
            home.join(".config").join("agy-t3-sync"),
            home.join(".antigravity_tools"),
        );

        let primary_hash = sha256_hex("antigravity");
        let secondary_hash = sha256_hex("antigravity_secondary");

        let mk_profile = |hash: &str| {
            let acp = paths.profiles_root.join(hash).join("antigravity-acp");
            fs::create_dir_all(&acp).unwrap();
            fs::write(
                acp.join("settings.json"),
                r#"{"auth":{"type":"oauth-personal"}}"#,
            )
            .unwrap();
            acp
        };
        mk_profile(&primary_hash);
        mk_profile(&secondary_hash);

        fs::create_dir_all(paths.t3_settings_path.parent().unwrap()).unwrap();

        // 1. Empty array "providerInstances": [] is treated as Missing (not Unreadable)
        fs::write(&paths.t3_settings_path, r#"{"providerInstances":[]}"#).unwrap();
        let discovered = discover_t3_profiles(&paths, &Config::default()).unwrap();
        assert!(!discovered.has_provider_registry);
        assert_eq!(discovered.managed.len(), 2);
        let default_prof = discovered
            .managed
            .iter()
            .find(|p| p.dir_hash == primary_hash)
            .unwrap();
        assert_eq!(default_prof.instance_id.as_deref(), Some("antigravity"));

        // Non-empty array is still Unreadable -> fail closed
        fs::write(&paths.t3_settings_path, r#"{"providerInstances":["bad"]}"#).unwrap();
        assert!(discover_t3_profiles(&paths, &Config::default()).is_none());

        // 2. Loaded registry omitting built-in "antigravity" preserves it rather than dropping as orphan
        fs::write(
            &paths.t3_settings_path,
            serde_json::json!({
                "providerInstances": {
                    "antigravity_secondary": { "driver": "antigravity", "enabled": true }
                }
            })
            .to_string(),
        )
        .unwrap();
        let discovered = discover_t3_profiles(&paths, &Config::default()).unwrap();
        assert!(discovered.has_provider_registry);
        assert_eq!(discovered.managed.len(), 2);
        assert!(discovered
            .managed
            .iter()
            .any(|p| p.instance_id.as_deref() == Some("antigravity")));

        // Explicit "antigravity": { "enabled": false } still disables it
        fs::write(
            &paths.t3_settings_path,
            serde_json::json!({
                "providerInstances": {
                    "antigravity": { "driver": "antigravity", "enabled": false },
                    "antigravity_secondary": { "driver": "antigravity", "enabled": true }
                }
            })
            .to_string(),
        )
        .unwrap();
        let discovered = discover_t3_profiles(&paths, &Config::default()).unwrap();
        assert_eq!(discovered.managed.len(), 1);
        assert_eq!(
            discovered.managed[0].instance_id.as_deref(),
            Some("antigravity_secondary")
        );

        // 3. Missing registry with custom name selector fails closed (returns None)
        fs::write(&paths.t3_settings_path, "{}").unwrap();
        let custom_cfg = Config {
            exclude_profiles: vec!["antigravity_secondary".into()],
            ..Config::default()
        };
        assert!(discover_t3_profiles(&paths, &custom_cfg).is_none());

        // Missing registry with "antigravity" or >=6-char hex prefix still evaluates safely
        let builtin_cfg = Config {
            sync_profiles: vec!["ANTIGRAVITY".into()],
            ..Config::default()
        };
        let discovered = discover_t3_profiles(&paths, &builtin_cfg).unwrap();
        assert_eq!(discovered.managed.len(), 1);
        assert_eq!(discovered.managed[0].dir_hash, primary_hash);
        assert_eq!(discovered.excluded.len(), 1);

        let hex_cfg = Config {
            exclude_profiles: vec![secondary_hash[..8].to_ascii_uppercase()],
            ..Config::default()
        };
        let discovered = discover_t3_profiles(&paths, &hex_cfg).unwrap();
        assert_eq!(discovered.managed.len(), 1);
        assert_eq!(discovered.managed[0].dir_hash, primary_hash);
        assert_eq!(discovered.excluded.len(), 1);
    }

    #[test]
    fn ambiguous_hex_prefix_matches_zero_profiles_and_reports_warning() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let paths = AppPaths::from_roots(
            home.clone(),
            home.join(".t3"),
            home.join(".config").join("agy-t3-sync"),
            home.join(".antigravity_tools"),
        );

        let hash_a = "aabbcc1111111111222222222233333333334444444444555555555566666666";
        let hash_b = "AABBCC9999999999888888888877777777776666666666555555555544444444";
        for h in [hash_a, hash_b] {
            let acp = paths.profiles_root.join(h).join("antigravity-acp");
            fs::create_dir_all(&acp).unwrap();
            fs::write(
                acp.join("settings.json"),
                r#"{"auth":{"type":"oauth-personal"}}"#,
            )
            .unwrap();
        }

        // Prefix "aabbcc" matches both directories -> ambiguous, matches 0 profiles
        let cfg_ambig = Config {
            sync_profiles: vec!["aabbcc".into()],
            ..Config::default()
        };
        let discovered = discover_t3_profiles(&paths, &cfg_ambig).unwrap();
        assert!(discovered.managed.is_empty());
        assert_eq!(discovered.excluded.len(), 2);
        assert_eq!(discovered.ambiguous_selectors, vec!["aabbcc"]);

        // Longer unique prefix matches case-insensitively
        let cfg_unique = Config {
            sync_profiles: vec!["aabbcc99".into()],
            ..Config::default()
        };
        let discovered = discover_t3_profiles(&paths, &cfg_unique).unwrap();
        assert_eq!(discovered.managed.len(), 1);
        assert_eq!(discovered.managed[0].dir_hash, hash_b.to_ascii_lowercase());
        assert!(discovered.ambiguous_selectors.is_empty());
    }
}
