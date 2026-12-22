use crate::drive::{
    inspect_path_capabilities, normalize_display_path, LockHunterScope, VolumeCapabilities,
};
use crate::{KeeperError, KeeperResult};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use walkdir::WalkDir;

/// 主程式收到此參數時，以系統管理員提權子行程執行 LockHunter / 安全彈出操作
pub const LOCKHUNTER_WORKER_ARG: &str = "--lockhunter-worker";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockingProcessInfo {
    pub pid: u32,
    pub process_name: String,
    pub app_type: String,
    pub exe_path: String,
    pub lock_reason: String,
    pub restartable: bool,
    #[serde(default)]
    pub locked_handles: Vec<u64>,
    #[serde(default)]
    pub locked_paths: Vec<String>,
    #[serde(default)]
    pub can_close_handles: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockHunterReport {
    pub target_path: String,
    pub capabilities: VolumeCapabilities,
    pub scope: LockHunterScope,
    pub is_locked: bool,
    pub scanned_files_count: usize,
    pub locking_processes: Vec<LockingProcessInfo>,
    pub advisory_notes: Vec<String>,
    #[serde(default)]
    pub is_elevated: bool,
    #[serde(default)]
    pub access_denied_processes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafeEjectReport {
    pub success: bool,
    pub drive_letter: char,
    pub disk_number: Option<u32>,
    pub pnp_ejected: bool,
    pub flush_succeeded: bool,
    pub dismount_succeeded: bool,
    pub has_system_partition: bool,
    pub safe_to_unplug: bool,
    pub veto_reason: Option<String>,
    pub message: String,
    pub advisory: Vec<String>,
    #[serde(default)]
    pub lock_succeeded: bool,
    #[serde(default)]
    pub is_elevated: bool,
    #[serde(default)]
    pub requires_elevation: bool,
    #[serde(default)]
    pub eject_target_pnp_id: Option<String>,
    #[serde(default)]
    pub veto_type: Option<u32>,
    #[serde(default)]
    pub veto_name: Option<String>,
    #[serde(default)]
    pub blocking_processes: Vec<LockingProcessInfo>,
}

#[cfg(windows)]
fn to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// 檢查目前行程是否具備系統管理員 (UAC Elevated) 權限
#[cfg(windows)]
pub fn is_process_elevated() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation: TOKEN_ELEVATION = std::mem::zeroed();
        let mut returned: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

#[cfg(not(windows))]
pub fn is_process_elevated() -> bool {
    false
}

/// 嘗試為目前行程啟用 SeDebugPrivilege，以便掃描系統服務與提權行程的控制代碼
#[cfg(windows)]
fn enable_debug_privilege() {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_DEBUG_NAME,
        SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return;
        }

        let mut luid: LUID = std::mem::zeroed();
        if LookupPrivilegeValueW(std::ptr::null(), SE_DEBUG_NAME, &mut luid) != 0 {
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            AdjustTokenPrivileges(
                token,
                0,
                &tp,
                std::mem::size_of::<TOKEN_PRIVILEGES>() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
        CloseHandle(token);
    }
}

#[cfg(windows)]
fn query_restart_manager_for_files(file_paths: &[String]) -> Vec<LockingProcessInfo> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
    use windows_sys::Win32::System::RestartManager::{
        RmEndSession, RmGetList, RmRegisterResources, RmStartSession, CCH_RM_SESSION_KEY,
        RM_PROCESS_INFO,
    };

    if file_paths.is_empty() {
        return Vec::new();
    }

    let mut session_handle: u32 = 0;
    let mut session_key = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];

    let start_res = unsafe { RmStartSession(&mut session_handle, 0, session_key.as_mut_ptr()) };
    if start_res != 0 {
        return Vec::new();
    }

    let wide_strings: Vec<Vec<u16>> = file_paths
        .iter()
        .map(|s| {
            std::ffi::OsStr::new(s)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        })
        .collect();
    let ptrs: Vec<*const u16> = wide_strings.iter().map(|w| w.as_ptr()).collect();

    let mut found = Vec::new();
    let reg_res = unsafe {
        RmRegisterResources(
            session_handle,
            ptrs.len() as u32,
            ptrs.as_ptr(),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
        )
    };

    if reg_res == 0 {
        let mut needed: u32 = 0;
        let mut count: u32 = 0;
        let mut reboot_reasons: u32 = 0;

        let list_res = unsafe {
            RmGetList(
                session_handle,
                &mut needed,
                &mut count,
                std::ptr::null_mut(),
                &mut reboot_reasons,
            )
        };

        if list_res == ERROR_MORE_DATA && needed > 0 {
            count = needed;
            let mut proc_infos: Vec<RM_PROCESS_INFO> =
                vec![unsafe { std::mem::zeroed() }; count as usize];
            let get_res = unsafe {
                RmGetList(
                    session_handle,
                    &mut needed,
                    &mut count,
                    proc_infos.as_mut_ptr(),
                    &mut reboot_reasons,
                )
            };

            if get_res == 0 {
                for info in proc_infos.iter().take(count as usize) {
                    let pid = info.Process.dwProcessId;
                    let name_end = info
                        .strAppName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(info.strAppName.len());
                    let app_name = String::from_utf16_lossy(&info.strAppName[..name_end]);

                    let app_type = match info.ApplicationType {
                        1 => "MainWindow App",
                        2 => "OtherWindow App",
                        3 => "Windows Service",
                        4 => "Explorer Shell",
                        5 => "Console Process",
                        1000 => "Critical System Process",
                        _ => "Background Process",
                    }
                    .to_string();

                    found.push(LockingProcessInfo {
                        pid,
                        process_name: if app_name.is_empty() {
                            format!("PID {}", pid)
                        } else {
                            app_name
                        },
                        app_type,
                        exe_path: String::new(),
                        lock_reason: "Windows Restart Manager 偵測到開啟的檔案句柄 (File Handle)"
                            .to_string(),
                        restartable: info.bRestartable != 0,
                        locked_handles: Vec::new(),
                        locked_paths: Vec::new(),
                        can_close_handles: false,
                    });
                }
            }
        }
    }

    unsafe {
        RmEndSession(session_handle);
    }

    found
}

#[cfg(not(windows))]
fn query_restart_manager_for_files(_file_paths: &[String]) -> Vec<LockingProcessInfo> {
    Vec::new()
}

#[cfg(windows)]
mod win_handles {
    use super::to_wide;
    use std::collections::HashMap;
    use std::ffi::{c_void, OsStr};
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        CloseHandle, DuplicateHandle, GetLastError, DUPLICATE_CLOSE_SOURCE, ERROR_ACCESS_DENIED,
        HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, QueryDosDeviceW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W,
        TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const SYSTEM_EXTENDED_HANDLE_INFORMATION: u32 = 64;
    const OBJECT_NAME_INFORMATION: u32 = 1;
    const OBJECT_TYPE_INFORMATION: u32 = 2;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC0000004u32 as i32;

    type FnNtQuerySystemInformation =
        unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;
    type FnNtQueryObject =
        unsafe extern "system" fn(HANDLE, u32, *mut c_void, u32, *mut u32) -> i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SystemHandleTableEntryInfoEx {
        object: *mut c_void,
        unique_process_id: usize,
        handle_value: usize,
        granted_access: u32,
        creator_back_trace_index: u16,
        object_type_index: u16,
        handle_attributes: u32,
        reserved: u32,
    }

