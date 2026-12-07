//! Zero-dependency, minimal Windows Terminal UI (TUI).
//!
//! Renders a centered, single-buffer ANSI frame directly via Win32 `kernel32.dll` console APIs:
//! - Sub-millisecond key navigation (zero subprocess spawns during render, zero flicker).
//! - Exact ANSI-aware column alignment and automatic resize handling.
//! - Minimal, restrained visual hierarchy with no decorative bloat.

use crate::actions;
use crate::discovery::{
    EnvironmentInfo, InstallState, Patchline, TftPatchlineInfo, discover_environment, format_bytes,
};
use crate::process::{self, RunningProcesses};
use std::ffi::c_void;
use std::io::{self, Write};

// --- Win32 Console FFI (kernel32.dll) ---

const STD_INPUT_HANDLE: i32 = -10;
const STD_OUTPUT_HANDLE: i32 = -11;
const CP_UTF8: u32 = 65001;
const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
const ENABLE_LINE_INPUT: u32 = 0x0002;
const ENABLE_ECHO_INPUT: u32 = 0x0004;
const ENABLE_WINDOW_INPUT: u32 = 0x0008;
const KEY_EVENT: u16 = 0x0001;
const WINDOW_BUFFER_SIZE_EVENT: u16 = 0x0004;

const VK_RETURN: u16 = 0x0D;
const VK_ESCAPE: u16 = 0x1B;
const VK_SPACE: u16 = 0x20;
const VK_UP: u16 = 0x26;
const VK_DOWN: u16 = 0x28;

