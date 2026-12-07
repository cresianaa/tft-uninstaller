//! Native Win32 Toolhelp process inspection and safe Riot Client shutdown.
//!
//! Uses `CreateToolhelp32Snapshot` (~0.5 ms) instead of spawning `tasklist.exe`.
//! Refuses to terminate anything while League of Legends is running.

use std::ffi::c_void;
use std::thread;
use std::time::Duration;

const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
const PROCESS_TERMINATE: u32 = 0x0001;
const MAX_PATH: usize = 260;

#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; MAX_PATH],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
    fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
    fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> *mut c_void;
    fn TerminateProcess(h_process: *mut c_void, u_exit_code: u32) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
}

/// Summary of currently running Riot Client and League of Legends processes.
#[derive(Debug, Default, Clone)]
pub struct RunningProcesses {
    pub riot_client: Vec<String>,
    pub league: Vec<String>,
    riot_pids: Vec<u32>,
}

impl RunningProcesses {
    /// Returns true if any Riot Client or League process is currently running.
    pub fn any_running(&self) -> bool {
        !self.riot_client.is_empty() || !self.league.is_empty()
    }
}

/// Enumerates running Riot Client and League processes using Win32 Toolhelp (~0.5 ms).
pub fn detect_running() -> RunningProcesses {
    let mut result = RunningProcesses::default();
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap.is_null() || snap == INVALID_HANDLE_VALUE {
        return result;
    }

    let mut entry = ProcessEntry32W {
        dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
        cnt_usage: 0,
        th32_process_id: 0,
        th32_default_heap_id: 0,
        th32_module_id: 0,
        cnt_threads: 0,
        th32_parent_process_id: 0,
        pc_pri_class_base: 0,
        dw_flags: 0,
        sz_exe_file: [0u16; MAX_PATH],
    };

    let mut ok = unsafe { Process32FirstW(snap, &mut entry) };
    while ok != 0 {
        let len = entry
            .sz_exe_file
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(MAX_PATH);
        let name = String::from_utf16_lossy(&entry.sz_exe_file[..len]);
        let low = name.to_ascii_lowercase();

        if low.starts_with("leagueclient") || low == "league of legends.exe" {
            push_unique_ci(&mut result.league, &name);
        } else if low.starts_with("riotclient") || low == "riot client.exe" {
            push_unique_ci(&mut result.riot_client, &name);
            result.riot_pids.push(entry.th32_process_id);
        }

        ok = unsafe { Process32NextW(snap, &mut entry) };
    }

    unsafe {
        CloseHandle(snap);
    }
    result
}

/// Closes Riot Client processes safely; returns an error if League of Legends is open.
pub fn stop_riot_client_safely() -> Result<(), String> {
    let running = detect_running();
    if !running.league.is_empty() {
        return Err(format!(
            "League of Legends is running ({}). Close it first.",
            running.league.join(", ")
        ));
    }
    if running.riot_pids.is_empty() {
        return Ok(());
    }

    for pid in running.riot_pids {
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if !handle.is_null() {
            unsafe {
                TerminateProcess(handle, 0);
                CloseHandle(handle);
            }
        }
    }
    thread::sleep(Duration::from_millis(600));
    Ok(())
}

/// Case-insensitive deduplicated push helper.
fn push_unique_ci(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|x| x.eq_ignore_ascii_case(item)) {
        list.push(item.to_string());
    }
}