    #[repr(C)]
    struct SystemHandleInformationEx {
        number_of_handles: usize,
        reserved: usize,
        handles: [SystemHandleTableEntryInfoEx; 1],
    }

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }

    #[derive(Debug, Default)]
    pub struct ProcessHandleHit {
        pub handles: Vec<u64>,
        pub paths: Vec<String>,
    }

    #[derive(Debug, Default)]
    pub struct HandleScanOutput {
        pub by_pid: HashMap<u32, ProcessHandleHit>,
        pub access_denied_processes: usize,
    }

    pub struct NtTargetMatcher {
        pub dos_drive: String,
        pub nt_prefix: String,
        pub nt_prefix_upper: String,
        pub nt_target_upper: String,
        pub is_drive_root: bool,
    }

    impl NtTargetMatcher {
        pub fn from_path(clean_target: &Path) -> Option<Self> {
            let s = clean_target.to_string_lossy();
            let trimmed = s.trim().trim_start_matches(r"\\?\");
            let bytes = trimmed.as_bytes();
            if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
                return None;
            }
            let dos_drive = format!("{}:", (bytes[0] as char).to_ascii_uppercase());
            let nt_prefix = query_dos_device_nt_path(&dos_drive)?;
            let nt_prefix_upper = nt_prefix.to_ascii_uppercase();

            let rest = trimmed[2..].replace('/', "\\");
            let rest_trimmed = rest.trim_end_matches('\\');
            let is_drive_root = rest_trimmed.is_empty();
            let nt_target_upper = if is_drive_root {
                nt_prefix_upper.clone()
            } else if rest_trimmed.starts_with('\\') {
                format!("{}{}", nt_prefix_upper, rest_trimmed.to_ascii_uppercase())
            } else {
                format!("{}\\{}", nt_prefix_upper, rest_trimmed.to_ascii_uppercase())
            };

            Some(Self {
                dos_drive,
                nt_prefix,
                nt_prefix_upper,
                nt_target_upper,
                is_drive_root,
            })
        }

        pub fn match_and_format(&self, nt_path: &str) -> Option<String> {
            let upper = nt_path.to_ascii_uppercase();
            if self.is_drive_root {
                if upper == self.nt_prefix_upper {
                    return Some(format!("{}\\ (磁碟區控制代碼 Volume Handle)", self.dos_drive));
                }
                if upper.len() > self.nt_prefix_upper.len()
                    && upper.starts_with(&self.nt_prefix_upper)
                    && upper.as_bytes()[self.nt_prefix_upper.len()] == b'\\'
                {
                    let suffix = &nt_path[self.nt_prefix.len()..];
                    return Some(if suffix == "\\" {
                        format!("{}\\", self.dos_drive)
                    } else {
                        format!("{}{}", self.dos_drive, suffix)
                    });
                }
                return None;
            }

            if upper == self.nt_target_upper
                || (upper.len() > self.nt_target_upper.len()
                    && upper.starts_with(&self.nt_target_upper)
                    && upper.as_bytes()[self.nt_target_upper.len()] == b'\\')
            {
                if upper.starts_with(&self.nt_prefix_upper) {
                    let suffix = &nt_path[self.nt_prefix.len()..];
                    return Some(format!("{}{}", self.dos_drive, suffix));
                }
                return Some(nt_path.to_string());
            }

            None
        }
    }

    pub fn query_dos_device_nt_path(dos_drive: &str) -> Option<String> {
        let wide_dev = to_wide(OsStr::new(dos_drive));
        let mut buf = vec![0u16; 512];
        let len = unsafe { QueryDosDeviceW(wide_dev.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if len == 0 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(len as usize);
        let first = String::from_utf16_lossy(&buf[..end]);
        if first.is_empty() {
            None
        } else {
            Some(first)
        }
    }

    fn load_ntdll_fns() -> Option<(FnNtQuerySystemInformation, FnNtQueryObject)> {
        unsafe {
            let ntdll_name = to_wide(OsStr::new("ntdll.dll"));
            let hmod = GetModuleHandleW(ntdll_name.as_ptr());
            if hmod.is_null() {
                return None;
            }
            let p_sys = GetProcAddress(hmod, c"NtQuerySystemInformation".as_ptr().cast())?;
            let p_obj = GetProcAddress(hmod, c"NtQueryObject".as_ptr().cast())?;
            let fn_sys: FnNtQuerySystemInformation = std::mem::transmute(p_sys);
            let fn_obj: FnNtQueryObject = std::mem::transmute(p_obj);
            Some((fn_sys, fn_obj))
        }
    }

    unsafe fn decode_unicode_string_in_buf(buf: &[u8]) -> Option<String> {
        if buf.len() < std::mem::size_of::<UnicodeString>() {
            return None;
        }
        let us = &*(buf.as_ptr() as *const UnicodeString);
        if us.length == 0 || us.buffer.is_null() {
            return None;
        }
        let byte_len = us.length as usize;
        if !byte_len.is_multiple_of(2) {
            return None;
        }
        let buf_start = buf.as_ptr() as usize;
        let buf_end = buf_start + buf.len();
        let str_start = us.buffer as usize;
        let str_end = str_start.checked_add(byte_len)?;
        if str_start < buf_start || str_end > buf_end {
            return None;
        }
        let slice = std::slice::from_raw_parts(us.buffer, byte_len / 2);
        Some(String::from_utf16_lossy(slice))
    }

    fn query_object_name_sync(fn_obj: FnNtQueryObject, handle_raw: usize) -> Option<String> {
        let h = handle_raw as HANDLE;
        let mut buf = vec![0u8; 2048];
        let mut ret_len: u32 = 0;
        let status = unsafe {
            fn_obj(
                h,
                OBJECT_NAME_INFORMATION,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut ret_len,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH && ret_len > buf.len() as u32 && ret_len <= 65536 {
            buf.resize(ret_len as usize, 0);
            let status2 = unsafe {
                fn_obj(
                    h,
                    OBJECT_NAME_INFORMATION,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut ret_len,
                )
            };
            if status2 < 0 {
                return None;
            }
        } else if status < 0 {
            return None;
        }
        unsafe { decode_unicode_string_in_buf(&buf) }
    }

    fn query_object_type_sync(fn_obj: FnNtQueryObject, handle_raw: usize) -> Option<String> {
        let h = handle_raw as HANDLE;
        let mut buf = vec![0u8; 512];
        let mut ret_len: u32 = 0;
        let status = unsafe {
            fn_obj(
                h,
                OBJECT_TYPE_INFORMATION,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut ret_len,
            )
        };
        if status < 0 {
            return None;
        }
        unsafe { decode_unicode_string_in_buf(&buf) }
    }

    struct SafeNameQuerier {
        fn_obj: FnNtQueryObject,
        req_tx: Option<mpsc::SyncSender<usize>>,
        resp_rx: Option<mpsc::Receiver<Option<String>>>,
        timeouts: usize,
    }

    impl SafeNameQuerier {
        fn new(fn_obj: FnNtQueryObject) -> Self {
            let mut q = Self {
                fn_obj,
                req_tx: None,
                resp_rx: None,
                timeouts: 0,
            };
            q.spawn_worker();
            q
        }

        fn spawn_worker(&mut self) {
            let (req_tx, req_rx) = mpsc::sync_channel::<usize>(0);
            let (resp_tx, resp_rx) = mpsc::sync_channel::<Option<String>>(0);
            let fn_obj = self.fn_obj;
            std::thread::spawn(move || {
                while let Ok(handle_raw) = req_rx.recv() {
                    let res = query_object_name_sync(fn_obj, handle_raw);
                    if resp_tx.send(res).is_err() {
                        break;
                    }
                }
            });
            self.req_tx = Some(req_tx);
            self.resp_rx = Some(resp_rx);
        }

        /// 回傳 Ok(Some(name)) / Ok(None)，或 Err(()) 代表該句柄在 Named Pipe 等同步裝置上卡住而逾時
        fn query_with_timeout(&mut self, handle_raw: usize) -> Result<Option<String>, ()> {
            if self.timeouts >= 128 {
                return Err(());
            }
            let (Some(tx), Some(_)) = (&self.req_tx, &self.resp_rx) else {
                return Err(());
            };
            if tx.send(handle_raw).is_err() {
                self.spawn_worker();
                let Some(tx2) = &self.req_tx else {
                    return Err(());
                };
                if tx2.send(handle_raw).is_err() {
                    return Err(());
                }
            }
            let Some(rx) = &self.resp_rx else {
                return Err(());
            };
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(name) => Ok(name),
                Err(_) => {
                    self.timeouts += 1;
                    // 放棄可能卡死於 NamedPipe 的工作執行緒，改開新執行緒（不關閉 dup 以免競爭）
                    self.req_tx = None;
                    self.resp_rx = None;
                    if self.timeouts < 128 {
                        self.spawn_worker();
                    }
                    Err(())
                }
            }
        }
    }

    fn snapshot_system_handles(fn_sys: FnNtQuerySystemInformation) -> Option<Vec<u8>> {
        let mut buf_size: u32 = 2 * 1024 * 1024;
        for _ in 0..8 {
            let mut buf = vec![0u8; buf_size as usize];
            let mut ret_len: u32 = 0;
            let status = unsafe {
                fn_sys(
                    SYSTEM_EXTENDED_HANDLE_INFORMATION,
                    buf.as_mut_ptr().cast(),
                    buf_size,
                    &mut ret_len,
                )
            };
            if status == 0 {
                return Some(buf);
            }
            if status == STATUS_INFO_LENGTH_MISMATCH {
                buf_size = ret_len.max(buf_size.saturating_mul(2)).saturating_add(65536);
                continue;
            }
            return None;
        }
        None
    }

    pub fn scan_open_handles(
        clean_target: &Path,
        only_pid: Option<u32>,
    ) -> HandleScanOutput {
        let mut out = HandleScanOutput::default();
        let Some(matcher) = NtTargetMatcher::from_path(clean_target) else {
            return out;
        };
        let Some((fn_sys, fn_obj)) = load_ntdll_fns() else {
            return out;
        };

        // 開啟一個輕量本機檔案句柄 (NUL) 以精準辨識當前 Windows 版本中 "File" 物件的 ObjectTypeIndex
        let nul_wide = to_wide(OsStr::new(r"\\.\NUL"));
        let probe_handle = unsafe {
            CreateFileW(
                nul_wide.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };

        let Some(buf) = snapshot_system_handles(fn_sys) else {
            if probe_handle != INVALID_HANDLE_VALUE {
                unsafe { CloseHandle(probe_handle) };
            }
            return out;
        };

        let header_size = std::mem::size_of::<SystemHandleInformationEx>();
        if buf.len() < header_size {
            if probe_handle != INVALID_HANDLE_VALUE {
                unsafe { CloseHandle(probe_handle) };
            }
            return out;
        }

        let info = unsafe { &*(buf.as_ptr() as *const SystemHandleInformationEx) };
        let entry_size = std::mem::size_of::<SystemHandleTableEntryInfoEx>();
        let handles_offset = std::mem::offset_of!(SystemHandleInformationEx, handles);
        let max_fit = buf.len().saturating_sub(handles_offset) / entry_size;
        let count = info.number_of_handles.min(max_fit);
        let entries = unsafe {
            std::slice::from_raw_parts(
                buf.as_ptr().add(handles_offset) as *const SystemHandleTableEntryInfoEx,
                count,
            )
        };

        let current_pid = std::process::id() as usize;
        let mut file_type_index: Option<u16> = None;
        if probe_handle != INVALID_HANDLE_VALUE {
            let probe_val = probe_handle as usize;
            for e in entries {
                if e.unique_process_id == current_pid && e.handle_value == probe_val {
                    file_type_index = Some(e.object_type_index);
                    break;
                }
            }
            unsafe { CloseHandle(probe_handle) };
        }

        let mut per_pid: HashMap<u32, Vec<(usize, u16)>> = HashMap::new();
        for e in entries {
            let pid = e.unique_process_id as u32;
            if pid == 0 || pid as usize == current_pid {
                continue;
            }
            if let Some(filter) = only_pid {
                if pid != filter {
                    continue;
                }
            }
            if let Some(ft_idx) = file_type_index {
                if e.object_type_index != ft_idx {
                    continue;
                }
            }
            per_pid
                .entry(pid)
                .or_default()
                .push((e.handle_value, e.object_type_index));
        }

        let mut type_is_file_cache: HashMap<u16, bool> = HashMap::new();
        if let Some(ft_idx) = file_type_index {
            type_is_file_cache.insert(ft_idx, true);
        }

        let mut querier = SafeNameQuerier::new(fn_obj);
        let cur_proc = unsafe { GetCurrentProcess() };

        for (pid, handles) in per_pid {
            let h_proc = unsafe {
                OpenProcess(
                    PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    pid,
                )
            };
            if h_proc.is_null() {
                if unsafe { GetLastError() } == ERROR_ACCESS_DENIED && pid != 4 {
                    out.access_denied_processes += 1;
                }
                continue;
            }

            let mut pid_timeouts = 0usize;
            for (h_val, obj_type_idx) in handles {
                if pid_timeouts >= 4 {
                    break;
                }
                if let Some(&false) = type_is_file_cache.get(&obj_type_idx) {
                    continue;
                }

                let mut dup: HANDLE = std::ptr::null_mut();
                let dup_ok = unsafe {
                    DuplicateHandle(h_proc, h_val as HANDLE, cur_proc, &mut dup, 0, 0, 0)
                };
                if dup_ok == 0 || dup.is_null() {
                    continue;
                }

                if let std::collections::hash_map::Entry::Vacant(e) =
                    type_is_file_cache.entry(obj_type_idx)
                {
                    let is_file = query_object_type_sync(fn_obj, dup as usize)
                        .map(|t| t.eq_ignore_ascii_case("File"))
                        .unwrap_or(false);
                    e.insert(is_file);
                    if !is_file {
                        unsafe { CloseHandle(dup) };
                        continue;
                    }
                }

                match querier.query_with_timeout(dup as usize) {
                    Ok(Some(nt_name)) => {
                        unsafe { CloseHandle(dup) };
                        if let Some(display_path) = matcher.match_and_format(&nt_name) {
                            let hit = out.by_pid.entry(pid).or_default();
                            hit.handles.push(h_val as u64);
                            if hit.paths.len() < 8 && !hit.paths.contains(&display_path) {
                                hit.paths.push(display_path);
                            }
                        }
                    }
                    Ok(None) => {
                        unsafe { CloseHandle(dup) };
                    }
                    Err(()) => {
                        // 逾時時不關閉 dup，交給背景執行緒避免競爭
                        pid_timeouts += 1;
                    }
                }
            }

            unsafe { CloseHandle(h_proc) };
        }

        out
    }

    pub fn close_handles_for_pid(pid: u32, clean_target: &Path) -> Result<usize, String> {
        let scan = scan_open_handles(clean_target, Some(pid));
        let Some(hit) = scan.by_pid.get(&pid) else {
            return Ok(0);
        };
        if hit.handles.is_empty() {
            return Ok(0);
        }

        let h_proc = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) };
        if h_proc.is_null() {
            let err = unsafe { GetLastError() };
            if err == ERROR_ACCESS_DENIED {
                return Err(format!(
                    "無法開啟處理程序 (PID: {pid}) 的句柄權限，需要系統管理員權限。"
                ));
            }
            return Err(format!("無法開啟處理程序 PID {pid}（錯誤碼 {err}）。"));
        }

        let cur_proc = unsafe { GetCurrentProcess() };
        let mut closed = 0usize;
        for &h_val in &hit.handles {
            let mut dup: HANDLE = std::ptr::null_mut();
            let ok = unsafe {
                DuplicateHandle(
                    h_proc,
                    h_val as HANDLE,
                    cur_proc,
                    &mut dup,
                    0,
                    0,
                    DUPLICATE_CLOSE_SOURCE,
                )
            };
            if ok != 0 {
                if !dup.is_null() {
                    unsafe { CloseHandle(dup) };
                }
                closed += 1;
            }
        }
        unsafe { CloseHandle(h_proc) };
        Ok(closed)
    }

    /// 掃描各處理程序載入的 DLL / EXE 映像檔是否位於目標路徑下
    pub fn scan_loaded_modules(pids: &[u32], target_upper: &str) -> HashMap<u32, Vec<String>> {
        let mut hits: HashMap<u32, Vec<String>> = HashMap::new();
        let current_pid = std::process::id();
        for &pid in pids {
            if pid == 0 || pid == 4 || pid == current_pid {
                continue;
            }
            let snap = unsafe {
                CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid)
            };
            if snap == INVALID_HANDLE_VALUE {
                continue;
            }
            let mut me: MODULEENTRY32W = unsafe { std::mem::zeroed() };
            me.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
            let mut ok = unsafe { Module32FirstW(snap, &mut me) } != 0;
            while ok {
                let end = me
                    .szExePath
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(me.szExePath.len());
                if end > 0 {
                    let mod_path = String::from_utf16_lossy(&me.szExePath[..end]);
                    let mod_upper = mod_path.to_ascii_uppercase();
                    if mod_upper == target_upper
                        || mod_upper.starts_with(&format!("{}\\", target_upper.trim_end_matches('\\')))
                        || (target_upper.ends_with('\\') && mod_upper.starts_with(target_upper))
                    {
                        let list = hits.entry(pid).or_default();
                        if list.len() < 5 && !list.contains(&mod_path) {
                            list.push(mod_path);
                        }
                    }
                }
                ok = unsafe { Module32NextW(snap, &mut me) } != 0;
            }
            unsafe { CloseHandle(snap) };
        }
        hits
    }
}

