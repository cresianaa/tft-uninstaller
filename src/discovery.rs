//! Fast, zero-disk-scan discovery for Riot Client, League of Legends, and TFT (Live / PBE).
//!
//! Resolves install paths in O(1) from Riot's authoritative local sources:
//! 1. `%ProgramData%\Riot Games\Metadata\teamfighttactics.{live|pbe}\*.product_settings.yaml`
//! 2. Windows Uninstall Registry (`Riot Game teamfighttactics.{live|pbe}`)
//! 3. `%ProgramData%\Riot Games\RiotClientInstalls.json`
//! 4. Known Riot install root inferred from League of Legends / Riot Client paths.

use crate::registry;
use crate::shield;
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Folder suffix used by non-destructive disable/test mode.
pub const DISABLED_SUFFIX: &str = ".tft_disabled";

/// Supported Teamfight Tactics release channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Patchline {
    Live,
    Pbe,
}

impl Patchline {
    /// Lowercase channel identifier (`"live"` or `"pbe"`).
    pub fn id(self) -> &'static str {
        match self {
            Patchline::Live => "live",
            Patchline::Pbe => "pbe",
        }
    }

    /// Short human-readable label.
    pub fn display_name(self) -> &'static str {
        match self {
            Patchline::Live => "TFT Live",
            Patchline::Pbe => "TFT PBE",
        }
    }

    /// Key in Riot Client `ConfigOverrides.json`.
    pub fn config_override_key(self) -> &'static str {
        match self {
            Patchline::Live => "keystone.products.teamfighttactics.patchlines.live",
            Patchline::Pbe => "keystone.products.teamfighttactics.patchlines.pbe",
        }
    }

    /// Riot metadata folder name (`teamfighttactics.live` / `teamfighttactics.pbe`).
    pub fn metadata_dir_name(self) -> &'static str {
        match self {
            Patchline::Live => "teamfighttactics.live",
            Patchline::Pbe => "teamfighttactics.pbe",
        }
    }

    /// Windows Uninstall registry key name.
    pub fn registry_key_name(self) -> &'static str {
        match self {
            Patchline::Live => "Riot Game teamfighttactics.live",
            Patchline::Pbe => "Riot Game teamfighttactics.pbe",
        }
    }

    /// Standard directory name under `Teamfight Tactics/`.
    pub fn subfolder_name(self) -> &'static str {
        match self {
            Patchline::Live => "Live",
            Patchline::Pbe => "PBE",
        }
    }
}

/// On-disk installation state of a TFT channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallState {
    Installed,
    Disabled,
    NotInstalled,
}

/// Discovery report for a single TFT channel (Live or PBE).
#[derive(Debug, Clone)]
pub struct TftPatchlineInfo {
    pub patchline: Patchline,
    pub state: InstallState,
    /// Actual folder currently on disk (active or `.tft_disabled`).
    pub game_dir: Option<PathBuf>,
    /// Canonical active install directory.
    pub canonical_game_dir: Option<PathBuf>,
    /// Target directory name when disabled via rename.
    pub disabled_game_dir: Option<PathBuf>,
    pub metadata_dir: PathBuf,
    pub disabled_metadata_dir: PathBuf,
    pub metadata_active: bool,
    pub metadata_disabled: bool,
    pub has_registry_key: bool,
    pub shield_active: bool,
    pub size_bytes: u64,
}

impl TftPatchlineInfo {
    /// Returns true if any on-disk folder, metadata, or registry entry exists for this channel.
    pub fn has_any_footprint(&self) -> bool {
        self.state != InstallState::NotInstalled
            || self.metadata_active
            || self.metadata_disabled
            || self.has_registry_key
    }
}

/// Full Riot / League of Legends / TFT environment summary.
#[derive(Debug, Clone)]
pub struct EnvironmentInfo {
    pub riot_client_exe: Option<PathBuf>,
    pub lol_live_dir: Option<PathBuf>,
    pub lol_pbe_dir: Option<PathBuf>,
    pub installs_json: PathBuf,
    pub config_overrides_json: PathBuf,
    pub logs_dir: PathBuf,
    pub backup_dir: PathBuf,
    pub backup_state_json: PathBuf,
    pub live: TftPatchlineInfo,
    pub pbe: TftPatchlineInfo,
}

