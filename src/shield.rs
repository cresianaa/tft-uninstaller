//! Native Riot Client `ConfigOverrides.json` blocker (no proxy, no CLI flags).
//!
//! `RiotGamesApi.dll` automatically loads
//! `%LOCALAPPDATA%\Riot Games\Riot Client\Config\ConfigOverrides.json` on startup.
//! Overriding only the selected `keystone.products.teamfighttactics.patchlines.{live|pbe}` keys
//! to `{}` prevents TFT patching and breaks bidirectional product dependency linking while leaving
//! League of Legends configuration 100% live from Riot servers.

use crate::discovery::Patchline;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::Path;

/// Inserts empty `{}` overrides for the selected TFT channels in both `public` and `player`.
pub fn merge_block_keys(mut doc: Value, patchlines: &[Patchline]) -> Value {
    if !doc.is_object() {
        doc = json!({});
    }
    let root = doc.as_object_mut().unwrap();
    for section in ["public", "player"] {
        let entry = root
            .entry(section.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        let map = entry.as_object_mut().unwrap();
        for &pl in patchlines {
            map.insert(pl.config_override_key().to_string(), json!({}));
        }
    }
    doc
}

/// Removes the selected TFT override keys while preserving all unrelated user keys.
///
/// The second return value indicates whether the document is now completely empty.
pub fn remove_block_keys(mut doc: Value, patchlines: &[Patchline]) -> (Value, bool) {
    let Some(root) = doc.as_object_mut() else {
        return (doc, true);
    };
    for section in ["public", "player"] {
        if let Some(map) = root.get_mut(section).and_then(|v| v.as_object_mut()) {
            for &pl in patchlines {
                map.remove(pl.config_override_key());
            }
            if map.is_empty() {
                root.remove(section);
            }
        }
    }
    let is_empty = root.is_empty();
    (doc, is_empty)
}

/// Returns true if the given channel is blocked in both `public` and `player` sections.
pub fn is_patchline_blocked(config_overrides_path: &Path, patchline: Patchline) -> bool {
    let Ok(raw) = fs::read_to_string(config_overrides_path) else {
        return false;
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let key = patchline.config_override_key();
    ["public", "player"].iter().all(|section| {
        doc.get(*section)
            .and_then(|v| v.as_object())
            .is_some_and(|map| map.contains_key(key))
    })
}

/// Writes or merges TFT block keys into `ConfigOverrides.json`.
pub fn enable_shield(config_overrides_path: &Path, patchlines: &[Patchline]) -> Result<(), String> {
    let current = if config_overrides_path.exists() {
        let raw = fs::read_to_string(config_overrides_path)
            .map_err(|e| format!("Failed to read ConfigOverrides.json: {e}"))?;
        serde_json::from_str::<Value>(&raw)
            .map_err(|e| format!("Invalid JSON in ConfigOverrides.json: {e}"))?
    } else {
        json!({})
    };

    let updated = merge_block_keys(current, patchlines);
    if let Some(parent) = config_overrides_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create Riot Client Config directory: {e}"))?;
    }

    let pretty = serde_json::to_string_pretty(&updated)
        .map_err(|e| format!("Failed to serialize ConfigOverrides.json: {e}"))?;
    fs::write(config_overrides_path, format!("{pretty}\n"))
        .map_err(|e| format!("Failed to write ConfigOverrides.json: {e}"))?;
    Ok(())
}

/// Removes TFT block keys from `ConfigOverrides.json`; deletes the file if no keys remain.
pub fn disable_shield(
    config_overrides_path: &Path,
    patchlines: &[Patchline],
) -> Result<bool, String> {
    if !config_overrides_path.exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(config_overrides_path)
        .map_err(|e| format!("Failed to read ConfigOverrides.json: {e}"))?;
    let doc = serde_json::from_str::<Value>(&raw)
        .map_err(|e| format!("Failed to parse ConfigOverrides.json: {e}"))?;

    let (cleaned, is_empty) = remove_block_keys(doc, patchlines);
    if is_empty {
        fs::remove_file(config_overrides_path)
            .map_err(|e| format!("Failed to remove empty ConfigOverrides.json: {e}"))?;
    } else {
        let pretty = serde_json::to_string_pretty(&cleaned)
            .map_err(|e| format!("Failed to serialize ConfigOverrides.json: {e}"))?;
        fs::write(config_overrides_path, format!("{pretty}\n"))
            .map_err(|e| format!("Failed to update ConfigOverrides.json: {e}"))?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selective_live_and_pbe_shield_merge_and_remove() {
        let initial = json!({
            "public": { "custom.flag": true }
        });
        let blocked_live = merge_block_keys(initial, &[Patchline::Live]);
        assert!(blocked_live["public"].get(Patchline::Live.config_override_key()).is_some());
        assert!(blocked_live["public"].get(Patchline::Pbe.config_override_key()).is_none());
        assert_eq!(blocked_live["public"]["custom.flag"], json!(true));

        let blocked_both = merge_block_keys(blocked_live, &[Patchline::Pbe]);
        let (only_live_left, empty) = remove_block_keys(blocked_both, &[Patchline::Pbe]);
        assert!(!empty);
        assert!(only_live_left["public"].get(Patchline::Live.config_override_key()).is_some());
        assert!(only_live_left["public"].get(Patchline::Pbe.config_override_key()).is_none());

        let (cleaned, empty2) = remove_block_keys(only_live_left, &[Patchline::Live]);
        assert!(!empty2);
        assert_eq!(cleaned["public"]["custom.flag"], json!(true));
    }

    #[test]
    fn empty_flag_true_when_only_tft_keys_removed() {
        let doc = merge_block_keys(json!({}), &[Patchline::Live, Patchline::Pbe]);
        let (_, empty) = remove_block_keys(doc, &[Patchline::Live, Patchline::Pbe]);
        assert!(empty);
    }
}