/// 檢查指定檔案、資料夾或磁碟區被哪些處理程序鎖定（結合 NT 核心句柄列舉、Restart Manager、模組映像與最近 PnP 事件）
pub fn inspect_file_locks(path_str: &str) -> KeeperResult<LockHunterReport> {
    let target = Path::new(path_str);
    if !target.exists() {
        return Err(KeeperError::PathNotFound(path_str.to_string()));
    }

    let canonical = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let clean_target = normalize_display_path(&canonical);
    let capabilities = inspect_path_capabilities(&clean_target);
    let scope = capabilities.lockhunter_scope;

    #[cfg(windows)]
    enable_debug_privilege();
    let is_elevated = is_process_elevated();

    let mut files_to_check = Vec::new();
    if clean_target.is_file() {
        files_to_check.push(clean_target.to_string_lossy().to_string());
    } else {
        let max_files = if capabilities.is_network_drive { 40 } else { 150 };
        for entry in WalkDir::new(&clean_target)
            .max_depth(3)
            .into_iter()
            .flatten()
        {
            if entry.file_type().is_file() {
                files_to_check.push(
                    normalize_display_path(entry.path())
                        .to_string_lossy()
                        .to_string(),
                );
                if files_to_check.len() >= max_files {
                    break;
                }
            }
        }
    }

    let scanned_files_count = files_to_check.len().max(1);

    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_exe(UpdateKind::Always)
            .with_cwd(UpdateKind::Always),
    );

    let target_upper = clean_target.to_string_lossy().to_ascii_uppercase();
    let mut process_map: HashMap<u32, LockingProcessInfo> = HashMap::new();

    // 1. Restart Manager 檢查
    for mut p in query_restart_manager_for_files(&files_to_check) {
        if let Some(proc_info) = sys.process(sysinfo::Pid::from_u32(p.pid)) {
            if let Some(exe) = proc_info.exe() {
                p.exe_path = exe.to_string_lossy().to_string();
            }
        }
        process_map.entry(p.pid).or_insert(p);
    }

    // 2. Windows NT 原生核心控制代碼列舉 (NtQuerySystemInformation SystemExtendedHandleInformation)
    //    可抓到目錄句柄、深層檔案、以及 \\.\E: 磁碟區句柄！
    #[cfg(not(windows))]
    let access_denied_processes = 0usize;
    #[cfg(windows)]
    let access_denied_processes = {
        let handle_scan = win_handles::scan_open_handles(&clean_target, None);
        let denied = handle_scan.access_denied_processes;
        for (pid, hit) in handle_scan.by_pid {
            let (proc_name, exe_path) = if let Some(pi) = sys.process(sysinfo::Pid::from_u32(pid)) {
                (
                    pi.name().to_string_lossy().to_string(),
                    pi.exe()
                        .map(|p| normalize_display_path(p).to_string_lossy().to_string())
                        .unwrap_or_default(),
                )
            } else {
                (format!("PID {}", pid), String::new())
            };

            let sample_list = if hit.paths.is_empty() {
                String::new()
            } else {
                format!("（例如：{}）", hit.paths.iter().take(2).cloned().collect::<Vec<_>>().join("、"))
            };

            let entry = process_map.entry(pid).or_insert_with(|| LockingProcessInfo {
                pid,
                process_name: proc_name,
                app_type: "Open File/Dir Handle".to_string(),
                exe_path,
                lock_reason: format!(
                    "持有 {} 個開啟的檔案/目錄/磁碟區控制代碼{}",
                    hit.handles.len(),
                    sample_list
                ),
                restartable: true,
                locked_handles: Vec::new(),
                locked_paths: Vec::new(),
                can_close_handles: false,
            });

            entry.locked_handles = hit.handles;
            entry.locked_paths = hit.paths;
            entry.can_close_handles = !entry.locked_handles.is_empty() && pid != 4;
            if entry.app_type != "Open File/Dir Handle" && !entry.locked_paths.is_empty() {
                entry.lock_reason = format!(
                    "{}；另持有 {} 個核心句柄{}",
                    entry.lock_reason,
                    entry.locked_handles.len(),
                    sample_list
                );
            }
        }

        // 3. 檢查各行程已載入的 DLL / EXE 映像檔
        let all_pids: Vec<u32> = sys.processes().keys().map(|p| p.as_u32()).collect();
        let mod_hits = win_handles::scan_loaded_modules(&all_pids, &target_upper);
        for (pid, mods) in mod_hits {
            let entry = process_map.entry(pid).or_insert_with(|| {
                let (proc_name, exe_path) = sys
                    .process(sysinfo::Pid::from_u32(pid))
                    .map(|pi| {
                        (
                            pi.name().to_string_lossy().to_string(),
                            pi.exe()
                                .map(|p| normalize_display_path(p).to_string_lossy().to_string())
                                .unwrap_or_default(),
                        )
                    })
                    .unwrap_or_else(|| (format!("PID {}", pid), String::new()));
                LockingProcessInfo {
                    pid,
                    process_name: proc_name,
                    app_type: "Loaded Module (DLL/EXE)".to_string(),
                    exe_path,
                    lock_reason: format!("處理程序已載入此路徑下的模組：{}", mods.join("、")),
                    restartable: true,
                    locked_handles: Vec::new(),
                    locked_paths: mods.clone(),
                    can_close_handles: false,
                }
            });
            for m in mods {
                if entry.locked_paths.len() < 8 && !entry.locked_paths.contains(&m) {
                    entry.locked_paths.push(m);
                }
            }
        }
        denied
    };

    // 4. 結合 sysinfo 檢查行程執行檔與工作目錄 (CWD)
    for (pid_val, proc_info) in sys.processes() {
        let pid = pid_val.as_u32();
        if pid == std::process::id() {
            continue;
        }
        let exe_str = proc_info
            .exe()
            .map(|p| normalize_display_path(p).to_string_lossy().to_string())
            .unwrap_or_default();
        let cwd_str = proc_info
            .cwd()
            .map(|p| normalize_display_path(p).to_string_lossy().to_string())
            .unwrap_or_default();

        let exe_match =
            !exe_str.is_empty() && exe_str.to_ascii_uppercase().starts_with(&target_upper);
        let cwd_match =
            !cwd_str.is_empty() && cwd_str.to_ascii_uppercase().starts_with(&target_upper);

        if exe_match || cwd_match {
            process_map.entry(pid).or_insert_with(|| LockingProcessInfo {
                pid,
                process_name: proc_info.name().to_string_lossy().to_string(),
                app_type: "Active Process".to_string(),
                exe_path: exe_str,
                lock_reason: if exe_match {
                    "執行檔映像 (Executable Image) 位於目標路徑中".to_string()
                } else {
                    "當前工作目錄 (Working Directory) 鎖定於目標資料夾".to_string()
                },
                restartable: true,
                locked_handles: Vec::new(),
                locked_paths: if cwd_match { vec![cwd_str] } else { Vec::new() },
                can_close_handles: false,
            });
        }
    }

    let mut advisory_notes = Vec::new();
    if capabilities.is_network_drive {
        advisory_notes.push(
            "🌐 網路磁碟機有限功能模式：目前僅能偵測「本機電腦」對此遠端路徑開啟的檔案句柄，無法查詢遠端 NAS 或其他連線電腦的鎖定狀態。".to_string(),
        );
        advisory_notes.push(
            "🌐 網路磁碟機不支援 Windows「下次重開機時刪除 (MoveFileExW Delayed Delete)」功能。".to_string(),
        );
    } else {
        advisory_notes.push(
            "本機磁碟完整模式：已結合 NT 核心控制代碼列舉、Windows Restart Manager、已載入模組與工作目錄深度掃描。".to_string(),
        );
    }

    if !is_elevated && access_denied_processes > 0 {
        advisory_notes.push(format!(
            "🔐 權限提示：目前為標準權限模式，有 {} 個系統服務或提權行程無法讀取其句柄。若未發現鎖定卻仍無法退出或刪除，請點擊「以系統管理員權限深度掃描」。",
            access_denied_processes
        ));
    }

    // 5. 若為磁碟根目錄（如 E:\），檢查「最近 5 分鐘內」且「仍然存活」且「屬於此磁碟」的 Kernel-PnP 225 阻擋紀錄
    if let Some(drive_char) = is_drive_root(&clean_target.to_string_lossy()) {
        #[cfg(windows)]
        {
            let pnp_blockers = query_recent_pnp_eject_blockers(drive_char, &sys, 300);
            for b in pnp_blockers {
                process_map.entry(b.pid).or_insert(b);
            }
        }
        advisory_notes.push(format!(
            "💡 外接磁碟診斷：若 Windows 提示磁碟機 {drive_char}: 正在使用中，可先對上方處理程序執行「釋放句柄」或「強制終止」，再點擊「安全彈出外接硬碟」。"
        ));
    }

    let mut locking_processes: Vec<LockingProcessInfo> = process_map.into_values().collect();
    locking_processes.sort_by_key(|p| (p.pid == 4, p.pid));

    Ok(LockHunterReport {
        target_path: clean_target.to_string_lossy().to_string(),
        capabilities,
        scope,
        is_locked: !locking_processes.is_empty(),
        scanned_files_count,
        locking_processes,
        advisory_notes,
        is_elevated,
        access_denied_processes,
    })
}

