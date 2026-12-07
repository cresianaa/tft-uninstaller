//! tft-uninstaller — Remove and block Teamfight Tactics (Live / PBE) without touching League of Legends.
//!
//! Launches the interactive TUI when invoked with no arguments, or runs headless CLI subcommands
//! (`status`, `disable`, `uninstall`, `restore`, `verify`) when arguments are provided.

mod actions;
mod discovery;
mod process;
mod registry;
mod shield;
mod tui;

use discovery::{EnvironmentInfo, InstallState, Patchline, discover_environment, format_bytes};
use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();

    if args.is_empty() {
        return match tui::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    if args[0] == "-h" || args[0] == "--help" {
        print_help();
        return ExitCode::SUCCESS;
    }

    let env_info = match discover_environment() {
        Ok(info) => info,
        Err(e) => {
            eprintln!("Discovery error: {e}");
            return ExitCode::FAILURE;
        }
    };

    let kill_riot = args.iter().any(|a| a == "--kill-riot");
    let force_yes = args.iter().any(|a| a == "--yes" || a == "-y");
    let selected_patchlines = parse_patchline_flags(&args, &env_info);

    let result = match args[0].as_str() {
        "status" => {
            print_cli_status(&env_info);
            Ok(())
        }
        "disable" | "test-disable" => {
            actions::test_disable_patchlines(&env_info, &selected_patchlines, kill_riot)
                .map(|rep| print_action_report("Disable (Rename)", &rep))
        }
        "uninstall" => {
            if !force_yes {
                Err("Permanent deletion in CLI mode requires `--yes`.".to_string())
            } else {
                actions::uninstall_patchlines(&env_info, &selected_patchlines, kill_riot)
                    .map(|rep| print_action_report("Uninstall", &rep))
            }
        }
        "restore" => actions::restore_all(&env_info, kill_riot)
            .map(|rep| print_action_report("Restore", &rep)),
        "verify" => actions::verify_live(&env_info).map(|v| {
            println!("Log file        : {}", v.log_path.display());
            println!(
                "Public override : {}",
                v.public_override_line.as_deref().unwrap_or("not loaded")
            );
            println!(
                "Player override : {}",
                v.player_override_line.as_deref().unwrap_or("not loaded")
            );
            println!(
                "League verify   : {}",
                if v.lol_verified { "ok" } else { "unknown" }
            );
            println!("TFT log lines   : {}", v.tft_log_lines.len());
            for l in v.tft_log_lines.iter().take(6) {
                println!("  {l}");
            }
            println!(
                "TFT recreated   : {}",
                if v.tft_recreated { "yes" } else { "no" }
            );
        }),
        other => Err(format!("Unknown command `{other}`. Run with `--help`.")),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Resolves target channels from `--live`, `--pbe`, or `--all` CLI flags.
fn parse_patchline_flags(args: &[String], env_info: &EnvironmentInfo) -> Vec<Patchline> {
    let want_live = args.iter().any(|a| a == "--live");
    let want_pbe = args.iter().any(|a| a == "--pbe");
    let want_all = args.iter().any(|a| a == "--all");

    if want_all {
        return vec![Patchline::Live, Patchline::Pbe];
    }
    let mut list = Vec::new();
    if want_live {
        list.push(Patchline::Live);
    }
    if want_pbe {
        list.push(Patchline::Pbe);
    }
    if list.is_empty() {
        if env_info.live.has_any_footprint() {
            list.push(Patchline::Live);
        }
        if env_info.pbe.has_any_footprint() {
            list.push(Patchline::Pbe);
        }
        if list.is_empty() {
            list.push(Patchline::Live);
        }
    }
    list
}

/// Prints a concise status report to stdout.
fn print_cli_status(env: &EnvironmentInfo) {
    println!(
        "Riot Client : {}",
        env.riot_client_exe
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "not found".to_string())
    );
    if let Some(ref lol) = env.lol_live_dir {
        println!("LoL Live    : {}", lol.display());
    }
    if let Some(ref pbe) = env.lol_pbe_dir {
        println!("LoL PBE     : {}", pbe.display());
    }

    for info in [&env.live, &env.pbe] {
        let state_str = match info.state {
            InstallState::Installed => "Installed",
            InstallState::Disabled => "Disabled (.tft_disabled)",
            InstallState::NotInstalled => "Not installed",
        };
        let path_str = info
            .game_dir
            .as_ref()
            .or(info.canonical_game_dir.as_ref())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{:<11} : {} | {} | {} | {}",
            info.patchline.display_name(),
            state_str,
            format_bytes(info.size_bytes),
            if info.shield_active { "Blocked" } else { "Unblocked" },
            path_str
        );
    }

    let procs = process::detect_running();
    let mut running = procs.riot_client;
    running.extend(procs.league);
    println!(
        "Processes   : {}",
        if running.is_empty() {
            "none".to_string()
        } else {
            running.join(", ")
        }
    );
}

/// Prints step-by-step action results.
fn print_action_report(title: &str, rep: &actions::ActionReport) {
    println!("{title}:");
    for step in &rep.steps {
        println!("  - {step}");
    }
    if rep.freed_bytes > 0 {
        println!("  Freed: {}", format_bytes(rep.freed_bytes));
    }
}

/// Prints CLI help text.
fn print_help() {
    println!("tft-uninstaller 1.0");
    println!();
    println!("Usage:");
    println!("  tft-uninstaller                                     Launch interactive TUI");
    println!("  tft-uninstaller status                              Show detected installs and status");
    println!("  tft-uninstaller disable [--live|--pbe|--all] [--kill-riot]");
    println!("                                                      Rename folders to .tft_disabled and block");
    println!("  tft-uninstaller uninstall [--live|--pbe|--all] --yes [--kill-riot]");
    println!("                                                      Permanently remove TFT and enable block");
    println!("  tft-uninstaller restore [--kill-riot]               Restore renamed folders and unblock");
    println!("  tft-uninstaller verify                              Verify overrides with headless Riot Client");
}
