//! Core uninstall, non-destructive rename disable, restore, and Riot Client verification actions.
//!
//! Safety invariants enforced on every mutating operation:
//! 1. League of Legends directories, metadata, registry keys, and `RiotClientInstalls.json`
//!    entries are never touched (checked by explicit path and key guards).
//! 2. `RiotClientInstalls.json` and TFT Uninstall registry entries are backed up before modification.

use crate::discovery::{
    DISABLED_SUFFIX, EnvironmentInfo, InstallState, Patchline, TftPatchlineInfo, append_suffix,
    format_bytes,
};
use crate::process;
use crate::registry;
use crate::shield;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Step-by-step summary returned by mutating operations.
#[derive(Debug, Default)]
pub struct ActionReport {
    pub steps: Vec<String>,
    pub freed_bytes: u64,
}

/// Result of a headless Riot Client verification run.
#[derive(Debug)]
pub struct VerifyReport {
    pub log_path: PathBuf,
    pub public_override_line: Option<String>,
    pub player_override_line: Option<String>,
    pub lol_verified: bool,
    pub tft_log_lines: Vec<String>,
    pub tft_recreated: bool,
}

/// Rejects any path that is not explicitly a Teamfight Tactics directory or metadata path.
pub fn assert_safe_tft_path(path: &Path) -> Result<(), String> {
    let low = path.to_string_lossy().to_ascii_lowercase();
    let forbidden = [
        "league of legends",
        "league_of_legends",
        "riot client",
        "valorant",
        "vanguard",
        "windows",
        "program files",
    ];
    for bad in forbidden {
        if low.contains(bad) {
            return Err(format!(
                "Safety guard: refused forbidden path: {}",
                path.display()
            ));
        }
    }
    if !low.contains("teamfight tactics") && !low.contains("teamfighttactics") {
        return Err(format!(
            "Safety guard: path is not a TFT path: {}",
            path.display()
        ));
    }
    Ok(())
}

/// Removes only the selected TFT channel entries from `RiotClientInstalls.json`.
///
/// Asserts that all League of Legends entries remain intact after modification.
pub fn strip_tft_from_installs(
    mut doc: Value,
    patchlines: &[Patchline],
) -> Result<(Value, Map<String, Value>), String> {
    let mut removed = Map::new();
    let Some(assoc) = doc
        .get_mut("associated_client")
        .and_then(|v| v.as_object_mut())
    else {
        return Ok((doc, removed));
    };

    let lol_before: Vec<String> = assoc
        .keys()
        .filter(|k| k.to_ascii_lowercase().contains("league of legends"))
        .cloned()
        .collect();

    let match_live = patchlines.contains(&Patchline::Live);
    let match_pbe = patchlines.contains(&Patchline::Pbe);

    let keys_to_remove: Vec<String> = assoc
        .keys()
        .filter(|k| {
            let low = k.to_ascii_lowercase();
            let is_tft = low.contains("teamfight tactics") || low.contains("teamfighttactics");
            if !is_tft {
                return false;
            }
            if low.contains("/pbe") || low.contains("\\pbe") {
                match_pbe
            } else {
                match_live
            }
        })
        .cloned()
        .collect();

    for k in keys_to_remove {
        if let Some(v) = assoc.remove(&k) {
            removed.insert(k, v);
        }
    }

    for lol_k in &lol_before {
        if !assoc.contains_key(lol_k) {
            return Err(format!(
                "Safety guard: League of Legends entry missing after edit: {lol_k}"
            ));
        }
    }

    Ok((doc, removed))
}