/// 釋放指定處理程序對目標路徑/磁碟開啟的控制代碼（無須直接殺掉整個行程，如 explorer.exe）
pub fn close_process_handles(pid: u32, path_str: &str) -> KeeperResult<String> {
    if pid == 0 || pid == 4 {
        return Err(KeeperError::SystemError(
            "Windows 核心 (System PID 4) 的檔案系統控制代碼無法直接關閉，請使用「安全彈出外接硬碟」進行快取排清與卷冊卸載。".to_string(),
        ));
    }

    #[cfg(windows)]
    {
        enable_debug_privilege();
        let target = Path::new(path_str);
        let canonical = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        let clean_target = normalize_display_path(&canonical);

        let closed = win_handles::close_handles_for_pid(pid, &clean_target)
            .map_err(KeeperError::SystemError)?;

        if closed == 0 {
            return Err(KeeperError::SystemError(format!(
                "未能在 PID {} 中找到或關閉對「{}」的控制代碼（可能已釋放、屬於已載入的 DLL/EXE 映像，或需使用「強制終止」）。",
                pid, path_str
            )));
        }

        Ok(format!(
            "已成功從 PID {} 釋放 {} 個鎖定控制代碼（Handle），路徑「{}」已解鎖。",
            pid, closed, path_str
        ))
    }

    #[cfg(not(windows))]
    {
        let _ = path_str;
        Err(KeeperError::SystemError(
            "釋放控制代碼功能僅支援 Windows 系統。".to_string(),
        ))
    }
}

/// 判斷路徑是否為磁碟根目錄（例如 `E:\`、`E:`、`\\?\E:\`）
pub fn is_drive_root(path_str: &str) -> Option<char> {
    let trimmed = path_str.trim().trim_start_matches(r"\\?\");
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || (bytes.len() == 3 && (bytes[2] == b'\\' || bytes[2] == b'/')))
    {
        return Some((bytes[0] as char).to_ascii_uppercase());
    }
    None
}