/// Appends a suffix directly to a path without altering extensions.
pub fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Parses a single-line string value from a Riot `*.product_settings.yaml` file.
pub fn parse_yaml_string_field(content: &str, field_name: &str) -> Option<String> {
    let prefix = format!("{field_name}:");
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            let val = rest.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() && val != "null" {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Reads `product_install_full_path` and `product_install_root` from a product metadata directory.
fn read_product_settings_paths(
    meta_dir: &Path,
    product_patchline: &str,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let yaml_path = meta_dir.join(format!("{product_patchline}.product_settings.yaml"));
    let Ok(content) = fs::read_to_string(yaml_path) else {
        return (None, None);
    };
    let full_path =
        parse_yaml_string_field(&content, "product_install_full_path").map(normalize_path);
    let root_path = parse_yaml_string_field(&content, "product_install_root").map(normalize_path);
    (full_path, root_path)
}

/// Normalizes slashes and strips trailing separators for consistent Windows paths.
pub fn normalize_path<S: AsRef<str>>(raw: S) -> PathBuf {
    let cleaned = raw
        .as_ref()
        .trim()
        .trim_end_matches(['/', '\\'])
        .replace('/', "\\");
    PathBuf::from(cleaned)
}

/// Extracts Riot Client, League of Legends, and TFT paths from `RiotClientInstalls.json`.
fn parse_installs_json(
    installs_json: &Path,
) -> (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>, Vec<PathBuf>) {
    let mut rc_exe = None;
    let mut lol_live = None;
    let mut lol_pbe = None;
    let mut tft_paths = Vec::new();

    let Ok(raw) = fs::read_to_string(installs_json) else {
        return (rc_exe, lol_live, lol_pbe, tft_paths);
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return (rc_exe, lol_live, lol_pbe, tft_paths);
    };

    if let Some(rc) = val
        .get("rc_default")
        .or_else(|| val.get("rc_live"))
        .and_then(|v| v.as_str())
    {
        let p = normalize_path(rc);
        if p.exists() {
            rc_exe = Some(p);
        }
    }

    if let Some(assoc) = val.get("associated_client").and_then(|v| v.as_object()) {
        for key in assoc.keys() {
            let low = key.to_ascii_lowercase();
            let p = normalize_path(key);
            if low.contains("league of legends") {
                if low.contains("pbe") {
                    lol_pbe = Some(p);
                } else {
                    lol_live = Some(p);
                }
            } else if low.contains("teamfight tactics") || low.contains("teamfighttactics") {
                tft_paths.push(p);
            }
        }
    }

    (rc_exe, lol_live, lol_pbe, tft_paths)
}

/// Discovers Riot Client, League of Legends, and TFT Live/PBE paths without scanning the disk.
pub fn discover_environment() -> Result<EnvironmentInfo, String> {
    let local_app_data = env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .map_err(|_| "LOCALAPPDATA environment variable is not set.".to_string())?;
    let program_data = env::var("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"));

    let riot_program_data = program_data.join("Riot Games");
    let installs_json = riot_program_data.join("RiotClientInstalls.json");
    let metadata_root = riot_program_data.join("Metadata");

    let rc_local = local_app_data.join("Riot Games").join("Riot Client");
    let config_overrides_json = rc_local.join("Config").join("ConfigOverrides.json");
    let logs_dir = rc_local.join("Logs").join("Riot Client Logs");

    let backup_dir = local_app_data.join("TFTUninstaller").join("backups");
    let backup_state_json = backup_dir.join("state.json");

    let (mut rc_exe, mut lol_live_dir, mut lol_pbe_dir, installs_tft_paths) =
        parse_installs_json(&installs_json);

    let mut candidate_roots: Vec<PathBuf> = Vec::new();
    let (lol_live_meta, lol_live_root) = read_product_settings_paths(
        &metadata_root.join("league_of_legends.live"),
        "league_of_legends.live",
    );
    if lol_live_dir.is_none() {
        lol_live_dir = lol_live_meta;
    }
    if let Some(r) = lol_live_root {
        push_unique(&mut candidate_roots, r);
    }

    let (lol_pbe_meta, lol_pbe_root) = read_product_settings_paths(
        &metadata_root.join("league_of_legends.pbe"),
        "league_of_legends.pbe",
    );
    if lol_pbe_dir.is_none() {
        lol_pbe_dir = lol_pbe_meta;
    }
    if let Some(r) = lol_pbe_root {
        push_unique(&mut candidate_roots, r);
    }

    if let Some(ref p) = lol_live_dir {
        if let Some(parent) = p.parent() {
            push_unique(&mut candidate_roots, parent.to_path_buf());
        }
    }
    if let Some(ref rc) = rc_exe {
        if let Some(rc_dir) = rc.parent() {
            if let Some(root) = rc_dir.parent() {
                push_unique(&mut candidate_roots, root.to_path_buf());
            }
        }
    }

    if rc_exe.is_none() {
        for root in &candidate_roots {
            let p = root.join("Riot Client").join("RiotClientServices.exe");
            if p.exists() {
                rc_exe = Some(p);
                break;
            }
        }
    }

    let live = discover_patchline(
        Patchline::Live,
        &metadata_root,
        &config_overrides_json,
        &installs_tft_paths,
        &candidate_roots,
    );
    let pbe = discover_patchline(
        Patchline::Pbe,
        &metadata_root,
        &config_overrides_json,
        &installs_tft_paths,
        &candidate_roots,
    );

    Ok(EnvironmentInfo {
        riot_client_exe: rc_exe,
        lol_live_dir,
        lol_pbe_dir,
        installs_json,
        config_overrides_json,
        logs_dir,
        backup_dir,
        backup_state_json,
        live,
        pbe,
    })
}

/// Resolves a single TFT channel from metadata YAML, Registry, `RiotClientInstalls.json`, and known roots.
fn discover_patchline(
    patchline: Patchline,
    metadata_root: &Path,
    config_overrides_json: &Path,
    installs_tft_paths: &[PathBuf],
    candidate_roots: &[PathBuf],
) -> TftPatchlineInfo {
    let meta_dir = metadata_root.join(patchline.metadata_dir_name());
    let disabled_meta_dir = append_suffix(&meta_dir, DISABLED_SUFFIX);
    let metadata_active = meta_dir.exists();
    let metadata_disabled = disabled_meta_dir.exists();

    let mut canonical_path: Option<PathBuf> = None;

    for candidate_meta in [&meta_dir, &disabled_meta_dir] {
        if canonical_path.is_none() && candidate_meta.exists() {
            let (full_p, _) =
                read_product_settings_paths(candidate_meta, patchline.metadata_dir_name());
            if full_p.is_some() {
                canonical_path = full_p;
            }
        }
    }

    let reg_info = registry::query_tft_uninstall_key(patchline);
    let has_registry_key = reg_info.exists;
    if canonical_path.is_none() {
        canonical_path = reg_info.install_location.map(normalize_path);
    }

    if canonical_path.is_none() {
        let sub_low = patchline.subfolder_name().to_ascii_lowercase();
        for p in installs_tft_paths {
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_ascii_lowercase() == sub_low)
            {
                canonical_path = Some(p.clone());
                break;
            }
        }
    }

    if canonical_path.is_none() {
        for root in candidate_roots {
            let active_candidate = root
                .join("Teamfight Tactics")
                .join(patchline.subfolder_name());
            let disabled_parent_candidate = root
                .join(format!("Teamfight Tactics{DISABLED_SUFFIX}"))
                .join(patchline.subfolder_name());
            let disabled_self_candidate = append_suffix(&active_candidate, DISABLED_SUFFIX);

            if active_candidate.exists()
                || disabled_parent_candidate.exists()
                || disabled_self_candidate.exists()
            {
                canonical_path = Some(active_candidate);
                break;
            }
        }
    }

    let mut state = InstallState::NotInstalled;
    let mut actual_game_dir: Option<PathBuf> = None;
    let mut disabled_game_dir: Option<PathBuf> = None;

    if let Some(ref canon) = canonical_path {
        let self_disabled = append_suffix(canon, DISABLED_SUFFIX);
        let parent_disabled = canon.parent().map(|parent| {
            append_suffix(parent, DISABLED_SUFFIX).join(patchline.subfolder_name())
        });

        if canon.exists() {
            state = InstallState::Installed;
            actual_game_dir = Some(canon.clone());
            disabled_game_dir = Some(self_disabled);
        } else if self_disabled.exists() {
            state = InstallState::Disabled;
            actual_game_dir = Some(self_disabled.clone());
            disabled_game_dir = Some(self_disabled);
        } else if let Some(ref pd) = parent_disabled {
            if pd.exists() {
                state = InstallState::Disabled;
                actual_game_dir = Some(pd.clone());
                disabled_game_dir = Some(pd.clone());
            } else {
                disabled_game_dir = Some(self_disabled);
            }
        } else {
            disabled_game_dir = Some(self_disabled);
        }
    }

    let size_bytes = actual_game_dir.as_deref().map(dir_size_bytes).unwrap_or(0);
    let shield_active = shield::is_patchline_blocked(config_overrides_json, patchline);

    TftPatchlineInfo {
        patchline,
        state,
        game_dir: actual_game_dir,
        canonical_game_dir: canonical_path,
        disabled_game_dir,
        metadata_dir: meta_dir,
        disabled_metadata_dir: disabled_meta_dir,
        metadata_active,
        metadata_disabled,
        has_registry_key,
        shield_active,
        size_bytes,
    }
}