/// Re-inserts backed-up TFT entries into `RiotClientInstalls.json`.
pub fn restore_tft_to_installs(mut doc: Value, saved: &Map<String, Value>) -> Value {
    if saved.is_empty() {
        return doc;
    }
    if let Some(assoc) = doc
        .get_mut("associated_client")
        .and_then(|v| v.as_object_mut())
    {
        for (k, v) in saved {
            assoc.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    doc
}

/// Ensures Riot Client is stopped before mutating Riot files; errors if League is running.
fn ensure_riot_closed(auto_kill_riot: bool, report: &mut ActionReport) -> Result<(), String> {
    let running = process::detect_running();
    if !running.league.is_empty() {
        return Err(format!(
            "League of Legends is running ({}). Close it first.",
            running.league.join(", ")
        ));
    }
    if !running.riot_client.is_empty() {
        if auto_kill_riot {
            process::stop_riot_client_safely()?;
            report.steps.push("Stopped Riot Client.".to_string());
        } else {
            return Err("Riot Client is running. Close it or pass `--kill-riot`.".to_string());
        }
    }
    Ok(())
}

/// Backs up `RiotClientInstalls.json`, removes selected TFT entries, and saves state for restore.
fn clean_installs_json_with_backup(
    env: &EnvironmentInfo,
    patchlines: &[Patchline],
    report: &mut ActionReport,
) -> Result<(), String> {
    if !env.installs_json.exists() {
        return Ok(());
    }
    fs::create_dir_all(&env.backup_dir)
        .map_err(|e| format!("Failed to create backup directory: {e}"))?;

    let raw = fs::read_to_string(&env.installs_json)
        .map_err(|e| format!("Failed to read RiotClientInstalls.json: {e}"))?;
    let doc: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Failed to parse RiotClientInstalls.json: {e}"))?;

    let (cleaned, removed) = strip_tft_from_installs(doc, patchlines)?;
    if removed.is_empty() {
        return Ok(());
    }

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let bak_path = env
        .backup_dir
        .join(format!("RiotClientInstalls.{ts}.bak.json"));
    fs::write(&bak_path, &raw)
        .map_err(|e| format!("Failed to write RiotClientInstalls backup: {e}"))?;

    let out = serde_json::to_string_pretty(&cleaned)
        .map_err(|e| format!("Failed to serialize RiotClientInstalls.json: {e}"))?;
    fs::write(&env.installs_json, format!("{out}\n"))
        .map_err(|e| format!("Failed to write RiotClientInstalls.json: {e}"))?;

    let mut saved = load_saved_installs_entries(&env.backup_state_json);
    for (k, v) in removed {
        saved.insert(k, v);
    }
    let state = json!({ "removed_installs_entries": saved });
    fs::write(
        &env.backup_state_json,
        serde_json::to_string_pretty(&state).unwrap(),
    )
    .map_err(|e| format!("Failed to write backup state: {e}"))?;

    report
        .steps
        .push("Cleaned TFT entry from RiotClientInstalls.json.".to_string());
    Ok(())
}

/// Loads previously saved `RiotClientInstalls.json` TFT entries (including legacy local backups).
fn load_saved_installs_entries(primary_state_path: &Path) -> Map<String, Value> {
    let legacy_path = std::env::current_dir()
        .ok()
        .map(|d| d.join("backups").join("state.json"));

    let mut merged = Map::new();
    for path in [legacy_path.as_deref(), Some(primary_state_path)]
        .into_iter()
        .flatten()
    {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(m) = val
                    .get("removed_installs_entries")
                    .and_then(|v| v.as_object())
                {
                    for (k, v) in m {
                        merged.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }
    merged
}

/// Permanently removes the selected TFT channel(s) and enables the `ConfigOverrides.json` block.
pub fn uninstall_patchlines(
    env: &EnvironmentInfo,
    patchlines: &[Patchline],
    auto_kill_riot: bool,
) -> Result<ActionReport, String> {
    if patchlines.is_empty() {
        return Err("Select at least one channel (Live or PBE).".to_string());
    }

    let mut report = ActionReport::default();
    ensure_riot_closed(auto_kill_riot, &mut report)?;

    shield::enable_shield(&env.config_overrides_json, patchlines)?;
    report.steps.push(format!(
        "Blocked {} in ConfigOverrides.json.",
        patchlines
            .iter()
            .map(|p| p.id())
            .collect::<Vec<_>>()
            .join(", ")
    ));

    for &pl in patchlines {
        let info = patchline_info(env, pl);

        if let Some(ref game_dir) = info.game_dir {
            if game_dir.exists() {
                assert_safe_tft_path(game_dir)?;
                let sz = info.size_bytes;
                fs::remove_dir_all(game_dir).map_err(|e| {
                    format!(
                        "Failed to remove {} ({}): {e}",
                        pl.display_name(),
                        game_dir.display()
                    )
                })?;
                report.freed_bytes = report.freed_bytes.saturating_add(sz);
                report.steps.push(format!(
                    "Deleted {} ({}).",
                    game_dir.display(),
                    format_bytes(sz)
                ));

                if let Some(parent) = game_dir.parent() {
                    remove_dir_if_empty_tft_parent(parent, &mut report);
                }
            }
        }

        for meta in [&info.metadata_dir, &info.disabled_metadata_dir] {
            if meta.exists() {
                assert_safe_tft_path(meta)?;
                fs::remove_dir_all(meta)
                    .map_err(|e| format!("Failed to remove metadata ({}): {e}", meta.display()))?;
                report
                    .steps
                    .push(format!("Deleted metadata: {}", meta.display()));
            }
        }

        if registry::backup_and_delete_tft_key(pl, &env.backup_dir)? {
            report.steps.push(format!(
                "Removed uninstall registry key: {}",
                pl.registry_key_name()
            ));
        }
    }

    clean_installs_json_with_backup(env, patchlines, &mut report)?;
    Ok(report)
}

/// Non-destructively disables selected TFT channel(s) by renaming folders to `*.tft_disabled`
/// and enabling the `ConfigOverrides.json` block.
pub fn test_disable_patchlines(
    env: &EnvironmentInfo,
    patchlines: &[Patchline],
    auto_kill_riot: bool,
) -> Result<ActionReport, String> {
    if patchlines.is_empty() {
        return Err("Select at least one channel.".to_string());
    }

    let mut report = ActionReport::default();
    ensure_riot_closed(auto_kill_riot, &mut report)?;

    shield::enable_shield(&env.config_overrides_json, patchlines)?;
    report
        .steps
        .push("Enabled ConfigOverrides.json block.".to_string());

    for &pl in patchlines {
        let info = patchline_info(env, pl);

        if info.state == InstallState::Installed {
            if let (Some(src), Some(dst)) = (&info.canonical_game_dir, &info.disabled_game_dir) {
                assert_safe_tft_path(src)?;
                assert_safe_tft_path(dst)?;
                rename_dir_safe(src, dst, &mut report)?;
            }
        }
        if info.metadata_dir.exists() && !info.disabled_metadata_dir.exists() {
            assert_safe_tft_path(&info.metadata_dir)?;
            rename_dir_safe(&info.metadata_dir, &info.disabled_metadata_dir, &mut report)?;
        }
    }

    clean_installs_json_with_backup(env, patchlines, &mut report)?;
    Ok(report)
}

/// Restores renamed `.tft_disabled` folders, `RiotClientInstalls.json` entries, and removes
/// the TFT block from `ConfigOverrides.json`.
pub fn restore_all(env: &EnvironmentInfo, auto_kill_riot: bool) -> Result<ActionReport, String> {
    let mut report = ActionReport::default();
    ensure_riot_closed(auto_kill_riot, &mut report)?;

    // 1. Handle legacy parent-level rename (`Teamfight Tactics.tft_disabled` -> `Teamfight Tactics`)
    for info in [&env.live, &env.pbe] {
        if let Some(ref canon) = info.canonical_game_dir {
            if let Some(parent) = canon.parent() {
                let disabled_parent = append_suffix(parent, DISABLED_SUFFIX);
                if disabled_parent.exists() && !parent.exists() {
                    assert_safe_tft_path(&disabled_parent)?;
                    rename_dir_safe(&disabled_parent, parent, &mut report)?;
                }
            }
        }
    }

    // 2. Restore per-channel `.tft_disabled` folders and metadata directories
    for info in [&env.live, &env.pbe] {
        if let Some(ref canon) = info.canonical_game_dir {
            let self_disabled = append_suffix(canon, DISABLED_SUFFIX);
            if self_disabled.exists() && !canon.exists() {
                assert_safe_tft_path(&self_disabled)?;
                rename_dir_safe(&self_disabled, canon, &mut report)?;
            }
        }
        if info.disabled_metadata_dir.exists() && !info.metadata_dir.exists() {
            assert_safe_tft_path(&info.disabled_metadata_dir)?;
            rename_dir_safe(&info.disabled_metadata_dir, &info.metadata_dir, &mut report)?;
        }
    }

    // 3. Restore backed-up TFT entries in RiotClientInstalls.json
    let saved = load_saved_installs_entries(&env.backup_state_json);
    if !saved.is_empty() && env.installs_json.exists() {
        let raw = fs::read_to_string(&env.installs_json)
            .map_err(|e| format!("Failed to read RiotClientInstalls.json: {e}"))?;
        let doc: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("Failed to parse RiotClientInstalls.json: {e}"))?;
        let restored = restore_tft_to_installs(doc, &saved);
        let out = serde_json::to_string_pretty(&restored).unwrap();
        fs::write(&env.installs_json, format!("{out}\n"))
            .map_err(|e| format!("Failed to write RiotClientInstalls.json: {e}"))?;
        report
            .steps
            .push("Restored TFT entry in RiotClientInstalls.json.".to_string());
    }

    // 4. Remove TFT overrides from ConfigOverrides.json
    if shield::disable_shield(&env.config_overrides_json, &[Patchline::Live, Patchline::Pbe])? {
        report
            .steps
            .push("Removed TFT block from ConfigOverrides.json.".to_string());
    }

    if report.steps.is_empty() {
        report.steps.push("Nothing to restore.".to_string());
    }

    Ok(report)
}

/// Runs Riot Client briefly in `--headless` mode and inspects its fresh log to verify overrides and LoL health.
pub fn verify_live(env: &EnvironmentInfo) -> Result<VerifyReport, String> {
    let running = process::detect_running();
    if running.any_running() {
        return Err("Close Riot Client and League of Legends before running verify.".to_string());
    }

    let Some(ref rc_exe) = env.riot_client_exe else {
        return Err("RiotClientServices.exe path not found.".to_string());
    };
    if !rc_exe.exists() {
        return Err(format!("RiotClientServices.exe not found: {}", rc_exe.display()));
    }

    let before_logs: Vec<PathBuf> = fs::read_dir(&env.logs_dir)
        .map_err(|e| format!("Failed to read Riot Client logs directory: {e}"))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();

    let mut child = Command::new(rc_exe)
        .arg("--headless")
        .spawn()
        .map_err(|e| format!("Failed to start Riot Client: {e}"))?;

    let start = Instant::now();
    let mut newest_log: Option<PathBuf> = None;
    while start.elapsed() < Duration::from_secs(15) {
        if let Ok(entries) = fs::read_dir(&env.logs_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|s| s.to_str()) == Some("log")
                    && !before_logs.contains(&p)
                {
                    newest_log = Some(p);
                }
            }
        }
        if let Some(ref log_p) = newest_log {
            if let Ok(txt) = fs::read_to_string(log_p) {
                if txt.contains("Verification completed successfully for install at")
                    && start.elapsed() > Duration::from_secs(7)
                {
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(450));
    }

    let _ = child.kill();
    let _ = process::stop_riot_client_safely();

    let Some(log_path) = newest_log else {
        return Err("No new Riot Client log file was produced.".to_string());
    };

    let content =
        fs::read_to_string(&log_path).map_err(|e| format!("Failed to read log file: {e}"))?;

    let public_override_line = content
        .lines()
        .find(|l| l.contains("Loaded ") && l.contains("public override"))
        .map(|s| s.trim().to_string());
    let player_override_line = content
        .lines()
        .find(|l| l.contains("Loaded ") && l.contains("player override"))
        .map(|s| s.trim().to_string());
    let lol_verified = content.contains("Verification completed successfully for install at")
        && content.contains("League of Legends");

    let tft_log_lines: Vec<String> = content
        .lines()
        .filter(|l| {
            let low = l.to_ascii_lowercase();
            low.contains("teamfighttactics")
                && !low.contains("configoverride")
                && !low.contains("rccontent")
                && !low.contains("localization")
                && !low.contains("social")
                && !low.contains("presence")
        })
        .map(|s| s.trim().to_string())
        .collect();

    let tft_recreated = [&env.live, &env.pbe].iter().any(|info| {
        info.state != InstallState::Installed
            && info
                .canonical_game_dir
                .as_ref()
                .is_some_and(|p| p.exists())
    });

    Ok(VerifyReport {
        log_path,
        public_override_line,
        player_override_line,
        lol_verified,
        tft_log_lines,
        tft_recreated,
    })
}

/// Returns the channel info matching `patchline`.
fn patchline_info(env: &EnvironmentInfo, patchline: Patchline) -> &TftPatchlineInfo {
    match patchline {
        Patchline::Live => &env.live,
        Patchline::Pbe => &env.pbe,
    }
}

/// Safely renames a directory and logs the action.
fn rename_dir_safe(src: &Path, dst: &Path, report: &mut ActionReport) -> Result<(), String> {
    if dst.exists() {
        return Err(format!("Target already exists: {}", dst.display()));
    }
    fs::rename(src, dst).map_err(|e| {
        format!(
            "Rename failed ({} -> {}): {e}",
            src.display(),
            dst.display()
        )
    })?;
    report
        .steps
        .push(format!("Renamed {} -> {}", src.display(), dst.display()));
    Ok(())
}

/// Deletes the parent `Teamfight Tactics` (or `.tft_disabled`) folder only if it is completely empty.
fn remove_dir_if_empty_tft_parent(parent: &Path, report: &mut ActionReport) {
    let Some(name) = parent.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let low = name.to_ascii_lowercase();
    if low != "teamfight tactics" && low != format!("teamfight tactics{DISABLED_SUFFIX}") {
        return;
    }
    let is_empty = fs::read_dir(parent)
        .ok()
        .map(|mut it| it.next().is_none())
        .unwrap_or(false);
    if is_empty && fs::remove_dir(parent).is_ok() {
        report
            .steps
            .push(format!("Removed empty directory: {}", parent.display()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safety_lock_blocks_lol_and_system_paths() {
        assert!(assert_safe_tft_path(Path::new(r"D:\Riot Games\League of Legends")).is_err());
        assert!(assert_safe_tft_path(Path::new(r"D:\Riot Games\Riot Client")).is_err());
        assert!(assert_safe_tft_path(Path::new(r"C:\Windows\System32")).is_err());
        assert!(assert_safe_tft_path(Path::new(r"D:\Riot Games\Teamfight Tactics\Live")).is_ok());
        assert!(
            assert_safe_tft_path(Path::new(
                r"C:\ProgramData\Riot Games\Metadata\teamfighttactics.pbe"
            ))
            .is_ok()
        );
    }

    #[test]
    fn strip_installs_selectively_removes_only_chosen_patchline() {
        let installs = json!({
            "associated_client": {
                "D:/Riot Games/League of Legends/": "rc.exe",
                "D:/Riot Games/League of Legends (PBE)/": "rc.exe",
                "D:/Riot Games/Teamfight Tactics/Live/": "rc.exe",
                "D:/Riot Games/Teamfight Tactics/PBE/": "rc.exe"
            }
        });
        let (cleaned, removed) = strip_tft_from_installs(installs, &[Patchline::Pbe]).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(cleaned["associated_client"].get("D:/Riot Games/Teamfight Tactics/Live/").is_some());
        assert!(cleaned["associated_client"].get("D:/Riot Games/Teamfight Tactics/PBE/").is_none());
        assert!(cleaned["associated_client"].get("D:/Riot Games/League of Legends/").is_some());
    }
}