/// 取得磁碟根目錄對應的 Volume GUID 字串（不含大括號前後文字，僅取 `{xxxxxxxx-...}`）
#[cfg(windows)]
fn get_volume_guid_for_drive(drive_letter: char) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeNameForVolumeMountPointW;
    let mount = format!("{}:\\", drive_letter);
    let wide_mount = to_wide(std::ffi::OsStr::new(&mount));
    let mut buf = [0u16; 128];
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(wide_mount.as_ptr(), buf.as_mut_ptr(), buf.len() as u32)
    };
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let vol_name = String::from_utf16_lossy(&buf[..end]);
    // 例：\\?\Volume{31c848c9-4072-11f1-b648-f83dc6239a35}\ -> {31c848c9-...}
    if let (Some(s), Some(e)) = (vol_name.find('{'), vol_name.find('}')) {
        if e > s {
            return Some(vol_name[s..=e].to_ascii_lowercase());
        }
    }
    None
}

#[cfg(windows)]
fn query_recent_pnp_eject_blockers(
    drive_letter: char,
    sys: &System,
    max_age_secs: u64,
) -> Vec<LockingProcessInfo> {
    let vol_guid = get_volume_guid_for_drive(drive_letter).unwrap_or_default();
    let script = format!(
        r#"$since = (Get-Date).AddSeconds(-{max_age_secs}); $evs = Get-WinEvent -FilterHashtable @{{LogName='System'; Id=225; StartTime=$since}} -MaxEvents 20 -ErrorAction SilentlyContinue; foreach ($ev in $evs) {{ if ($ev.Properties.Count -ge 3) {{ $pidVal = $ev.Properties[0].Value; $proc = $ev.Properties[2].Value; $dev = if ($ev.Properties.Count -ge 5) {{ $ev.Properties[4].Value }} else {{ '' }}; $aff = if ($ev.Properties.Count -ge 9) {{ $ev.Properties[8].Value }} else {{ '' }}; Write-Output "$pidVal|$proc|$dev|$aff" }} }}"#
    );

    let mut blockers = Vec::new();
    let mut seen_pids = HashSet::new();

    use std::os::windows::process::CommandExt;
    if let Ok(output) = std::process::Command::new("powershell")
        .creation_flags(0x08000000)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parts: Vec<&str> = trimmed.splitn(4, '|').collect();
            if parts.len() < 2 {
                continue;
            }
            let Ok(pid) = parts[0].trim().parse::<u32>() else {
                continue;
            };
            let proc_name = parts[1].trim();
            let affected = parts.get(3).copied().unwrap_or("").to_ascii_lowercase();

            // 若我們取得此磁碟區的 Volume GUID，且事件也帶有 Affected 裝置，則只採納屬於此磁碟區的事件
            if !vol_guid.is_empty() && !affected.is_empty() && !affected.contains(&vol_guid) {
                continue;
            }

            // 過濾掉已經不存在的舊處理程序（避免顯示早已結束的殭屍 PID）
            let is_system = pid == 4 || proc_name.eq_ignore_ascii_case("System");
            if !is_system && sys.process(sysinfo::Pid::from_u32(pid)).is_none() {
                continue;
            }

            if !seen_pids.insert(pid) {
                continue;
            }

            if is_system {
                blockers.push(LockingProcessInfo {
                    pid: 4,
                    process_name: "System (Windows 核心檔案系統與快取管理員)".to_string(),
                    app_type: "Windows Kernel / Volume".to_string(),
                    exe_path: "ntoskrnl.exe".to_string(),
                    lock_reason: format!(
                        "Windows 核心在近期嘗試退出磁碟 {drive_letter}: 時維持著寫入快取、交易日誌或磁碟區句柄。"
                    ),
                    restartable: false,
                    locked_handles: Vec::new(),
                    locked_paths: Vec::new(),
                    can_close_handles: false,
                });
            } else {
                let short_name = Path::new(proc_name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(proc_name);
                blockers.push(LockingProcessInfo {
                    pid,
                    process_name: format!("{short_name} (PID {pid})"),
                    app_type: "PnP Eject Blocker".to_string(),
                    exe_path: proc_name.to_string(),
                    lock_reason: format!(
                        "Windows 核心事件日誌 (Kernel-PnP 225) 回報此處理程序阻擋了磁碟 {drive_letter}: 的安全移除。"
                    ),
                    restartable: true,
                    locked_handles: Vec::new(),
                    locked_paths: Vec::new(),
                    can_close_handles: false,
                });
            }
        }
    }
    blockers
}

#[cfg(windows)]
fn get_disk_number_for_drive(letter: char) -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D1080;
    const FILE_DEVICE_DISK: u32 = 7;

    let volume_path = format!(r"\\.\{}:", letter);
    let wide = to_wide(std::ffi::OsStr::new(&volume_path));
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }

    let mut buf = [0u8; 16];
    let mut ret_bytes: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            std::ptr::null(),
            0,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut ret_bytes,
            std::ptr::null_mut(),
        )
    };
    unsafe { CloseHandle(handle) };

    if ok != 0 && ret_bytes >= 8 {
        let dev_type = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let disk_idx = u32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]);
        if dev_type == FILE_DEVICE_DISK {
            return Some(disk_idx);
        }
    }
    None
}

#[cfg(windows)]
fn find_drive_letters_on_disk(disk_number: u32, primary_letter: char) -> Vec<char> {
    use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
    let mut letters = vec![primary_letter];
    let mask = unsafe { GetLogicalDrives() };
    for idx in 0..26u8 {
        if (mask & (1 << idx)) == 0 {
            continue;
        }
        let ch = (b'A' + idx) as char;
        if ch == primary_letter {
            continue;
        }
        if get_disk_number_for_drive(ch) == Some(disk_number) {
            letters.push(ch);
        }
    }
    letters
}

#[cfg(windows)]
struct NativePnpEjectOutcome {
    pnp_ejected: bool,
    target_pnp_id: Option<String>,
    veto_type: Option<u32>,
    veto_name: Option<String>,
    veto_reason: Option<String>,
    requires_elevation: bool,
}