#[repr(C)]
#[derive(Clone, Copy)]
struct Coord {
    x: i16,
    y: i16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SmallRect {
    left: i16,
    top: i16,
    right: i16,
    bottom: i16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ConsoleScreenBufferInfo {
    dw_size: Coord,
    dw_cursor_position: Coord,
    w_attributes: u16,
    sr_window: SmallRect,
    dw_maximum_window_size: Coord,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KeyEventRecord {
    b_key_down: i32,
    w_repeat_count: u16,
    w_virtual_key_code: u16,
    w_virtual_scan_code: u16,
    u_char: u16,
    dw_control_key_state: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputRecord {
    event_type: u16,
    _pad: u16,
    key_event: KeyEventRecord,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetStdHandle(n_std_handle: i32) -> *mut c_void;
    fn GetConsoleMode(h_console_handle: *mut c_void, lp_mode: *mut u32) -> i32;
    fn SetConsoleMode(h_console_handle: *mut c_void, dw_mode: u32) -> i32;
    fn SetConsoleOutputCP(w_code_page_id: u32) -> i32;
    fn GetConsoleScreenBufferInfo(
        h_console_output: *mut c_void,
        lp_csbi: *mut ConsoleScreenBufferInfo,
    ) -> i32;
    fn ReadConsoleInputW(
        h_console_input: *mut c_void,
        lp_buffer: *mut InputRecord,
        n_length: u32,
        lp_number_of_events_read: *mut u32,
    ) -> i32;
}

// --- Restrained ANSI palette ---

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const BORDER: &str = "\x1b[38;5;238m";
const MUTED: &str = "\x1b[38;5;244m";
const TEXT: &str = "\x1b[38;5;252m";
const WHITE: &str = "\x1b[97m";
const ACCENT: &str = "\x1b[38;5;75m";
const GREEN: &str = "\x1b[38;5;114m";
const AMBER: &str = "\x1b[38;5;221m";
const RED: &str = "\x1b[38;5;203m";
const ROW_BG: &str = "\x1b[48;5;236m";

/// RAII guard that configures UTF-8/VT100/raw console input and restores original modes on drop.
struct TerminalGuard {
    in_handle: *mut c_void,
    out_handle: *mut c_void,
    orig_in_mode: u32,
    orig_out_mode: u32,
}

impl TerminalGuard {
    /// Enters alternate screen buffer with hidden cursor and raw key input.
    fn enter() -> Result<Self, String> {
        unsafe {
            SetConsoleOutputCP(CP_UTF8);
            let in_handle = GetStdHandle(STD_INPUT_HANDLE);
            let out_handle = GetStdHandle(STD_OUTPUT_HANDLE);

            let mut orig_in_mode = 0u32;
            let mut orig_out_mode = 0u32;
            if GetConsoleMode(in_handle, &mut orig_in_mode) == 0
                || GetConsoleMode(out_handle, &mut orig_out_mode) == 0
            {
                return Err("Interactive terminal not detected. Run with `--help` for CLI usage.".to_string());
            }

            let raw_in = (orig_in_mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT))
                | ENABLE_WINDOW_INPUT;
            let vt_out =
                orig_out_mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            SetConsoleMode(in_handle, raw_in);
            SetConsoleMode(out_handle, vt_out);

            let mut stdout = io::stdout();
            let _ = stdout.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H");
            let _ = stdout.flush();

            Ok(Self {
                in_handle,
                out_handle,
                orig_in_mode,
                orig_out_mode,
            })
        }
    }

    /// Returns visible console `(columns, rows)`.
    fn size(&self) -> (usize, usize) {
        let mut info = ConsoleScreenBufferInfo {
            dw_size: Coord { x: 80, y: 25 },
            dw_cursor_position: Coord { x: 0, y: 0 },
            w_attributes: 0,
            sr_window: SmallRect {
                left: 0,
                top: 0,
                right: 79,
                bottom: 24,
            },
            dw_maximum_window_size: Coord { x: 80, y: 25 },
        };
        if unsafe { GetConsoleScreenBufferInfo(self.out_handle, &mut info) } == 0 {
            return (80, 25);
        }
        let cols = (info.sr_window.right - info.sr_window.left + 1).max(40) as usize;
        let rows = (info.sr_window.bottom - info.sr_window.top + 1).max(16) as usize;
        (cols, rows)
    }

    /// Blocks until the next keyboard or window-resize event.
    fn read_event(&self) -> InputEvent {
        let mut rec = InputRecord {
            event_type: 0,
            _pad: 0,
            key_event: KeyEventRecord {
                b_key_down: 0,
                w_repeat_count: 0,
                w_virtual_key_code: 0,
                w_virtual_scan_code: 0,
                u_char: 0,
                dw_control_key_state: 0,
            },
        };
        let mut read = 0u32;

        loop {
            let ok = unsafe { ReadConsoleInputW(self.in_handle, &mut rec, 1, &mut read) };
            if ok == 0 || read == 0 {
                return InputEvent::Quit;
            }
            if rec.event_type == WINDOW_BUFFER_SIZE_EVENT {
                return InputEvent::Resize;
            }
            if rec.event_type != KEY_EVENT || rec.key_event.b_key_down == 0 {
                continue;
            }
            match rec.key_event.w_virtual_key_code {
                VK_UP => return InputEvent::Up,
                VK_DOWN => return InputEvent::Down,
                VK_RETURN | VK_SPACE => return InputEvent::Enter,
                VK_ESCAPE => return InputEvent::Esc,
                _ => {
                    if let Some(ch) = char::from_u32(rec.key_event.u_char as u32) {
                        match ch.to_ascii_lowercase() {
                            'q' => return InputEvent::Quit,
                            'w' | 'k' => return InputEvent::Up,
                            's' | 'j' => return InputEvent::Down,
                            'y' => return InputEvent::Yes,
                            'n' => return InputEvent::No,
                            'r' => return InputEvent::Refresh,
                            c @ '1'..='9' => return InputEvent::Digit((c as u8 - b'1') as usize),
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = stdout.write_all(b"\x1b[?25h\x1b[?1049l\x1b[0m");
        let _ = stdout.flush();
        unsafe {
            SetConsoleMode(self.in_handle, self.orig_in_mode);
            SetConsoleMode(self.out_handle, self.orig_out_mode);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputEvent {
    Up,
    Down,
    Enter,
    Esc,
    Quit,
    Yes,
    No,
    Refresh,
    Resize,
    Digit(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuAction {
    UninstallLive,
    UninstallPbe,
    UninstallBoth,
    DisableRename,
    RestoreAll,
    VerifyRiotClient,
}

/// Single fixed-height row in the action list.
struct MenuItem {
    key: String,
    label: String,
    meta: String,
    hint: String,
    enabled: bool,
    destructive: bool,
    action: MenuAction,
}

/// Exact-width rounded box builder that flushes in one atomic write.
struct BoxFrame {
    inner_w: usize,
    pad: String,
    border_color: &'static str,
    lines: Vec<String>,
}

impl BoxFrame {
    /// Creates a new box frame of total width `box_w` indented by `left_pad` columns.
    fn new(box_w: usize, left_pad: usize, border_color: &'static str) -> Self {
        let inner_w = box_w.saturating_sub(2);
        let pad = " ".repeat(left_pad);
        let top = format!("{pad}{border_color}╭{}╮{RESET}", "─".repeat(inner_w));
        Self {
            inner_w,
            pad,
            border_color,
            lines: vec![top],
        }
    }

    /// Appends a horizontal divider line.
    fn sep(&mut self) {
        self.lines.push(format!(
            "{}{}├{}┤{RESET}",
            self.pad,
            self.border_color,
            "─".repeat(self.inner_w)
        ));
    }

    /// Appends an empty inner row.
    fn blank(&mut self) {
        self.row_raw("", "", "");
    }

    /// Appends a left/right aligned row with closed borders.
    fn row(&mut self, left: &str, right: &str) {
        self.row_raw(left, right, "");
    }

    /// Appends a row filled edge-to-edge with background `bg`.
    fn row_bg(&mut self, left: &str, right: &str, bg: &str) {
        self.row_raw(left, right, bg);
    }

    fn row_raw(&mut self, left: &str, right: &str, bg: &str) {
        let usable = self.inner_w.saturating_sub(4);
        let r_len = visible_len(right);
        let l_len = visible_len(left);

        let (final_left, gap) = if r_len == 0 {
            let trimmed = truncate_ansi(left, usable);
            let used = visible_len(&trimmed);
            (trimmed, usable.saturating_sub(used))
        } else if l_len + 2 + r_len <= usable {
            (left.to_string(), usable - l_len - r_len)
        } else {
            let max_left = usable.saturating_sub(r_len + 2);
            let trimmed = truncate_ansi(left, max_left);
            let used = visible_len(&trimmed);
            (trimmed, usable.saturating_sub(used + r_len))
        };

        let reset_bg = if bg.is_empty() { "" } else { RESET };
        let line = format!(
            "{}{}│{RESET}{bg}  {}{bg}{}{bg}{}{bg}  {reset_bg}{}│{RESET}",
            self.pad,
            self.border_color,
            final_left,
            " ".repeat(gap),
            right,
            self.border_color
        );
        self.lines.push(line);
    }

    /// Closes the frame, centers vertically, and writes the entire frame to stdout at once.
    fn flush_centered(mut self, footer: &str, term_rows: usize) {
        self.lines.push(format!(
            "{}{}╰{}╯{RESET}",
            self.pad,
            self.border_color,
            "─".repeat(self.inner_w)
        ));
        if !footer.is_empty() {
            self.lines.push(format!("{}  {MUTED}{footer}{RESET}", self.pad));
        }

        let top_pad = term_rows.saturating_sub(self.lines.len()) / 2;
        let mut buf = String::with_capacity(self.lines.len() * 128);
        buf.push_str("\x1b[H");
        for _ in 0..top_pad {
            buf.push_str("\x1b[K\n");
        }
        for line in &self.lines {
            buf.push_str(line);
            buf.push_str("\x1b[K\n");
        }
        buf.push_str("\x1b[J");

        let mut stdout = io::stdout();
        let _ = stdout.write_all(buf.as_bytes());
        let _ = stdout.flush();
    }
}

/// Runs the interactive TUI event loop.
pub fn run() -> Result<(), String> {
    let term = TerminalGuard::enter()?;
    let mut env = discover_environment()?;
    let mut running = process::detect_running();
    let mut selected: usize = 0;
    let mut notice: Option<(bool, String)> = None;

    loop {
        let items = build_menu_items(&env);
        if selected >= items.len() {
            selected = items.len().saturating_sub(1);
        }

        render_dashboard(&term, &env, &running, &items, selected, notice.as_ref());

        match term.read_event() {
            InputEvent::Resize => continue,
            InputEvent::Up => {
                selected = if selected == 0 {
                    items.len() - 1
                } else {
                    selected - 1
                };
                notice = None;
            }
            InputEvent::Down => {
                selected = (selected + 1) % items.len();
                notice = None;
            }
            InputEvent::Refresh => {
                env = discover_environment()?;
                running = process::detect_running();
                notice = Some((true, "Refreshed.".to_string()));
            }
            InputEvent::Quit | InputEvent::Esc => break,
            InputEvent::Digit(idx) => {
                if idx < items.len() {
                    selected = idx;
                    handle_action(&term, &mut env, &mut running, &items[selected], &mut notice)?;
                }
            }
            InputEvent::Enter => {
                handle_action(&term, &mut env, &mut running, &items[selected], &mut notice)?;
            }
            _ => {}
        }
    }

    Ok(())
}

/// Builds the dynamic action menu based on detected Live and PBE installations.
fn build_menu_items(env: &EnvironmentInfo) -> Vec<MenuItem> {
    let live_exists = env.live.has_any_footprint();
    let pbe_exists = env.pbe.has_any_footprint();

    let mut items = vec![
        MenuItem {
            key: "1".to_string(),
            label: "Remove TFT Live".to_string(),
            meta: if live_exists {
                format_bytes(env.live.size_bytes)
            } else if env.live.shield_active {
                "Blocked".to_string()
            } else {
                "Block only".to_string()
            },
            hint: if live_exists {
                "Delete TFT Live files, metadata, registry key and block re-download.".to_string()
            } else if env.live.shield_active {
                "TFT Live is removed and blocked in ConfigOverrides.json.".to_string()
            } else {
                "TFT Live is not installed. Select to enable ConfigOverrides.json block.".to_string()
            },
            enabled: live_exists || !env.live.shield_active,
            destructive: live_exists,
            action: MenuAction::UninstallLive,
        },
        MenuItem {
            key: "2".to_string(),
            label: "Remove TFT PBE".to_string(),
            meta: if pbe_exists {
                format_bytes(env.pbe.size_bytes)
            } else if env.pbe.shield_active {
                "Blocked".to_string()
            } else {
                "Not installed".to_string()
            },
            hint: if pbe_exists {
                "Delete TFT PBE files, metadata, registry key and block re-download.".to_string()
            } else if env.pbe.shield_active {
                "TFT PBE is removed and blocked in ConfigOverrides.json.".to_string()
            } else {
                "TFT PBE was not found on this system.".to_string()
            },
            enabled: pbe_exists,
            destructive: pbe_exists,
            action: MenuAction::UninstallPbe,
        },
    ];

    let mut next_num = 3;
    if live_exists && pbe_exists {
        let total = env.live.size_bytes.saturating_add(env.pbe.size_bytes);
        items.push(MenuItem {
            key: next_num.to_string(),
            label: "Remove All (Live + PBE)".to_string(),
            meta: format_bytes(total),
            hint: "Delete both Live and PBE TFT installations and block re-download.".to_string(),
            enabled: true,
            destructive: true,
            action: MenuAction::UninstallBoth,
        });
        next_num += 1;
    }

    let can_disable =
        env.live.state == InstallState::Installed || env.pbe.state == InstallState::Installed;
    items.push(MenuItem {
        key: next_num.to_string(),
        label: "Disable TFT".to_string(),
        meta: "Rename only (no delete)".to_string(),
        hint: "Rename TFT folders to .tft_disabled and enable block without deleting files."
            .to_string(),
        enabled: can_disable,
        destructive: false,
        action: MenuAction::DisableRename,
    });
    next_num += 1;

    let can_restore = env.live.state == InstallState::Disabled
        || env.pbe.state == InstallState::Disabled
        || env.live.shield_active
        || env.pbe.shield_active;
    items.push(MenuItem {
        key: next_num.to_string(),
        label: "Restore / Unblock".to_string(),
        meta: if can_restore { "Revert" } else { "-" }.to_string(),
        hint: "Rename .tft_disabled folders back to normal and remove ConfigOverrides block."
            .to_string(),
        enabled: can_restore,
        destructive: false,
        action: MenuAction::RestoreAll,
    });
    next_num += 1;

    items.push(MenuItem {
        key: next_num.to_string(),
        label: "Verify with Riot Client".to_string(),
        meta: "~10s".to_string(),
        hint: "Launch Riot Client headless briefly to confirm overrides and League health."
            .to_string(),
        enabled: env.riot_client_exe.is_some(),
        destructive: false,
        action: MenuAction::VerifyRiotClient,
    });

    items
}

/// Executes the selected menu action and updates state/notice.
fn handle_action(
    term: &TerminalGuard,
    env: &mut EnvironmentInfo,
    running: &mut RunningProcesses,
    item: &MenuItem,
    notice: &mut Option<(bool, String)>,
) -> Result<(), String> {
    if !item.enabled {
        *notice = Some((false, item.hint.clone()));
        return Ok(());
    }

    match item.action {
        MenuAction::UninstallLive => {
            confirm_and_uninstall(term, env, running, &[Patchline::Live], notice)?;
        }
        MenuAction::UninstallPbe => {
            confirm_and_uninstall(term, env, running, &[Patchline::Pbe], notice)?;
        }
        MenuAction::UninstallBoth => {
            confirm_and_uninstall(term, env, running, &[Patchline::Live, Patchline::Pbe], notice)?;
        }
        MenuAction::DisableRename => {
            let mut targets = Vec::new();
            if env.live.state == InstallState::Installed {
                targets.push(Patchline::Live);
            }
            if env.pbe.state == InstallState::Installed {
                targets.push(Patchline::Pbe);
            }
            render_busy(term, "Renaming TFT folders and enabling block...");
            match actions::test_disable_patchlines(env, &targets, true) {
                Ok(_) => {
                    *env = discover_environment()?;
                    *running = process::detect_running();
                    *notice = Some((true, "Disabled via rename (.tft_disabled). Nothing deleted.".to_string()));
                }
                Err(e) => *notice = Some((false, e)),
            }
        }
        MenuAction::RestoreAll => {
            render_busy(term, "Restoring folders and removing block...");
            match actions::restore_all(env, true) {
                Ok(rep) => {
                    *env = discover_environment()?;
                    *running = process::detect_running();
                    let msg = rep
                        .steps
                        .last()
                        .cloned()
                        .unwrap_or_else(|| "Restored.".to_string());
                    *notice = Some((true, msg));
                }
                Err(e) => *notice = Some((false, e)),
            }
        }
        MenuAction::VerifyRiotClient => {
            if !running.league.is_empty() {
                *notice = Some((false, "Close League of Legends before verifying.".to_string()));
                return Ok(());
            }
            if !running.riot_client.is_empty() {
                render_busy(term, "Stopping Riot Client...");
                if let Err(e) = process::stop_riot_client_safely() {
                    *notice = Some((false, e));
                    return Ok(());
                }
            }
            render_busy(term, "Running headless Riot Client check (~10s)...");
            match actions::verify_live(env) {
                Ok(v) => {
                    let ok = v.public_override_line.is_some() && v.lol_verified && !v.tft_recreated;
                    *env = discover_environment()?;
                    *running = process::detect_running();
                    *notice = Some((
                        ok,
                        format!(
                            "Verify: overrides {} | LoL {} | TFT recreated: {}",
                            if v.public_override_line.is_some() { "loaded" } else { "none" },
                            if v.lol_verified { "ok" } else { "unknown" },
                            if v.tft_recreated { "yes" } else { "no" }
                        ),
                    ));
                }
                Err(e) => {
                    *running = process::detect_running();
                    *notice = Some((false, e));
                }
            }
        }
    }

    Ok(())
}

/// Prompts for explicit `[Y/N]` confirmation before permanent deletion.
fn confirm_and_uninstall(
    term: &TerminalGuard,
    env: &mut EnvironmentInfo,
    running: &mut RunningProcesses,
    patchlines: &[Patchline],
    notice: &mut Option<(bool, String)>,
) -> Result<(), String> {
    if !render_confirm_modal(term, env, patchlines) {
        *notice = Some((true, "Cancelled. No files were modified.".to_string()));
        return Ok(());
    }

    render_busy(term, "Removing selected TFT files and enabling block...");
    match actions::uninstall_patchlines(env, patchlines, true) {
        Ok(rep) => {
            *env = discover_environment()?;
            *running = process::detect_running();
            *notice = Some((
                true,
                format!("Removed. Freed {} (League untouched).", format_bytes(rep.freed_bytes)),
            ));
        }
        Err(e) => {
            *running = process::detect_running();
            *notice = Some((false, e));
        }
    }
    Ok(())
}

/// Renders the main centered TUI panel.
fn render_dashboard(
    term: &TerminalGuard,
    env: &EnvironmentInfo,
    running: &RunningProcesses,
    items: &[MenuItem],
    selected: usize,
    notice: Option<&(bool, String)>,
) {
    let (cols, rows) = term.size();
    let box_w = cols.min(76).max(56.min(cols));
    let left_pad = cols.saturating_sub(box_w) / 2;

    let mut frame = BoxFrame::new(box_w, left_pad, BORDER);

    // Header
    let rc_status = if !running.league.is_empty() {
        format!("{RED}League running{RESET}")
    } else if !running.riot_client.is_empty() {
        format!("{AMBER}Riot Client running{RESET}")
    } else {
        format!("{MUTED}Riot Client idle{RESET}")
    };
    frame.row(
        &format!("{BOLD}{WHITE}tft-uninstaller{RESET} {MUTED}1.0{RESET}"),
        &rc_status,
    );
    frame.sep();

    // Channel status rows
    render_channel(&mut frame, "TFT Live", &env.live);
    render_channel(&mut frame, "TFT PBE ", &env.pbe);
    frame.sep();

    // Action list (fixed height, zero bouncing)
    for (i, item) in items.iter().enumerate() {
        let is_sel = i == selected;
        if is_sel {
            let left = format!(
                "{ACCENT}{BOLD}>{RESET}{ROW_BG} {ACCENT}{}{RESET}{ROW_BG}  {WHITE}{BOLD}{}{RESET}",
                item.key, item.label
            );
            let right = if item.meta.is_empty() {
                String::new()
            } else if item.destructive {
                format!("{AMBER}{BOLD}{}{RESET}", item.meta)
            } else {
                format!("{MUTED}{}{RESET}", item.meta)
            };
            frame.row_bg(&left, &right, ROW_BG);
        } else if !item.enabled {
            frame.row(
                &format!("  {MUTED}{}  {}{RESET}", item.key, item.label),
                &format!("{MUTED}{}{RESET}", item.meta),
            );
        } else {
            let meta_color = if item.destructive { TEXT } else { MUTED };
            frame.row(
                &format!("  {MUTED}{}{RESET}  {TEXT}{}{RESET}", item.key, item.label),
                &format!("{meta_color}{}{RESET}", item.meta),
            );
        }
    }

    frame.sep();

    // Single crisp footer line (active notice OR selected action description)
    match notice {
        Some((true, msg)) => frame.row(&format!("{GREEN}{msg}{RESET}"), ""),
        Some((false, msg)) => frame.row(&format!("{RED}{msg}{RESET}"), ""),
        None => {
            let hint = items.get(selected).map(|i| i.hint.as_str()).unwrap_or("");
            frame.row(&format!("{MUTED}{hint}{RESET}"), "");
        }
    }

    let max_digit = items.len();
    let keybar = format!("↑/↓ move   enter select   1-{max_digit} jump   r refresh   q quit");
    frame.flush_centered(&keybar, rows);
}

/// Renders one channel's status + path cleanly inside the frame.
fn render_channel(frame: &mut BoxFrame, label: &str, info: &TftPatchlineInfo) {
    let state_str = match info.state {
        InstallState::Installed => format!("{TEXT}Installed{RESET} "),
        InstallState::Disabled => format!("{AMBER}Disabled{RESET}  "),
        InstallState::NotInstalled => format!("{MUTED}None{RESET}      "),
    };
    let size_str = if info.size_bytes > 0 {
        format!("{WHITE}{:>9}{RESET}", format_bytes(info.size_bytes))
    } else {
        format!("{MUTED}{:>9}{RESET}", "-")
    };
    let block_str = if info.shield_active {
        format!("{GREEN}Blocked{RESET}")
    } else {
        format!("{MUTED}Unblocked{RESET}")
    };

    frame.row(
        &format!("{BOLD}{WHITE}{label}{RESET}   {state_str} {size_str}"),
        &block_str,
    );

    let path_str = info
        .game_dir
        .as_ref()
        .or(info.canonical_game_dir.as_ref())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "Not found".to_string());
    frame.row(&format!("           {MUTED}{path_str}{RESET}"), "");
}

/// Renders a minimal progress box during blocking operations.
fn render_busy(term: &TerminalGuard, message: &str) {
    let (cols, rows) = term.size();
    let box_w = cols.min(68).max(46.min(cols));
    let left_pad = cols.saturating_sub(box_w) / 2;

    let mut frame = BoxFrame::new(box_w, left_pad, BORDER);
    frame.blank();
    frame.row(&format!("{ACCENT}{BOLD}Working{RESET}"), "");
    frame.row(&format!("{TEXT}{message}{RESET}"), "");
    frame.blank();
    frame.flush_centered("Please wait", rows);
}

/// Renders a `[Y/N]` confirmation modal listing exact targets before permanent deletion.
fn render_confirm_modal(
    term: &TerminalGuard,
    env: &EnvironmentInfo,
    patchlines: &[Patchline],
) -> bool {
    let (cols, rows) = term.size();
    let box_w = cols.min(76).max(56.min(cols));
    let left_pad = cols.saturating_sub(box_w) / 2;

    let mut total_bytes = 0u64;
    let mut targets = Vec::new();
    for &pl in patchlines {
        let info = match pl {
            Patchline::Live => &env.live,
            Patchline::Pbe => &env.pbe,
        };
        if let Some(ref p) = info.game_dir {
            targets.push(format!("{} ({})", p.display(), format_bytes(info.size_bytes)));
            total_bytes = total_bytes.saturating_add(info.size_bytes);
        }
        if info.metadata_active {
            targets.push(info.metadata_dir.display().to_string());
        }
        if info.metadata_disabled {
            targets.push(info.disabled_metadata_dir.display().to_string());
        }
        if info.has_registry_key {
            targets.push(format!("Registry: {}", pl.registry_key_name()));
        }
    }

    let mut frame = BoxFrame::new(box_w, left_pad, RED);
    frame.row(
        &format!("{RED}{BOLD}Confirm Permanent Removal{RESET}"),
        &format!("{GREEN}+{} free{RESET}", format_bytes(total_bytes)),
    );
    frame.sep();
    if targets.is_empty() {
        frame.row(
            &format!("{MUTED}No files to delete; only ConfigOverrides.json block will be applied.{RESET}"),
            "",
        );
    } else {
        for t in &targets {
            frame.row(&format!("{RED}-{RESET} {TEXT}{t}{RESET}"), "");
        }
    }
    frame.blank();
    frame.row(
        &format!("{MUTED}League of Legends will not be modified.{RESET}"),
        "",
    );
    frame.sep();
    frame.row(
        &format!("{BOLD}{WHITE}[Y] Confirm Delete{RESET}    {MUTED}[N / Esc] Cancel{RESET}"),
        "",
    );
    frame.flush_centered("y confirm   n/esc cancel", rows);

    loop {
        match term.read_event() {
            InputEvent::Yes => return true,
            InputEvent::No | InputEvent::Esc | InputEvent::Quit => return false,
            InputEvent::Resize => return render_confirm_modal(term, env, patchlines),
            _ => {}
        }
    }
}

/// Computes visible terminal column width ignoring ANSI escape sequences.
fn visible_len(s: &str) -> usize {
    let mut len = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for nc in chars.by_ref() {
                if ('@'..='~').contains(&nc) {
                    break;
                }
            }
        } else {
            len += 1;
        }
    }
    len
}

/// Truncates a string with ANSI escapes to at most `max_cols` visible characters.
fn truncate_ansi(s: &str, max_cols: usize) -> String {
    if visible_len(s) <= max_cols {
        return s.to_string();
    }
    let limit = max_cols.saturating_sub(3);
    let mut out = String::with_capacity(s.len());
    let mut count = 0usize;
    let mut chars = s.chars().peekable();
    let mut has_ansi = false;

    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            has_ansi = true;
            out.push(c);
            out.push(chars.next().unwrap());
            for nc in chars.by_ref() {
                out.push(nc);
                if ('@'..='~').contains(&nc) {
                    break;
                }
            }
        } else if count < limit {
            out.push(c);
            count += 1;
        } else {
            break;
        }
    }
    if max_cols >= 3 {
        out.push_str("...");
    }
    if has_ansi {
        out.push_str(RESET);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn win32_input_record_layout_matches_windows_abi() {
        assert_eq!(size_of::<KeyEventRecord>(), 16);
        assert_eq!(size_of::<InputRecord>(), 20);
    }

    #[test]
    fn visible_len_and_truncate_ignore_ansi_escapes() {
        let colored = format!("{GREEN}Hello{RESET} World");
        assert_eq!(visible_len(&colored), 11);
        let cut = truncate_ansi(&colored, 8);
        assert_eq!(visible_len(&cut), 8);
    }
}
