use keeper_core::drive::{ inspect_path_capabilities, list_all_drives, DriveInfo, VolumeCapabilities };
use keeper_core::explorer::{
    delete_entry, list_directory, preview_general_entry, preview_image, DirectoryListing,
    GeneralItemPreview, ImagePreviewResult,
};
use keeper_core::lockhunter::{
    close_process_handles, elevated_close_process_handles, elevated_inspect_file_locks,
    elevated_kill_process, elevated_safe_eject_drive, inspect_file_locks, safe_eject_drive,
    schedule_delete_on_reboot, LockHunterReport,
};
use keeper_core::ops::{
    find_duplicates, inspect_system_maintenance, scan_junk_artifacts, DuplicateScanReport,
    JunkScanReport, SystemMaintenanceOverview,
};
use keeper_core::sync::{
    compare_directories, execute_sync, CompareMode, SyncComparisonReport, SyncExecutionSummary,
    SyncStrategy,
};
use keeper_core::taskmgr::{
    get_system_snapshot, kill_process, list_port_bindings, PortBindingEntry, SystemSnapshot,
};
use keeper_core::treesize::{ analyze_directory, TreeSizeReport };
use keeper_core::vhdx::{
    compact_vhdx_status, inspect_compact_environment, inspect_docker_disk_usage,
    prune_docker_data, resolve_vhdx_docker_stop, retry_vhdx_restore, start_compact_vhdx,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

fn to_api_value<T: Serialize>(res: Result<T, keeper_core::KeeperError>) -> Value {
    match res {
        Ok(data) => json!({ "ok": true, "data": data, "error": null }),
        Err(err) => json!({ "ok": false, "data": null, "error": err.to_string() }),
    }
}

/// 統一派發前端 IPC / RPC 指令至 keeper-core 引擎
pub fn dispatch_command(cmd: &str, payload: &Value) -> Value {
    match cmd {
        "get_drives" => {
            let drives: Vec<DriveInfo> = list_all_drives();
            json!({ "ok": true, "data": drives, "error": null })
        }
        "inspect_capabilities" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let caps: VolumeCapabilities = inspect_path_capabilities(Path::new(path));
            json!({ "ok": true, "data": caps, "error": null })
        }
        "list_directory" => {
            let default_dir = std::env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".to_string());
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&default_dir);
            let res: Result<DirectoryListing, _> = list_directory(path);
            to_api_value(res)
        }
        "preview_image" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let max_dimension = payload
                .get("max_dimension")
                .and_then(|v| v.as_u64())
                .unwrap_or(960) as u32;
            let force_network_load = payload
                .get("force_network_load")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let res: Result<ImagePreviewResult, _> =
                preview_image(path, max_dimension, force_network_load);
            to_api_value(res)
        }
        "preview_entry" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let force_network_load = payload
                .get("force_network_load")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let res: Result<GeneralItemPreview, _> =
                preview_general_entry(path, force_network_load);
            to_api_value(res)
        }
        "delete_entry" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let use_recycle_bin = payload
                .get("use_recycle_bin")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let confirm_permanent_on_network = payload
                .get("confirm_permanent_on_network")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            to_api_value(delete_entry(
                path,
                use_recycle_bin,
                confirm_permanent_on_network,
            ))
        }
        "analyze_treesize" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let max_depth = payload
                .get("max_depth")
                .and_then(|v| v.as_u64())
                .map(|d| d as usize);
            let res: Result<TreeSizeReport, _> = analyze_directory(path, max_depth);
            to_api_value(res)
        }
        "start_treesize_scan" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let max_depth = payload
                .get("max_depth")
                .and_then(|v| v.as_u64())
                .map(|d| d as usize);
            let scan_id = keeper_core::treesize::start_scan(path, max_depth);
            json!({ "ok": true, "data": { "scan_id": scan_id }, "error": null })
        }
        "get_treesize_progress" => {
            let scan_id = payload
                .get("scan_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let state = keeper_core::treesize::get_scan_progress(scan_id);
            json!({ "ok": true, "data": state, "error": null })
        }
        "cancel_treesize_scan" => {
            let scan_id = payload
                .get("scan_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let cancelled = keeper_core::treesize::cancel_scan(scan_id);
            json!({ "ok": true, "data": { "cancelled": cancelled }, "error": null })
        }
        "get_system_snapshot" => {
            let max_processes = payload
                .get("max_processes")
                .and_then(|v| v.as_u64())
                .unwrap_or(80) as usize;
            let snap: SystemSnapshot = get_system_snapshot(max_processes);
            json!({ "ok": true, "data": snap, "error": null })
        }
        "kill_process" => {
            let pid = payload.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            to_api_value(kill_process(pid))
        }
        "list_ports" => {
            let res: Result<Vec<PortBindingEntry>, _> = list_port_bindings();
            to_api_value(res)
        }
        "inspect_locks" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let res: Result<LockHunterReport, _> = inspect_file_locks(path);
            to_api_value(res)
        }
        "elevated_inspect_locks" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let res: Result<LockHunterReport, _> = elevated_inspect_file_locks(path);
            to_api_value(res)
        }
        "close_lock_handles" => {
            let pid = payload.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            to_api_value(close_process_handles(pid, path))
        }
        "elevated_close_handles" => {
            let pid = payload.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            to_api_value(elevated_close_process_handles(pid, path))
        }
        "elevated_kill_process" => {
            let pid = payload.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            to_api_value(elevated_kill_process(pid))
        }
        "schedule_boot_delete" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            to_api_value(schedule_delete_on_reboot(path))
        }
        "eject_drive" => {
            let drive = payload
                .get("drive")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            to_api_value(safe_eject_drive(drive))
        }
        "elevated_eject_drive" => {
            let drive = payload
                .get("drive")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            to_api_value(elevated_safe_eject_drive(drive))
        }
        "compare_sync" => {
            let left = payload
                .get("left_path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let right = payload
                .get("right_path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let compare_mode = match payload
                .get("compare_mode")
                .and_then(|v| v.as_str())
                .unwrap_or("time_and_size")
            {
                "blake3_hash" => CompareMode::Blake3Hash,
                _ => CompareMode::TimeAndSize,
            };
            let strategy = match payload
                .get("strategy")
                .and_then(|v| v.as_str())
                .unwrap_or("mirror")
            {
                "update" => SyncStrategy::Update,
                "two_way" => SyncStrategy::TwoWay,
                _ => SyncStrategy::Mirror,
            };
            let res: Result<SyncComparisonReport, _> =
                compare_directories(left, right, compare_mode, strategy);
            to_api_value(res)
        }
        "execute_sync" => {
            let left = payload
                .get("left_path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let right = payload
                .get("right_path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let compare_mode = match payload
                .get("compare_mode")
                .and_then(|v| v.as_str())
                .unwrap_or("time_and_size")
            {
                "blake3_hash" => CompareMode::Blake3Hash,
                _ => CompareMode::TimeAndSize,
            };
            let strategy = match payload
                .get("strategy")
                .and_then(|v| v.as_str())
                .unwrap_or("mirror")
            {
                "update" => SyncStrategy::Update,
                "two_way" => SyncStrategy::TwoWay,
                _ => SyncStrategy::Mirror,
            };
            let dry_run = payload
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let res: Result<SyncExecutionSummary, _> =
                execute_sync(left, right, compare_mode, strategy, dry_run);
            to_api_value(res)
        }
        "find_duplicates" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let res: Result<DuplicateScanReport, _> = find_duplicates(path);
            to_api_value(res)
        }
        "scan_junk" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let res: Result<JunkScanReport, _> = scan_junk_artifacts(path);
            to_api_value(res)
        }
        "inspect_maintenance" => {
            let overview: SystemMaintenanceOverview = inspect_system_maintenance();
            json!({ "ok": true, "data": overview, "error": null })
        }
        "compact_vhdx" => {
            let path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            to_api_value(start_compact_vhdx(path))
        }
        "compact_vhdx_status" => {
            json!({ "ok": true, "data": compact_vhdx_status(), "error": null })
        }
        "inspect_compact_environment" => to_api_value(inspect_compact_environment()),
        "retry_vhdx_restore" => to_api_value(retry_vhdx_restore()),
        "resolve_vhdx_docker_stop" => {
            let action = payload
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            to_api_value(resolve_vhdx_docker_stop(action))
        }
        "inspect_docker_disk_usage" => to_api_value(inspect_docker_disk_usage()),
        "prune_docker_data" => {
            let mode = payload
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            to_api_value(prune_docker_data(mode))
        }
        _ => json!({
            "ok": false,
            "data": null,
            "error": format!("未知的指令: {}", cmd)
        }),
    }
}