/// 透過 SetupAPI + CfgMgr32 原生 API 找到實體磁碟對應的可移除上層裝置（如 USB / UAS 父節點）並安全彈出
#[cfg(windows)]
fn eject_disk_pnp_native(disk_number: u32, has_system_partition: bool) -> NativePnpEjectOutcome {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_DevNode_Status, CM_Get_Device_IDW, CM_Get_Parent, CM_Request_Device_EjectW,
        SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
        SetupDiGetDeviceInterfaceDetailW, CR_ACCESS_DENIED, CR_REMOVE_VETOED, CR_SUCCESS,
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, DN_REMOVABLE, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
    };
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::GUID_DEVINTERFACE_DISK;

    const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D1080;
    const FILE_DEVICE_DISK: u32 = 7;

    let mut outcome = NativePnpEjectOutcome {
        pnp_ejected: false,
        target_pnp_id: None,
        veto_type: None,
        veto_name: None,
        veto_reason: None,
        requires_elevation: false,
    };

    let dev_info_set = unsafe {
        SetupDiGetClassDevsW(
            &GUID_DEVINTERFACE_DISK,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if dev_info_set == INVALID_HANDLE_VALUE as isize || dev_info_set == 0 {
        return outcome;
    }

    let mut disk_dev_inst: Option<u32> = None;
    let mut index: u32 = 0;

    loop {
        let mut iface_data: SP_DEVICE_INTERFACE_DATA = unsafe { std::mem::zeroed() };
        iface_data.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        if unsafe {
            SetupDiEnumDeviceInterfaces(
                dev_info_set,
                std::ptr::null(),
                &GUID_DEVINTERFACE_DISK,
                index,
                &mut iface_data,
            )
        } == 0
        {
            break;
        }
        index += 1;

        let mut req_size: u32 = 0;
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info_set,
                &iface_data,
                std::ptr::null_mut(),
                0,
                &mut req_size,
                std::ptr::null_mut(),
            );
        }
        if req_size < std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 {
            continue;
        }

        let word_len = (req_size as usize).div_ceil(2) + 2;
        let mut detail_buf = vec![0u32; word_len.div_ceil(2)];
        let detail_ptr = detail_buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        unsafe {
            (*detail_ptr).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        }

        let mut dev_info_data: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
        dev_info_data.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;

        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info_set,
                &iface_data,
                detail_ptr,
                req_size,
                std::ptr::null_mut(),
                &mut dev_info_data,
            )
        } == 0
        {
            continue;
        }

        let path_ptr = unsafe { std::ptr::addr_of!((*detail_ptr).DevicePath) as *const u16 };
        let h_disk = unsafe {
            CreateFileW(
                path_ptr,
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h_disk == INVALID_HANDLE_VALUE {
            continue;
        }

        let mut num_buf = [0u8; 16];
        let mut ret_bytes: u32 = 0;
        let got_num = unsafe {
            DeviceIoControl(
                h_disk,
                IOCTL_STORAGE_GET_DEVICE_NUMBER,
                std::ptr::null(),
                0,
                num_buf.as_mut_ptr().cast(),
                num_buf.len() as u32,
                &mut ret_bytes,
                std::ptr::null_mut(),
            )
        };
        unsafe { CloseHandle(h_disk) };

        if got_num != 0 && ret_bytes >= 8 {
            let dev_type = u32::from_ne_bytes([num_buf[0], num_buf[1], num_buf[2], num_buf[3]]);
            let idx = u32::from_ne_bytes([num_buf[4], num_buf[5], num_buf[6], num_buf[7]]);
            if dev_type == FILE_DEVICE_DISK && idx == disk_number {
                disk_dev_inst = Some(dev_info_data.DevInst);
                break;
            }
        }
    }

    unsafe { SetupDiDestroyDeviceInfoList(dev_info_set) };

    let Some(start_inst) = disk_dev_inst else {
        return outcome;
    };

    // 沿著 PnP 樹往上尋找具備 DN_REMOVABLE 旗標的裝置節點（對 UAS / USB 外接硬碟而言，
    // 磁碟子節點 SCSI\DISK... 沒有 DN_REMOVABLE，必須彈出上層 USB\VID_... 父節點，否則會回傳 VetoType=8）
    let mut eject_inst = start_inst;
    let mut cur_inst = start_inst;
    for _ in 0..6 {
        let mut status: u32 = 0;
        let mut problem: u32 = 0;
        if unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, cur_inst, 0) } == CR_SUCCESS
            && (status & DN_REMOVABLE) != 0
        {
            eject_inst = cur_inst;
            break;
        }
        let mut parent_inst: u32 = 0;
        if unsafe { CM_Get_Parent(&mut parent_inst, cur_inst, 0) } != CR_SUCCESS || parent_inst == 0
        {
            break;
        }
        cur_inst = parent_inst;
    }

    let mut id_buf = [0u16; 512];
    if unsafe { CM_Get_Device_IDW(eject_inst, id_buf.as_mut_ptr(), id_buf.len() as u32, 0) }
        == CR_SUCCESS
    {
        let end = id_buf.iter().position(|&c| c == 0).unwrap_or(id_buf.len());
        let pnp_id = String::from_utf16_lossy(&id_buf[..end]);
        if !pnp_id.is_empty() {
            outcome.target_pnp_id = Some(pnp_id);
        }
    }

    let mut veto_type_val: i32 = 0;
    let mut veto_name_buf = [0u16; 512];
    let ret = unsafe {
        CM_Request_Device_EjectW(
            eject_inst,
            &mut veto_type_val,
            veto_name_buf.as_mut_ptr(),
            veto_name_buf.len() as u32,
            0,
        )
    };

    if ret == CR_SUCCESS {
        outcome.pnp_ejected = true;
    } else if ret == CR_REMOVE_VETOED {
        let vt = veto_type_val.max(0) as u32;
        let end = veto_name_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(veto_name_buf.len());
        let vname = String::from_utf16_lossy(&veto_name_buf[..end])
            .trim()
            .to_string();
        let vname_opt = if vname.is_empty() { None } else { Some(vname) };
        let label = vname_opt.as_deref().unwrap_or("磁碟區 / 裝置");

        outcome.veto_type = Some(vt);
        if vt == 12 {
            outcome.requires_elevation = true;
        }
        outcome.veto_reason = Some(match vt {
            3 => format!("應用程式「{}」正在使用此裝置，阻止安全退出 (PNP_VetoWindowsApp)。", label),
            4 => format!("Windows 背景服務「{}」正在使用此裝置，阻止安全退出 (PNP_VetoWindowsService)。", label),
            5 => format!("仍有未關閉的控制代碼佔用「{}」，Windows 無法停止裝置 (PNP_VetoOutstandingOpen)。", label),
            6 => {
                if has_system_partition {
                    "Windows 系統保護機制：偵測到此磁碟包含 EFI / System 開機保護分區 (PNP_VetoDevice)，系統因此鎖定 PnP 自動離線。".to_string()
                } else {
                    format!("裝置狀態或相依性阻止安全移除「{}」(PNP_VetoDevice)。", label)
                }
            }
            8 => format!("Windows PnP 不允許對目標裝置節點執行移除請求 (VetoType=8, {})。", label),
            12 => "權限不足，Windows 拒絕執行 PnP 安全退出 (PNP_VetoInsufficientRights)，請以系統管理員權限重試。".to_string(),
            _ => format!("Windows PnP 拒絕移除「{}」(VetoType={})。", label, vt),
        });
        outcome.veto_name = vname_opt;
    } else if ret == CR_ACCESS_DENIED {
        outcome.requires_elevation = true;
        outcome.veto_reason = Some(
            "需要系統管理員權限才能透過 Windows PnP 總線退出此裝置 (CR_ACCESS_DENIED)。"
                .to_string(),
        );
    } else {
        outcome.veto_reason = Some(format!("Windows PnP 退出回傳錯誤碼：CR={ret}。"));
    }

    outcome
}