/// Computes total file size in bytes inside a single discovered directory.
pub fn dir_size_bytes(root: &Path) -> u64 {
    let mut total: u64 = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    total
}

/// Formats a byte count into a human-readable string (e.g. `11.57 GB`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Appends a path only if not already present (case-insensitive on Windows).
fn push_unique(list: &mut Vec<PathBuf>, candidate: PathBuf) {
    let cand_low = candidate.to_string_lossy().to_ascii_lowercase();
    if !list
        .iter()
        .any(|p| p.to_string_lossy().to_ascii_lowercase() == cand_low)
    {
        list.push(candidate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_product_settings_yaml_paths() {
        let sample = r#"
patching_policy: "manual"
product_install_full_path: "E:/Games/Riot Games/Teamfight Tactics/PBE"
product_install_root: "E:/Games/Riot Games"
should_repair: false
"#;
        assert_eq!(
            parse_yaml_string_field(sample, "product_install_full_path").as_deref(),
            Some("E:/Games/Riot Games/Teamfight Tactics/PBE")
        );
        assert_eq!(
            parse_yaml_string_field(sample, "product_install_root").as_deref(),
            Some("E:/Games/Riot Games")
        );
    }

    #[test]
    fn formats_byte_sizes_cleanly() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(format_bytes(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(format_bytes(12_423_192_576), "11.57 GB");
    }
}
