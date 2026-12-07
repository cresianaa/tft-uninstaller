# TFT Uninstaller

Remove and block the standalone **Teamfight Tactics** client (Live and/or PBE) on Windows without uninstalling or touching **League of Legends**.

- Does not patch or modify Riot Client, League of Legends, or Vanguard binaries
- No proxy or background process required
- Detects TFT Live and PBE automatically and prevents re-downloads
- Fully reversible (`Restore / Unblock` lets you reinstall TFT anytime)

![TFT Uninstaller TUI](public/tui.png)

## Usage

Run `tft-uninstaller.exe` to open the interactive UI and choose Live, PBE, or both.

## Build

```powershell
cargo build --release
```

Output: `target/release/tft-uninstaller.exe`

---

## How It Works

### `ConfigOverrides.json` Block
`RiotGamesApi.dll` automatically loads `%LOCALAPPDATA%\Riot Games\Riot Client\Config\ConfigOverrides.json` on startup without any proxy or launch flags.

TFT Uninstaller writes only the selected TFT patchline keys as empty objects in both `public` and `player` scopes:

```json
{
  "public": {
    "keystone.products.teamfighttactics.patchlines.live": {},
    "keystone.products.teamfighttactics.patchlines.pbe": {}
  },
  "player": {
    "keystone.products.teamfighttactics.patchlines.live": {},
    "keystone.products.teamfighttactics.patchlines.pbe": {}
  }
}
```

- **League of Legends stays live:** `keystone.products.league_of_legends.patchlines.*` is never overridden, so LoL updates normally from Riot's servers.
- **No forced re-download:** `ProductStatusManager` in `RiotClientFoundation.dll` requires a bidirectional `product_dependency` (`LoL <-> TFT`) before syncing dependency patches. Overriding TFT to `{}` breaks that link even if Riot re-enables `product_dependency` on LoL.

### What Gets Modified
When removing a selected channel (`live` and/or `pbe`), the tool:
1. Closes Riot Client (refuses to run if League of Legends is open)
2. Writes the selected keys to `ConfigOverrides.json` (preserving unrelated keys)
3. Deletes `Teamfight Tactics\{Live|PBE}` and `%ProgramData%\Riot Games\Metadata\teamfighttactics.{live|pbe}`
4. Exports a `.reg` backup and removes `Riot Game teamfighttactics.{live|pbe}` from Windows Uninstall Registry
5. Backs up `%ProgramData%\Riot Games\RiotClientInstalls.json` and removes only the matching TFT entry

Backups are stored in `%LOCALAPPDATA%\TFTUninstaller\backups\`.