/// 安全彈出 / 排清快取、鎖定並卸載外接磁碟，並自動向上定位可移除 USB / UAS 父節點執行 PnP 安全退出
pub fn safe_eject_drive(drive_input: &str) -> KeeperResult<SafeEjectReport> {
    let letter = is_drive_root(drive_input)
        .or_else(|| {
            let trimmed = drive_input.trim();
            trimmed.chars().next().filter(|c| c.is_ascii_alphabetic())
        })
        .map(|c| c.to_ascii_uppercase())
        .ok_or_else(|| {
            KeeperError::PathNotFound(format!("無法辨識磁碟代號：{}", drive_input))
        })?;

    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            CloseHandle, GetLastError, ERROR_ACCESS_DENIED, GENERIC_READ, GENERIC_WRITE,
            INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FlushFileBuffers, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        use windows_sys::Win32::System::IO::DeviceIoControl;

        const FSCTL_LOCK_VOLUME: u32 = 0x00090018;
        const FSCTL_DISMOUNT_VOLUME: u32 = 0x00090020;
        const IOCTL_STORAGE_EJECT_MEDIA: u32 = 0x002D4808;

        enable_debug_privilege();
        let is_elevated = is_process_elevated();
        let disk_number = get_disk_number_for_drive(letter);
        let target_letters = match disk_number {
            Some(dn) => find_drive_letters_on_disk(dn, letter),
            None => vec![letter],
        };

        let mut flush_succeeded = false;
        let mut lock_succeeded = false;
        let mut dismount_succeeded = false;
        let mut requires_elevation = false;

        // 1. 對該實體磁碟上的所有掛載磁區依序 Flush -> Lock -> Dismount，並在 PnP Eject 前關閉句柄以免自身造成 Veto
        for (idx, vol_letter) in target_letters.iter().enumerate() {
            let volume_path = format!(r"\\.\{}:", vol_letter);
            let wide_volume = to_wide(std::ffi::OsStr::new(&volume_path));

            let mut handle = unsafe {
                CreateFileW(
                    wide_volume.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };

            if handle == INVALID_HANDLE_VALUE {
                if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
                    requires_elevation = true;
                }
                handle = unsafe {
                    CreateFileW(
                        wide_volume.as_ptr(),
                        GENERIC_READ,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        std::ptr::null(),
                        OPEN_EXISTING,
                        0,
                        std::ptr::null_mut(),
                    )
                };
            }

            if handle != INVALID_HANDLE_VALUE {
                unsafe {
                    let flushed = FlushFileBuffers(handle) != 0;
                    let mut bytes_returned: u32 = 0;

                    let mut locked = false;
                    for attempt in 0..3 {
                        if DeviceIoControl(
                            handle,
                            FSCTL_LOCK_VOLUME,
                            std::ptr::null(),
                            0,
                            std::ptr::null_mut(),
                            0,
                            &mut bytes_returned,
                            std::ptr::null_mut(),
                        ) != 0
                        {
                            locked = true;
                            break;
                        }
                        if attempt < 2 {
                            std::thread::sleep(std::time::Duration::from_millis(120));
                        }
                    }

                    let dismounted = DeviceIoControl(
                        handle,
                        FSCTL_DISMOUNT_VOLUME,
                        std::ptr::null(),
                        0,
                        std::ptr::null_mut(),
                        0,
                        &mut bytes_returned,
                        std::ptr::null_mut(),
                    ) != 0;

                    let _ = DeviceIoControl(
                        handle,
                        IOCTL_STORAGE_EJECT_MEDIA,
                        std::ptr::null(),
                        0,
                        std::ptr::null_mut(),
                        0,
                        &mut bytes_returned,
                        std::ptr::null_mut(),
                    );

                    CloseHandle(handle);

                    if idx == 0 {
                        flush_succeeded = flushed;
                        lock_succeeded = locked;
                        dismount_succeeded = dismounted;
                    } else {
                        flush_succeeded &= flushed;
                        lock_succeeded &= locked;
                        dismount_succeeded &= dismounted;
                    }
                }
            }
        }

        // 2. 檢查該實體磁碟是否含有 EFI / System 開機保護分區
        let mut has_system_partition = false;
        if let Some(dn) = disk_number {
            let part_check_cmd = format!(
                r#"$pts = Get-Partition -DiskNumber {dn} -ErrorAction SilentlyContinue; if ($pts | Where-Object {{ $_.Type -eq 'System' -or $_.GptType -eq '{{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}}' }}) {{ Write-Output "HAS_SYSTEM_PARTITION" }}"#
            );
            use std::os::windows::process::CommandExt;
            if let Ok(out) = std::process::Command::new("powershell")
                .creation_flags(0x08000000)
                .args(["-NoProfile", "-NonInteractive", "-Command", &part_check_cmd])
                .output()
            {
                if String::from_utf8_lossy(&out.stdout).contains("HAS_SYSTEM_PARTITION") {
                    has_system_partition = true;
                }
            }
        }

        // 3. 透過原生 SetupAPI + CfgMgr32 向上定位可移除 USB/UAS 父節點並執行 PnP 彈出
        let pnp_outcome = if let Some(dn) = disk_number {
            eject_disk_pnp_native(dn, has_system_partition)
        } else {
            NativePnpEjectOutcome {
                pnp_ejected: false,
                target_pnp_id: None,
                veto_type: None,
                veto_name: None,
                veto_reason: Some("無法取得實體磁碟編號，無法向 Windows PnP 發出移除請求。".to_string()),
                requires_elevation: false,
            }
        };

        let pnp_ejected = pnp_outcome.pnp_ejected;
        if pnp_outcome.requires_elevation {
            requires_elevation = true;
        }
        let veto_reason = pnp_outcome.veto_reason;

        // 4. 若 PnP 退出失敗，在不觸碰磁碟檔案系統（避免重新掛載）的前提下，掃描仍佔用的控制代碼與近期 Kernel-PnP 225 紀錄
        let mut blocking_processes = Vec::new();
        let mut denied_count = 0usize;
        if !pnp_ejected {
            let drive_root_str = format!("{}:\\", letter);
            let handle_scan = win_handles::scan_open_handles(Path::new(&drive_root_str), None);
            denied_count = handle_scan.access_denied_processes;

            let mut sys = System::new();
            sys.refresh_processes(ProcessesToUpdate::All, true);

            let mut map: HashMap<u32, LockingProcessInfo> = HashMap::new();
            for (pid, hit) in handle_scan.by_pid {
                let (proc_name, exe_path) = sys
                    .process(sysinfo::Pid::from_u32(pid))
                    .map(|pi| {
                        (
                            pi.name().to_string_lossy().to_string(),
                            pi.exe()
                                .map(|p| normalize_display_path(p).to_string_lossy().to_string())
                                .unwrap_or_default(),
                        )
                    })
                    .unwrap_or_else(|| (format!("PID {}", pid), String::new()));

                let sample_list = if hit.paths.is_empty() {
                    String::new()
                } else {
                    format!(
                        "（{}）",
                        hit.paths.iter().take(2).cloned().collect::<Vec<_>>().join("、")
                    )
                };

                map.insert(
                    pid,
                    LockingProcessInfo {
                        pid,
                        process_name: proc_name,
                        app_type: "Open Handle".to_string(),
                        exe_path,
                        lock_reason: format!(
                            "仍持有 {} 個控制代碼佔用磁碟 {letter}: {}",
                            hit.handles.len(),
                            sample_list
                        ),
                        restartable: true,
                        locked_handles: hit.handles,
                        locked_paths: hit.paths,
                        can_close_handles: pid != 4,
                    },
                );
            }

            for b in query_recent_pnp_eject_blockers(letter, &sys, 20) {
                map.entry(b.pid).or_insert(b);
            }

            blocking_processes = map.into_values().collect();
            blocking_processes.sort_by_key(|p| (p.pid == 4, p.pid));

            if !is_elevated && (denied_count > 0 || !lock_succeeded || blocking_processes.is_empty()) {
                requires_elevation = true;
            }
        }

        let safe_to_unplug =
            pnp_ejected || (has_system_partition && lock_succeeded && flush_succeeded && dismount_succeeded);

        let mut advisory = Vec::new();
        if pnp_ejected {
            if let Some(ref pnp_id) = pnp_outcome.target_pnp_id {
                advisory.push(format!("✅ Windows PnP 總線已成功停用並移除裝置（{}）。", pnp_id));
            } else {
                advisory.push("✅ Windows PnP 總線已成功停用並移除 USB 裝置連線。".to_string());
            }
            if flush_succeeded {
                advisory.push("🛡️ 寫入快取已全部排清落盤 (Flush)，未完成 I/O 為 0。".to_string());
            }
        } else if safe_to_unplug {
            advisory.push("🔍 深度診斷：此 USB 硬碟含有「EFI 系統開機分區 (Type: System)」，Windows 系統基於開機安全原則會拒絕 PnP 自動切斷供電。".to_string());
            advisory.push("🛡️ 快取安全保障：所有控制代碼已鎖定釋放、寫入快取已全部排清落盤 (Flush)，檔案系統已完整卸載 (Dismount)。".to_string());
        } else {
            if let Some(ref vr) = veto_reason {
                advisory.push(format!("⚠️ Windows 系統通知：{}", vr));
            }
            if !lock_succeeded {
                advisory.push("🔒 卷冊鎖定 (FSCTL_LOCK_VOLUME) 未成功：代表仍有程式、背景服務或核心句柄正佔用此磁碟區。".to_string());
            }
            if requires_elevation && !is_elevated {
                advisory.push(format!(
                    "🔐 權限提示：目前為標準權限模式{}，建議點擊「以系統管理員權限解鎖並彈出」以取得完整鎖定與 PnP 控制權。",
                    if denied_count > 0 {
                        format!("（略過 {} 個系統/提權行程）", denied_count)
                    } else {
                        String::new()
                    }
                ));
            }
            advisory.push("⚠️ 警告：Windows 尚未停止此磁碟裝置，請先解除佔用或以系統管理員重試，勿直接拔除以免資料受損！".to_string());
        }

        let message = if pnp_ejected {
            format!("外接磁碟 {letter}: 已成功完成 Windows PnP 安全退出與卸載，現在可安心拔除裝置。")
        } else if safe_to_unplug {
            format!("外接磁碟 {letter}: 雖含開機保護分區，但快取已 100% 落盤且已鎖定卸載，可安全拔除。")
        } else {
            format!(
                "外接磁碟 {letter}: 尚未完成 Windows 安全退出（{}）。請先解除佔用或以系統管理員權限重試。",
                veto_reason.as_deref().unwrap_or("仍有程式或服務佔用磁碟區")
            )
        };

        Ok(SafeEjectReport {
            success: safe_to_unplug,
            drive_letter: letter,
            disk_number,
            pnp_ejected,
            flush_succeeded,
            dismount_succeeded,
            has_system_partition,
            safe_to_unplug,
            veto_reason,
            message,
            advisory,
            lock_succeeded,
            is_elevated,
            requires_elevation,
            eject_target_pnp_id: pnp_outcome.target_pnp_id,
            veto_type: pnp_outcome.veto_type,
            veto_name: pnp_outcome.veto_name,
            blocking_processes,
        })
    }

    #[cfg(not(windows))]
    {
        Ok(SafeEjectReport {
            success: true,
            drive_letter: letter,
            disk_number: None,
            pnp_ejected: true,
            flush_succeeded: true,
            dismount_succeeded: true,
            has_system_partition: false,
            safe_to_unplug: true,
            veto_reason: None,
            message: format!("已對磁碟 {letter}: 發出卸載彈出請求。"),
            advisory: Vec::new(),
            lock_succeeded: true,
            is_elevated: false,
            requires_elevation: false,
            eject_target_pnp_id: None,
            veto_type: None,
            veto_name: None,
            blocking_processes: Vec::new(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ElevatedWorkerEnvelope {
    ok: bool,
    data: serde_json::Value,
    error: Option<String>,
}

/// 以 UAC 提權子行程執行 LockHunter 掃描、釋放句柄、終止行程或安全彈出
#[cfg(windows)]
fn invoke_elevated_worker<T: serde::de::DeserializeOwned>(
    action: &str,
    arg1: &str,
    arg2: &str,
) -> KeeperResult<T> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let exe = std::env::current_exe().map_err(|e| KeeperError::Io(e.to_string()))?;
    let scratch = tempfile::Builder::new()
        .prefix("keeper-lock-")
        .tempdir()
        .map_err(|e| KeeperError::Io(e.to_string()))?;
    let result_file = scratch.path().join("result.json");

    let safe_arg1 = arg1.replace('"', "");
    let safe_arg2 = arg2.replace('"', "");
    let params = format!(
        "{LOCKHUNTER_WORKER_ARG} \"{}\" \"{}\" \"{}\" \"{}\"",
        action,
        safe_arg1,
        safe_arg2,
        result_file.display()
    );

    let verb = to_wide(std::ffi::OsStr::new("runas"));
    let file = to_wide(exe.as_os_str());
    let params_w = to_wide(std::ffi::OsStr::new(&params));

    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params_w.as_ptr();
    info.nShow = SW_HIDE;

    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let code = unsafe { GetLastError() };
        if code == ERROR_CANCELLED {
            return Err(KeeperError::SystemError(
                "已取消系統管理員權限授權，未執行提權操作。".to_string(),
            ));
        }
        return Err(KeeperError::SystemError(format!(
            "無法以系統管理員身分啟動解鎖程序：{}",
            std::io::Error::from_raw_os_error(code as i32)
        )));
    }

    if info.hProcess.is_null() {
        return Err(KeeperError::SystemError("提權子行程未回傳有效句柄。".to_string()));
    }

    let mut exit_code: u32 = 1;
    unsafe {
        WaitForSingleObject(info.hProcess, 60_000);
        GetExitCodeProcess(info.hProcess, &mut exit_code);
        CloseHandle(info.hProcess);
    }

    let content = std::fs::read_to_string(&result_file).map_err(|_| {
        KeeperError::SystemError(format!(
            "系統管理員提權程序未產生回傳結果（結束代碼 {}）。",
            exit_code
        ))
    })?;
    let envelope: ElevatedWorkerEnvelope = serde_json::from_str(&content)
        .map_err(|e| KeeperError::SystemError(format!("解析提權程序回傳資料失敗：{e}")))?;

    if !envelope.ok {
        return Err(KeeperError::SystemError(
            envelope
                .error
                .unwrap_or_else(|| "提權操作執行失敗。".to_string()),
        ));
    }

    serde_json::from_value(envelope.data)
        .map_err(|e| KeeperError::SystemError(format!("轉換提權結果格式失敗：{e}")))
}

#[cfg(not(windows))]
fn invoke_elevated_worker<T: serde::de::DeserializeOwned>(
    _action: &str,
    _arg1: &str,
    _arg2: &str,
) -> KeeperResult<T> {
    Err(KeeperError::SystemError("提權解鎖僅支援 Windows 系統。".to_string()))
}

pub fn elevated_inspect_file_locks(path_str: &str) -> KeeperResult<LockHunterReport> {
    if is_process_elevated() {
        return inspect_file_locks(path_str);
    }
    invoke_elevated_worker("inspect", path_str, "")
}

pub fn elevated_close_process_handles(pid: u32, path_str: &str) -> KeeperResult<String> {
    if is_process_elevated() {
        return close_process_handles(pid, path_str);
    }
    invoke_elevated_worker("close_handles", &pid.to_string(), path_str)
}

pub fn elevated_kill_process(pid: u32) -> KeeperResult<String> {
    if is_process_elevated() {
        return crate::taskmgr::kill_process(pid);
    }
    invoke_elevated_worker("kill_process", &pid.to_string(), "")
}

pub fn elevated_safe_eject_drive(drive_input: &str) -> KeeperResult<SafeEjectReport> {
    if is_process_elevated() {
        return safe_eject_drive(drive_input);
    }
    invoke_elevated_worker("eject", drive_input, "")
}

/// 提權子行程進入點：執行 LockHunter / Eject 並將 JSON 結果寫入 result_file
pub fn run_lockhunter_worker(action: &str, arg1: &str, arg2: &str, result_file: &str) -> i32 {
    let envelope = match action {
        "inspect" => match inspect_file_locks(arg1) {
            Ok(rep) => ElevatedWorkerEnvelope {
                ok: true,
                data: serde_json::to_value(rep).unwrap_or(serde_json::Value::Null),
                error: None,
            },
            Err(e) => ElevatedWorkerEnvelope {
                ok: false,
                data: serde_json::Value::Null,
                error: Some(e.to_string()),
            },
        },
        "close_handles" => {
            let pid = arg1.parse::<u32>().unwrap_or(0);
            match close_process_handles(pid, arg2) {
                Ok(msg) => ElevatedWorkerEnvelope {
                    ok: true,
                    data: serde_json::Value::String(msg),
                    error: None,
                },
                Err(e) => ElevatedWorkerEnvelope {
                    ok: false,
                    data: serde_json::Value::Null,
                    error: Some(e.to_string()),
                },
            }
        }
        "kill_process" => {
            let pid = arg1.parse::<u32>().unwrap_or(0);
            match crate::taskmgr::kill_process(pid) {
                Ok(msg) => ElevatedWorkerEnvelope {
                    ok: true,
                    data: serde_json::Value::String(msg),
                    error: None,
                },
                Err(e) => ElevatedWorkerEnvelope {
                    ok: false,
                    data: serde_json::Value::Null,
                    error: Some(e.to_string()),
                },
            }
        }
        "eject" => match safe_eject_drive(arg1) {
            Ok(rep) => ElevatedWorkerEnvelope {
                ok: true,
                data: serde_json::to_value(rep).unwrap_or(serde_json::Value::Null),
                error: None,
            },
            Err(e) => ElevatedWorkerEnvelope {
                ok: false,
                data: serde_json::Value::Null,
                error: Some(e.to_string()),
            },
        },
        _ => ElevatedWorkerEnvelope {
            ok: false,
            data: serde_json::Value::Null,
            error: Some(format!("未知的提權子行程操作：{action}")),
        },
    };

    let code = if envelope.ok { 0 } else { 1 };
    if let Ok(json_str) = serde_json::to_string(&envelope) {
        let _ = std::fs::write(result_file, json_str);
    }
    code
}

/// 將頑固鎖定檔案排程於下次 Windows 重開機時由系統核心刪除（網路磁碟機不支援）
pub fn schedule_delete_on_reboot(path_str: &str) -> KeeperResult<String> {
    let path = Path::new(path_str);
    if !path.exists() {
        return Err(KeeperError::PathNotFound(path_str.to_string()));
    }

    let caps = inspect_path_capabilities(path);
    if caps.is_network_drive || !caps.supports_boot_delete {
        return Err(KeeperError::NetworkDriveRestriction(
            "網路磁碟機不支援排程於下次重開機時刪除（Windows 開機階段尚未掛載網路磁碟機）。"
                .to_string(),
        ));
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT,
        };

        let wide: Vec<u16> = std::ffi::OsStr::new(path_str)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let ok = unsafe {
            MoveFileExW(
                wide.as_ptr(),
                std::ptr::null(),
                MOVEFILE_DELAY_UNTIL_REBOOT,
            )
        };
        if ok != 0 {
            Ok(format!(
                "已將「{}」排程於下次 Windows 重新啟動時自動刪除。",
                path_str
            ))
        } else {
            Err(KeeperError::SystemError(
                "排程重開機刪除失敗，請以系統管理員身分執行本程式。".to_string(),
            ))
        }
    }

    #[cfg(not(windows))]
    {
        Err(KeeperError::SystemError(
            "重開機刪除功能僅支援 Windows 系統。".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_inspect_unlocked_temp_file() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("unlocked.txt");
        std::fs::write(&file_path, "test lockhunter").unwrap();

        let report = inspect_file_locks(&file_path.to_string_lossy()).unwrap();
        assert_eq!(report.scope, LockHunterScope::FullLocal);
        assert!(report.scanned_files_count >= 1);
    }

    #[test]
    fn test_is_drive_root() {
        assert_eq!(is_drive_root("E:"), Some('E'));
        assert_eq!(is_drive_root("E:\\"), Some('E'));
        assert_eq!(is_drive_root("e:/"), Some('E'));
        assert_eq!(is_drive_root(r"\\?\E:\"), Some('E'));
        assert_eq!(is_drive_root(r"E:\data\file.txt"), None);
    }

    #[cfg(windows)]
    #[test]
    fn test_nt_target_matcher_matches_volume_and_subpaths() {
        // 以系統磁碟（C: 或系統根目錄所在磁碟）測試 QueryDosDeviceW 與路徑比對
        let sys_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
        let root = format!("{}\\", sys_drive);
        let matcher = win_handles::NtTargetMatcher::from_path(Path::new(&root))
            .expect("SystemDrive should resolve to NT device path");
        assert!(matcher.is_drive_root);
        assert!(matcher.nt_prefix.starts_with(r"\Device\"));

        let vol_hit = matcher.match_and_format(&matcher.nt_prefix);
        assert!(vol_hit.is_some());

        let file_nt = format!(r"{}\Windows\explorer.exe", matcher.nt_prefix);
        let file_hit = matcher.match_and_format(&file_nt);
        assert_eq!(
            file_hit.as_deref(),
            Some(format!(r"{}\Windows\explorer.exe", matcher.dos_drive).as_str())
        );

        let other_nt = r"\Device\HarddiskVolume99999\other.txt";
        assert!(matcher.match_and_format(other_nt).is_none());
    }

    #[test]
    fn test_close_process_handles_guards_system_pids() {
        assert!(close_process_handles(4, ".").is_err());
        assert!(close_process_handles(0, ".").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn test_detects_and_closes_child_process_directory_lock() {
        use std::os::windows::process::CommandExt;

        let dir = tempdir().unwrap();
        let locked_dir = dir.path().join("locked_sub");
        std::fs::create_dir_all(&locked_dir).unwrap();

        // 啟動一個以 locked_dir 為工作目錄（持有目錄控制代碼）的背景 cmd 子行程
        let mut child = std::process::Command::new("cmd")
            .creation_flags(0x08000000)
            .current_dir(&locked_dir)
            .args(["/C", "ping -n 15 127.0.0.1 >nul"])
            .spawn()
            .expect("spawn cmd holder");

        let child_pid = child.id();
        std::thread::sleep(std::time::Duration::from_millis(350));

        let report = inspect_file_locks(&locked_dir.to_string_lossy()).unwrap();
        let found = report.locking_processes.iter().find(|p| p.pid == child_pid);
        assert!(
            found.is_some(),
            "Expected child PID {} holding directory handle to be detected, got: {:?}",
            child_pid,
            report.locking_processes
        );
        let lp = found.unwrap();
        assert!(lp.can_close_handles);
        assert!(!lp.locked_handles.is_empty());

        let close_res = close_process_handles(child_pid, &locked_dir.to_string_lossy());
        let _ = child.kill();
        let _ = child.wait();
        assert!(close_res.is_ok(), "Expected close_process_handles to succeed: {:?}", close_res);
    }
}
