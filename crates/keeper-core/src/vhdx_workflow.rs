use crate::vhdx::validate_compact_path;
#[cfg(windows)]
use crate::vhdx::{ensure_not_in_use, run_elevated_worker};
use crate::{KeeperError, KeeperResult};
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, MutexGuard};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VhdxCompactState {
    Idle,
    Running,
    WaitingForDockerStop,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Pending,
    Running,
    Waiting,
    Succeeded,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerStopAction {
    CheckStopped,
    WaitStop,
    RetryStop,
    Cancel,
}

impl DockerStopAction {
    fn parse(raw: &str) -> KeeperResult<Self> {
        match raw.trim() {
            "check_stopped" => Ok(Self::CheckStopped),
            "wait_stop" => Ok(Self::WaitStop),
            "retry_stop" => Ok(Self::RetryStop),
            "cancel" => Ok(Self::Cancel),
            _ => Err(KeeperError::SystemError(format!(
                "無效的 Docker 關閉處理動作：{raw}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactStep {
    pub id: String,
    pub state: StepState,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactEnvironment {
    pub docker_running: bool,
    #[serde(default)]
    pub docker_available: bool,
    #[serde(default)]
    pub wsl_available: bool,
    pub wsl_distributions: Vec<String>,
    #[serde(skip)]
    docker_exe: Option<std::path::PathBuf>,
    #[serde(skip)]
    docker_cli: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DockerDiskUsageItem {
    pub resource_type: String,
    pub total_count: String,
    pub active_count: String,
    pub size: String,
    pub reclaimable: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DockerDiskUsageReport {
    pub items: Vec<DockerDiskUsageItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DockerPruneResult {
    pub mode: String,
    pub reclaimed_summary: String,
    pub raw_output: String,
    pub updated_report: Option<DockerDiskUsageReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VhdxCompactStatus {
    pub state: VhdxCompactState,
    pub path: String,
    pub size_before_bytes: u64,
    pub size_after_bytes: Option<u64>,
    pub message: String,
    pub steps: Vec<CompactStep>,
    pub progress_percent: Option<u8>,
    pub compact_completed: bool,
    pub recovery_required: bool,
    pub environment: CompactEnvironment,
}

struct Job {
    status: VhdxCompactStatus,
    restore_wsl: Vec<String>,
    restore_docker: bool,
}

static JOB: Mutex<Option<Job>> = Mutex::new(None);

fn lock_job() -> MutexGuard<'static, Option<Job>> {
    JOB.lock().unwrap_or_else(|e| e.into_inner())
}

fn initial_status(path: &str, size: u64) -> VhdxCompactStatus {
    VhdxCompactStatus {
        state: VhdxCompactState::Running,
        path: path.to_string(),
        size_before_bytes: size,
        size_after_bytes: None,
        message: String::new(),
        steps: [
            "inspect",
            "stop_docker",
            "stop_wsl",
            "compact",
            "start_wsl",
            "start_docker",
        ]
        .into_iter()
        .map(|id| CompactStep {
            id: id.into(),
            state: StepState::Pending,
            message: String::new(),
        })
        .collect(),
        progress_percent: None,
        compact_completed: false,
        recovery_required: false,
        environment: CompactEnvironment::default(),
    }
}

pub fn compact_vhdx_status() -> VhdxCompactStatus {
    lock_job()
        .as_ref()
        .map(|j| j.status.clone())
        .unwrap_or_else(|| {
            let mut status = initial_status("", 0);
            status.state = VhdxCompactState::Idle;
            status
        })
}

pub fn inspect_compact_environment() -> KeeperResult<CompactEnvironment> {
    NativeEnvironment
        .inspect()
        .map_err(KeeperError::SystemError)
}

pub fn start_compact_vhdx(path: &str) -> KeeperResult<VhdxCompactStatus> {
    let size = validate_compact_path(path)?;
    let status = initial_status(path, size);
    {
        let mut job = lock_job();
        if job.as_ref().is_some_and(|j| {
            j.status.state == VhdxCompactState::Running
                || j.status.state == VhdxCompactState::WaitingForDockerStop
                || j.status.recovery_required
        }) {
            return Err(KeeperError::SystemError(
                "請先等待目前作業完成並復原環境，再開始新的壓縮。".into(),
            ));
        }
        *job = Some(Job {
            status: status.clone(),
            restore_wsl: Vec::new(),
            restore_docker: false,
        });
    }
    std::thread::spawn(|| {
        let mut job = Job {
            status: compact_vhdx_status(),
            restore_wsl: Vec::new(),
            restore_docker: false,
        };
        run_workflow(&mut job, &NativeEnvironment, publish);
        publish(&job);
    });
    Ok(status)
}

pub fn resolve_vhdx_docker_stop(action_str: &str) -> KeeperResult<VhdxCompactStatus> {
    let action = DockerStopAction::parse(action_str)?;
    let mut resume = {
        let mut guard = lock_job();
        let job = guard
            .as_mut()
            .ok_or_else(|| {
                KeeperError::SystemError("目前沒有等待關閉 Docker Desktop 的壓縮作業。".into())
            })?;
        if job.status.state != VhdxCompactState::WaitingForDockerStop {
            return Err(KeeperError::SystemError(
                "目前沒有等待關閉 Docker Desktop 的壓縮作業。".into(),
            ));
        }
        job.status.state = VhdxCompactState::Running;
        job.status.message.clear();
        Job {
            status: job.status.clone(),
            restore_wsl: job.restore_wsl.clone(),
            restore_docker: job.restore_docker,
        }
    };
    let status = resume.status.clone();
    std::thread::spawn(move || {
        run_docker_stop_resolution(&mut resume, action, &NativeEnvironment, &publish);
        publish(&resume);
    });
    Ok(status)
}

pub fn retry_vhdx_restore() -> KeeperResult<VhdxCompactStatus> {
    let mut retry = {
        let mut guard = lock_job();
        let job = guard
            .as_mut()
            .ok_or_else(|| KeeperError::SystemError("沒有需要復原的壓縮作業。".into()))?;
        if job.status.state == VhdxCompactState::Running || !job.status.recovery_required {
            return Err(KeeperError::SystemError("沒有需要復原的壓縮作業。".into()));
        }
        job.status.state = VhdxCompactState::Running;
        Job {
            status: job.status.clone(),
            restore_wsl: job.restore_wsl.clone(),
            restore_docker: job.restore_docker,
        }
    };
    let status = retry.status.clone();
    std::thread::spawn(move || {
        restore_environment(&mut retry, &NativeEnvironment, &publish);
        finish(&mut retry);
        publish(&retry);
    });
    Ok(status)
}

fn publish(job: &Job) {
    *lock_job() = Some(Job {
        status: job.status.clone(),
        restore_wsl: job.restore_wsl.clone(),
        restore_docker: job.restore_docker,
    });
}

trait Environment {
    fn inspect(&self) -> Result<CompactEnvironment, String>;
    fn is_docker_running(&self) -> bool;
    fn stop_docker(&self, environment: &CompactEnvironment) -> Result<(), String>;
    fn wait_for_docker_stop(&self, timeout: std::time::Duration) -> Result<(), String>;
    fn stop_wsl(&self) -> Result<(), String>;
    fn compact(&self, path: &str, progress: &dyn Fn(u8)) -> Result<(), String>;
    fn start_wsl(&self, distribution: &str) -> Result<(), String>;
    fn start_docker(&self, environment: &CompactEnvironment) -> Result<(), String>;
}

fn step(job: &mut Job, id: &str, state: StepState, message: String) {
    let step = job
        .status
        .steps
        .iter_mut()
        .find(|s| s.id == id)
        .expect("known workflow step");
    step.state = state;
    step.message = message;
}

fn run_step(
    job: &mut Job,
    id: &str,
    publish: &impl Fn(&Job),
    action: impl FnOnce() -> Result<(), String>,
) -> bool {
    step(job, id, StepState::Running, String::new());
    publish(job);
    match action() {
        Ok(()) => {
            step(job, id, StepState::Succeeded, String::new());
            true
        }
        Err(error) => {
            step(job, id, StepState::Failed, error);
            false
        }
    }
}

fn pause_for_docker_stop(job: &mut Job, message: String, publish: &impl Fn(&Job)) {
    step(job, "stop_docker", StepState::Waiting, message.clone());
    job.status.message = message;
    job.status.state = VhdxCompactState::WaitingForDockerStop;
    publish(job);
}

fn continue_after_docker_stop(
    job: &mut Job,
    environment: &impl Environment,
    publish: &impl Fn(&Job),
) {
    let snapshot = job.status.environment.clone();
    let mut ready = true;
    if !snapshot.wsl_available {
        step(
            job,
            "stop_wsl",
            StepState::Skipped,
            "找不到 WSL 或尚未啟用，已略過停止，完成後也不會啟動。".into(),
        );
    } else if snapshot.wsl_distributions.is_empty() && !snapshot.docker_running {
        step(job, "stop_wsl", StepState::Skipped, String::new());
    } else {
        // Capture before Docker stops: its shutdown may also stop user distributions.
        ready = run_step(job, "stop_wsl", publish, || environment.stop_wsl());
    }
    if ready {
        let path = job.status.path.clone();
        ready = run_step(job, "compact", publish, || {
            environment.compact(&path, &|percent| {
                if let Some(job) = lock_job().as_mut() {
                    job.status.progress_percent = Some(percent);
                }
            })
        });
        job.status.compact_completed = ready;
        if ready {
            job.status.progress_percent = Some(100);
            match std::fs::metadata(&path) {
                Ok(metadata) => job.status.size_after_bytes = Some(metadata.len()),
                Err(error) => step(job, "compact", StepState::Failed, error.to_string()),
            }
        }
    }
    restore_environment(job, environment, publish);
    finish(job);
}

fn run_docker_stop_resolution(
    job: &mut Job,
    action: DockerStopAction,
    environment: &impl Environment,
    publish: &impl Fn(&Job),
) {
    match action {
        DockerStopAction::CheckStopped => {
            step(job, "stop_docker", StepState::Running, String::new());
            publish(job);
            if !environment.is_docker_running() {
                step(job, "stop_docker", StepState::Succeeded, String::new());
                continue_after_docker_stop(job, environment, publish);
            } else {
                pause_for_docker_stop(
                    job,
                    "偵測到 Docker Desktop 仍在執行。請等待關閉完成或手動退出後再試。".into(),
                    publish,
                );
            }
        }
        DockerStopAction::WaitStop => {
            step(job, "stop_docker", StepState::Running, String::new());
            publish(job);
            match environment.wait_for_docker_stop(std::time::Duration::from_secs(60)) {
                Ok(()) => {
                    step(job, "stop_docker", StepState::Succeeded, String::new());
                    continue_after_docker_stop(job, environment, publish);
                }
                Err(error) => pause_for_docker_stop(job, error, publish),
            }
        }
        DockerStopAction::RetryStop => {
            step(job, "stop_docker", StepState::Running, String::new());
            publish(job);
            let snapshot = job.status.environment.clone();
            match environment.stop_docker(&snapshot) {
                Ok(()) => {
                    step(job, "stop_docker", StepState::Succeeded, String::new());
                    continue_after_docker_stop(job, environment, publish);
                }
                Err(error) => pause_for_docker_stop(job, error, publish),
            }
        }
        DockerStopAction::Cancel => {
            step(
                job,
                "stop_docker",
                StepState::Failed,
                "使用者已取消等待 Docker Desktop 關閉。".into(),
            );
            restore_environment(job, environment, publish);
            finish(job);
        }
    }
}

fn run_workflow(job: &mut Job, environment: &impl Environment, publish: impl Fn(&Job)) {
    step(job, "inspect", StepState::Running, String::new());
    publish(job);
    let snapshot = match environment.inspect() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            step(job, "inspect", StepState::Failed, error);
            finish(job);
            return;
        }
    };
    job.status.environment = snapshot.clone();
    step(job, "inspect", StepState::Succeeded, String::new());
    job.restore_wsl = snapshot
        .wsl_distributions
        .iter()
        .filter(|name| !is_docker_distribution(name))
        .cloned()
        .collect();
    if snapshot.docker_running && snapshot.docker_available {
        // A failed stop can still partially shut down the environment.
        job.restore_docker = true;
        step(job, "stop_docker", StepState::Running, String::new());
        publish(job);
        match environment.stop_docker(&snapshot) {
            Ok(()) => step(job, "stop_docker", StepState::Succeeded, String::new()),
            Err(error) => {
                pause_for_docker_stop(job, error, &publish);
                return;
            }
        }
    } else if snapshot.docker_running {
        step(
            job,
            "stop_docker",
            StepState::Skipped,
            "找不到 Docker Desktop 執行檔或指令工具，已略過停止，完成後也不會重新啟動。".into(),
        );
    } else {
        step(job, "stop_docker", StepState::Skipped, String::new());
    }
    continue_after_docker_stop(job, environment, &publish);
}

fn parse_docker_df_json_lines(output: &str) -> KeeperResult<DockerDiskUsageReport> {
    let mut items = Vec::new();
    for line in output.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let val: serde_json::Value = serde_json::from_str(line)
            .map_err(|e| KeeperError::SystemError(format!("解析 Docker 空間用量失敗：{e}")))?;
        let str_field = |key: &str| {
            val.get(key)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string()
        };
        items.push(DockerDiskUsageItem {
            resource_type: str_field("Type"),
            total_count: str_field("TotalCount"),
            active_count: str_field("Active"),
            size: str_field("Size"),
            reclaimable: str_field("Reclaimable"),
        });
    }
    Ok(DockerDiskUsageReport { items })
}

fn extract_reclaimed_summary(output: &str) -> Option<String> {
    for line in output.lines().rev() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(pos) = lower.find("total reclaimed space:") {
            let after = trimmed[pos + "total reclaimed space:".len()..].trim();
            if !after.is_empty() {
                return Some(after.to_string());
            }
        }
        if lower.starts_with("total:") {
            let after = trimmed["total:".len()..].trim();
            if !after.is_empty() {
                return Some(after.to_string());
            }
        }
    }
    None
}

fn parse_docker_size_bytes(raw: &str) -> Option<u64> {
    let token = raw.split('(').next()?.trim();
    if token.is_empty() {
        return None;
    }
    let idx = token
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(token.len());
    let num: f64 = token[..idx].trim().parse().ok()?;
    let unit = token[idx..].trim().to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "" | "b" | "bytes" => 1.0,
        "kb" | "k" => 1_000.0,
        "mb" | "m" => 1_000_000.0,
        "gb" | "g" => 1_000_000_000.0,
        "tb" | "t" => 1_000_000_000_000.0,
        "kib" | "ki" => 1024.0,
        "mib" | "mi" => 1024.0 * 1024.0,
        "gib" | "gi" => 1024.0 * 1024.0 * 1024.0,
        "tib" | "ti" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((num * mult).round().max(0.0) as u64)
}

fn report_total_size_bytes(report: &DockerDiskUsageReport) -> u64 {
    report
        .items
        .iter()
        .filter_map(|item| parse_docker_size_bytes(&item.size))
        .sum()
}

fn format_docker_size_decimal(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    if bytes == 0 {
        return "0B".to_string();
    }
    let mut val = bytes as f64;
    let mut unit_idx = 0usize;
    while val >= 1000.0 && unit_idx + 1 < UNITS.len() {
        val /= 1000.0;
        unit_idx += 1;
    }
    if unit_idx == 0 || val >= 100.0 {
        format!("{val:.0} {}", UNITS[unit_idx])
    } else if val >= 10.0 {
        format!("{val:.1} {}", UNITS[unit_idx])
    } else {
        format!("{val:.2} {}", UNITS[unit_idx])
    }
}

fn resolve_reclaimed_summary(
    raw_output: &str,
    before: Option<&DockerDiskUsageReport>,
    after: Option<&DockerDiskUsageReport>,
) -> String {
    let parsed = extract_reclaimed_summary(raw_output);
    if let Some(ref s) = parsed {
        if parse_docker_size_bytes(s).unwrap_or(0) > 0 {
            return s.clone();
        }
    }
    let delta = before
        .zip(after)
        .map(|(b, a)| report_total_size_bytes(b).saturating_sub(report_total_size_bytes(a)))
        .unwrap_or(0);
    if delta > 0 {
        return format_docker_size_decimal(delta);
    }
    parsed.unwrap_or_else(|| "0B".to_string())
}

pub fn inspect_docker_disk_usage() -> KeeperResult<DockerDiskUsageReport> {
    #[cfg(windows)]
    {
        windows::inspect_docker_disk_usage_native()
    }
    #[cfg(not(windows))]
    {
        inspect_docker_disk_usage_native()
    }
}

pub fn prune_docker_data(mode: &str) -> KeeperResult<DockerPruneResult> {
    if lock_job().as_ref().is_some_and(|j| {
        j.status.state == VhdxCompactState::Running
            || j.status.state == VhdxCompactState::WaitingForDockerStop
    }) {
        return Err(KeeperError::SystemError(
            "虛擬磁碟壓縮進行中，請等待完成後再清理 Docker 空間。".into(),
        ));
    }
    let args: &[&str] = match mode.trim() {
        "builder" => &["--host", "npipe:////./pipe/docker_engine", "builder", "prune", "-af"],
        "system" => &["--host", "npipe:////./pipe/docker_engine", "system", "prune", "-f"],
        "system_all" => &["--host", "npipe:////./pipe/docker_engine", "system", "prune", "-af"],
        _ => {
            return Err(KeeperError::SystemError(format!(
                "不支援的 Docker 清理模式：{mode}"
            )));
        }
    };
    #[cfg(windows)]
    {
        windows::prune_docker_data_native(mode.trim(), args)
    }
    #[cfg(not(windows))]
    {
        prune_docker_data_native(mode.trim(), args)
    }
}

fn restore_environment(job: &mut Job, environment: &impl Environment, publish: &impl Fn(&Job)) {
    if job.restore_wsl.is_empty() {
        if job
            .status
            .steps
            .iter()
            .find(|s| s.id == "start_wsl")
            .is_some_and(|s| s.state != StepState::Succeeded)
        {
            let note = if job.status.environment.docker_running
                && job
                    .status
                    .environment
                    .wsl_distributions
                    .iter()
                    .any(|n| is_docker_distribution(n))
            {
                "Docker 內部 WSL 發行版將由 Docker Desktop 自動啟動，無需單獨啟動。".into()
            } else {
                String::new()
            };
            step(job, "start_wsl", StepState::Skipped, note);
        }
    } else {
        let mut failed = Vec::new();
        let distributions = job.restore_wsl.clone();
        run_step(job, "start_wsl", publish, || {
            for distribution in &distributions {
                if let Err(error) = environment.start_wsl(distribution) {
                    failed.push((distribution.clone(), error));
                }
            }
            if failed.is_empty() {
                Ok(())
            } else {
                Err(failed
                    .iter()
                    .map(|(name, error)| format!("{name}: {error}"))
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
        });
        job.restore_wsl = failed.into_iter().map(|(name, _)| name).collect();
    }
    if job.restore_docker {
        let snapshot = job.status.environment.clone();
        if run_step(job, "start_docker", publish, || {
            environment.start_docker(&snapshot)
        }) {
            job.restore_docker = false;
        }
    } else if job
        .status
        .steps
        .iter()
        .find(|s| s.id == "start_docker")
        .is_some_and(|s| s.state != StepState::Succeeded)
    {
        step(job, "start_docker", StepState::Skipped, String::new());
    }
    job.status.recovery_required = !job.restore_wsl.is_empty() || job.restore_docker;
}

fn finish(job: &mut Job) {
    for step in &mut job.status.steps {
        if step.state == StepState::Pending {
            step.state = StepState::Skipped;
        }
    }
    let errors = job
        .status
        .steps
        .iter()
        .filter(|s| s.state == StepState::Failed)
        .map(|s| s.message.clone())
        .collect::<Vec<_>>();
    job.status.message = errors.join("\n");
    job.status.state =
        if job.status.compact_completed && errors.is_empty() && !job.status.recovery_required {
            VhdxCompactState::Succeeded
        } else {
            VhdxCompactState::Failed
        };
}

fn is_docker_distribution(name: &str) -> bool {
    name.eq_ignore_ascii_case("docker-desktop") || name.eq_ignore_ascii_case("docker-desktop-data")
}

struct NativeEnvironment;

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn decode(bytes: &[u8]) -> String {
        if bytes.starts_with(&[0xff, 0xfe]) || bytes.get(1) == Some(&0) {
            let bytes = bytes.strip_prefix(&[0xff, 0xfe]).unwrap_or(bytes);
            String::from_utf16_lossy(
                &bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| u16::from_le_bytes(*b))
                    .collect::<Vec<_>>(),
            )
        } else {
            String::from_utf8_lossy(bytes).into_owned()
        }
    }

    fn run(exe: &Path, args: &[&str], seconds: u64) -> Result<String, String> {
        let stdout = tempfile::tempfile().map_err(|e| e.to_string())?;
        let stderr = tempfile::tempfile().map_err(|e| e.to_string())?;
        let mut child = Command::new(exe)
            .args(args)
            .creation_flags(0x08000000)
            .stdin(Stdio::null())
            .stdout(stdout.try_clone().map_err(|e| e.to_string())?)
            .stderr(stderr.try_clone().map_err(|e| e.to_string())?)
            .spawn()
            .map_err(|e| format!("{}: {e}", exe.display()))?;
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                break status;
            }
            if started.elapsed() > Duration::from_secs(seconds) {
                child.kill().map_err(|e| e.to_string())?;
                child.wait().map_err(|e| e.to_string())?;
                return Err(format!("指令逾時：{} {}", exe.display(), args.join(" ")));
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        use std::io::{Read, Seek, SeekFrom};
        fn read(mut file: std::fs::File) -> Result<String, String> {
            file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            Ok(decode(&bytes))
        }
        let out = read(stdout)?;
        let err = read(stderr)?;
        if status.success() {
            Ok(out)
        } else {
            Err(format!(
                "{} {} ({status}): {out} {err}",
                exe.display(),
                args.join(" ")
            ))
        }
    }

    fn wsl_exe() -> PathBuf {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
            .join("System32")
            .join("wsl.exe")
    }

    fn running_distributions() -> Result<Vec<String>, String> {
        let exe = wsl_exe();
        if !exe.is_file() {
            return Ok(Vec::new());
        }
        Ok(run(&exe, &["--list", "--running", "--quiet"], 30)?
            .lines()
            .map(|s| s.trim().trim_start_matches('\u{feff}').to_string())
            .filter(|s| !s.is_empty())
            .collect())
    }

    fn docker_processes() -> Vec<Option<PathBuf>> {
        let mut system = sysinfo::System::new();
        system.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        system
            .processes()
            .values()
            .filter(|p| {
                p.name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("Docker Desktop.exe")
                    || p.name()
                        .to_string_lossy()
                        .eq_ignore_ascii_case("com.docker.backend.exe")
            })
            .map(|p| p.exe().map(Path::to_path_buf))
            .collect()
    }

    fn docker_install_pair(root_dir: &Path) -> Option<(PathBuf, PathBuf)> {
        let exe = root_dir.join("Docker Desktop.exe");
        let cli = root_dir.join("resources").join("bin").join("docker.exe");
        if exe.is_file() && cli.is_file() {
            Some((exe, cli))
        } else {
            None
        }
    }

    fn find_docker_install(
        process_paths: &[PathBuf],
        fallback_dirs: &[PathBuf],
    ) -> Option<(PathBuf, PathBuf)> {
        for proc_path in process_paths {
            for dir in proc_path.ancestors().skip(1).take(4) {
                if let Some(pair) = docker_install_pair(dir) {
                    return Some(pair);
                }
            }
        }
        for dir in fallback_dirs {
            if let Some(pair) = docker_install_pair(dir) {
                return Some(pair);
            }
        }
        None
    }

    fn default_docker_fallback_dirs() -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        for env_key in ["ProgramFiles", "ProgramW6432"] {
            if let Some(base) = std::env::var_os(env_key) {
                dirs.push(PathBuf::from(base).join("Docker").join("Docker"));
            }
        }
        dirs.push(PathBuf::from(r"C:\Program Files\Docker\Docker"));
        dirs
    }

    fn docker_cli(snapshot: &CompactEnvironment) -> Result<PathBuf, String> {
        snapshot
            .docker_cli
            .clone()
            .filter(|path| path.is_file())
            .or_else(|| {
                snapshot
                    .docker_exe
                    .as_ref()
                    .and_then(|exe| exe.parent())
                    .map(|dir| dir.join("resources").join("bin").join("docker.exe"))
                    .filter(|path| path.is_file())
            })
            .ok_or_else(|| "找不到 Docker Desktop 指令工具，請確認安裝完整。".into())
    }

    impl Environment for NativeEnvironment {
        fn inspect(&self) -> Result<CompactEnvironment, String> {
            let processes = docker_processes();
            let running = !processes.is_empty();
            let (docker_available, docker_exe, docker_cli) = if running {
                let process_paths: Vec<PathBuf> = processes.into_iter().flatten().collect();
                match find_docker_install(&process_paths, &default_docker_fallback_dirs()) {
                    Some((exe, cli)) => (true, Some(exe), Some(cli)),
                    None => (false, None, None),
                }
            } else {
                (false, None, None)
            };
            let (wsl_available, wsl_distributions) = if !wsl_exe().is_file() {
                (false, Vec::new())
            } else {
                match running_distributions() {
                    Ok(list) => (true, list),
                    Err(_) => (false, Vec::new()),
                }
            };
            Ok(CompactEnvironment {
                docker_running: running,
                docker_available,
                docker_exe,
                docker_cli,
                wsl_available,
                wsl_distributions,
            })
        }

        fn is_docker_running(&self) -> bool {
            !docker_processes().is_empty()
        }

        fn wait_for_docker_stop(&self, timeout: Duration) -> Result<(), String> {
            let started = Instant::now();
            while !docker_processes().is_empty() {
                if started.elapsed() >= timeout {
                    return Err(
                        "Docker Desktop 仍在執行。請等待關閉完成，或手動結束後點擊「我已關閉，檢查並繼續」。"
                            .into(),
                    );
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            Ok(())
        }

        fn stop_docker(&self, snapshot: &CompactEnvironment) -> Result<(), String> {
            let cli = docker_cli(snapshot)?;
            if let Err(e) = run(&cli, &["desktop", "stop", "--timeout", "120"], 135) {
                if docker_processes().is_empty() {
                    return Ok(());
                }
                return Err(format!("無法正常結束 Docker Desktop；請確認版本支援 docker desktop stop，或結束後在精靈重試：{e}"));
            }
            self.wait_for_docker_stop(Duration::from_secs(30))
        }

        fn stop_wsl(&self) -> Result<(), String> {
            let exe = wsl_exe();
            if !exe.is_file() {
                return Ok(());
            }
            run(&exe, &["--shutdown"], 60)?;
            if !running_distributions()?.is_empty() {
                return Err("WSL 仍在執行，已中止壓縮。".into());
            }
            Ok(())
        }

        fn compact(&self, path: &str, progress: &dyn Fn(u8)) -> Result<(), String> {
            ensure_not_in_use(Path::new(path)).map_err(|e| e.to_string())?;
            run_elevated_worker(path, progress)
        }

        fn start_wsl(&self, distribution: &str) -> Result<(), String> {
            run(
                &wsl_exe(),
                &["--distribution", distribution, "--exec", "/bin/true"],
                60,
            )?;
            if !running_distributions()?
                .iter()
                .any(|name| name == distribution)
            {
                return Err("WSL 啟動後未偵測到執行中的發行版。".into());
            }
            Ok(())
        }

        fn start_docker(&self, snapshot: &CompactEnvironment) -> Result<(), String> {
            let cli = docker_cli(snapshot)?;
            if docker_processes().is_empty() {
                let exe = snapshot.docker_exe.as_ref().ok_or_else(|| {
                    "找不到 Docker Desktop 執行檔，無法安全復原環境。".to_string()
                })?;
                Command::new(exe)
                    .creation_flags(0x08000000)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| e.to_string())?;
            }
            let started = Instant::now();
            loop {
                match run(
                    &cli,
                    &[
                        "--host",
                        "npipe:////./pipe/docker_engine",
                        "info",
                        "--format",
                        "{{.ServerVersion}}",
                    ],
                    10,
                ) {
                    Ok(_) => return Ok(()),
                    Err(error) if started.elapsed() > Duration::from_secs(120) => {
                        return Err(format!("Docker Desktop 尚未就緒：{error}"))
                    }
                    Err(_) => std::thread::sleep(Duration::from_secs(2)),
                }
            }
        }
    }

    fn resolve_running_docker_cli() -> Result<PathBuf, String> {
        let processes = docker_processes();
        if processes.is_empty() {
            return Err(
                "Docker Desktop 尚未執行，請先啟動 Docker Desktop 後再檢查或清理空間。".into(),
            );
        }
        let process_paths: Vec<PathBuf> = processes.into_iter().flatten().collect();
        find_docker_install(&process_paths, &default_docker_fallback_dirs())
            .map(|(_, cli)| cli)
            .ok_or_else(|| "找不到 Docker Desktop 指令工具，請確認安裝完整。".into())
    }

    pub(super) fn inspect_docker_disk_usage_native() -> KeeperResult<DockerDiskUsageReport> {
        let cli = resolve_running_docker_cli().map_err(KeeperError::SystemError)?;
        let out = run(
            &cli,
            &[
                "--host",
                "npipe:////./pipe/docker_engine",
                "system",
                "df",
                "--format",
                "{{json .}}",
            ],
            30,
        )
        .map_err(KeeperError::SystemError)?;
        parse_docker_df_json_lines(&out)
    }

    pub(super) fn prune_docker_data_native(
        mode: &str,
        args: &[&str],
    ) -> KeeperResult<DockerPruneResult> {
        let cli = resolve_running_docker_cli().map_err(KeeperError::SystemError)?;
        let before = inspect_docker_disk_usage_native().ok();
        let out = run(&cli, args, 300).map_err(KeeperError::SystemError)?;
        let after = inspect_docker_disk_usage_native().ok();
        let reclaimed_summary =
            resolve_reclaimed_summary(&out, before.as_ref(), after.as_ref());
        Ok(DockerPruneResult {
            mode: mode.to_string(),
            reclaimed_summary,
            raw_output: out.trim().to_string(),
            updated_report: after,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::{decode, find_docker_install};
        #[test]
        fn decodes_wsl_unicode_output() {
            let text = "Ubuntu\r\n\u{6e2c}\u{8a66}\r\n";
            let bytes = text
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>();
            assert_eq!(decode(&bytes), text);
            assert_eq!(decode(b"Ubuntu\n"), "Ubuntu\n");
        }

        #[test]
        fn resolves_docker_install_from_nested_process_paths() {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("Docker").join("Docker");
            let frontend = root.join("frontend");
            let resources = root.join("resources");
            let bin = resources.join("bin");
            std::fs::create_dir_all(&frontend).unwrap();
            std::fs::create_dir_all(&bin).unwrap();
            let root_exe = root.join("Docker Desktop.exe");
            let frontend_exe = frontend.join("Docker Desktop.exe");
            let backend_exe = resources.join("com.docker.backend.exe");
            let cli_exe = bin.join("docker.exe");
            std::fs::write(&root_exe, b"").unwrap();
            std::fs::write(&frontend_exe, b"").unwrap();
            std::fs::write(&backend_exe, b"").unwrap();
            std::fs::write(&cli_exe, b"").unwrap();

            assert_eq!(
                find_docker_install(std::slice::from_ref(&frontend_exe), &[]),
                Some((root_exe.clone(), cli_exe.clone()))
            );
            assert_eq!(
                find_docker_install(std::slice::from_ref(&backend_exe), &[]),
                Some((root_exe.clone(), cli_exe.clone()))
            );
            assert_eq!(
                find_docker_install(&[], std::slice::from_ref(&root)),
                Some((root_exe, cli_exe.clone()))
            );

            std::fs::remove_file(&cli_exe).unwrap();
            assert_eq!(find_docker_install(&[frontend_exe], &[root]), None);
        }
    }
}

#[cfg(not(windows))]
fn inspect_docker_disk_usage_native() -> KeeperResult<DockerDiskUsageReport> {
    Err(KeeperError::SystemError(
        "Docker Desktop 空間檢查與清理僅支援 Windows 系統。".into(),
    ))
}

#[cfg(not(windows))]
fn prune_docker_data_native(_mode: &str, _args: &[&str]) -> KeeperResult<DockerPruneResult> {
    Err(KeeperError::SystemError(
        "Docker Desktop 空間檢查與清理僅支援 Windows 系統。".into(),
    ))
}

#[cfg(not(windows))]
impl Environment for NativeEnvironment {
    fn inspect(&self) -> Result<CompactEnvironment, String> {
        Err("虛擬磁碟壓縮僅支援 Windows 系統。".into())
    }
    fn is_docker_running(&self) -> bool {
        false
    }
    fn stop_docker(&self, _: &CompactEnvironment) -> Result<(), String> {
        self.inspect().map(|_| ())
    }
    fn wait_for_docker_stop(&self, _: std::time::Duration) -> Result<(), String> {
        self.inspect().map(|_| ())
    }
    fn stop_wsl(&self) -> Result<(), String> {
        self.inspect().map(|_| ())
    }
    fn compact(&self, _: &str, _: &dyn Fn(u8)) -> Result<(), String> {
        self.inspect().map(|_| ())
    }
    fn start_wsl(&self, _: &str) -> Result<(), String> {
        self.inspect().map(|_| ())
    }
    fn start_docker(&self, _: &CompactEnvironment) -> Result<(), String> {
        self.inspect().map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        calls: RefCell<Vec<String>>,
        failures: Vec<String>,
        docker: bool,
        docker_available: bool,
        docker_still_running: std::cell::Cell<bool>,
        wsl_available: bool,
        wsl_distributions: Vec<String>,
    }
    impl Fake {
        fn new(failures: Vec<String>, docker: bool, docker_available: bool) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                failures,
                docker,
                docker_available,
                docker_still_running: std::cell::Cell::new(false),
                wsl_available: true,
                wsl_distributions: vec!["Ubuntu".into(), "docker-desktop".into()],
            }
        }
        fn call(&self, name: &str) -> Result<(), String> {
            self.calls.borrow_mut().push(name.into());
            if self.failures.iter().any(|f| f == name) {
                Err(name.into())
            } else {
                Ok(())
            }
        }
    }
    impl Environment for Fake {
        fn inspect(&self) -> Result<CompactEnvironment, String> {
            self.call("inspect")?;
            Ok(CompactEnvironment {
                docker_running: self.docker,
                docker_available: self.docker_available,
                wsl_available: self.wsl_available,
                wsl_distributions: self.wsl_distributions.clone(),
                docker_exe: None,
                docker_cli: None,
            })
        }
        fn is_docker_running(&self) -> bool {
            self.docker_still_running.get()
        }
        fn stop_docker(&self, _: &CompactEnvironment) -> Result<(), String> {
            self.call("stop_docker")
        }
        fn wait_for_docker_stop(&self, _: std::time::Duration) -> Result<(), String> {
            self.call("wait_for_docker_stop")?;
            if self.docker_still_running.get() {
                Err("still running".into())
            } else {
                Ok(())
            }
        }
        fn stop_wsl(&self) -> Result<(), String> {
            self.call("stop_wsl")
        }
        fn compact(&self, _: &str, _: &dyn Fn(u8)) -> Result<(), String> {
            self.call("compact")
        }
        fn start_wsl(&self, name: &str) -> Result<(), String> {
            assert_eq!(name, "Ubuntu");
            self.call("start_wsl")
        }
        fn start_docker(&self, _: &CompactEnvironment) -> Result<(), String> {
            self.call("start_docker")
        }
    }

    fn test_job(path: &str) -> Job {
        Job {
            status: initial_status(path, 10),
            restore_wsl: Vec::new(),
            restore_docker: false,
        }
    }

    #[test]
    fn completes_in_order_and_skips_docker_internal_distribution() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut job = test_job(file.path().to_str().unwrap());
        let fake = Fake::new(Vec::new(), true, true);
        run_workflow(&mut job, &fake, |_| {});
        assert_eq!(
            *fake.calls.borrow(),
            [
                "inspect",
                "stop_docker",
                "stop_wsl",
                "compact",
                "start_wsl",
                "start_docker"
            ]
        );
        assert_eq!(job.status.state, VhdxCompactState::Succeeded);
        assert_eq!(job.status.progress_percent, Some(100));
    }

    #[test]
    fn failure_restores_environment_and_retry_never_compacts_again() {
        for failure in ["stop_wsl", "compact"] {
            let mut job = test_job("unused");
            let fake = Fake::new(vec![failure.into(), "start_wsl".into()], true, true);
            run_workflow(&mut job, &fake, |_| {});
            assert_eq!(job.status.state, VhdxCompactState::Failed);
            assert!(job.status.recovery_required);
            assert!(!job.restore_docker);
            assert!(fake.calls.borrow().iter().any(|c| c == "start_docker"));
            let retry = Fake::new(Vec::new(), true, true);
            restore_environment(&mut job, &retry, &|_| {});
            finish(&mut job);
            assert_eq!(*retry.calls.borrow(), ["start_wsl"]);
            assert!(!job.status.recovery_required);
            assert_eq!(job.status.state, VhdxCompactState::Failed);
        }
    }

    #[test]
    fn failed_docker_stop_does_not_shutdown_wsl_or_compact() {
        let mut job = test_job("unused");
        let fake = Fake::new(vec!["stop_docker".into()], true, true);
        run_workflow(&mut job, &fake, |_| {});
        assert_eq!(*fake.calls.borrow(), ["inspect", "stop_docker"]);
        assert_eq!(job.status.state, VhdxCompactState::WaitingForDockerStop);
        let stop_docker = job
            .status
            .steps
            .iter()
            .find(|s| s.id == "stop_docker")
            .unwrap();
        assert_eq!(stop_docker.state, StepState::Waiting);

        let cancel_fake = Fake::new(Vec::new(), true, true);
        run_docker_stop_resolution(&mut job, DockerStopAction::Cancel, &cancel_fake, &|_| {});
        assert_eq!(*cancel_fake.calls.borrow(), ["start_wsl", "start_docker"]);
        assert_eq!(job.status.state, VhdxCompactState::Failed);
    }

    #[test]
    fn paused_docker_stop_can_continue_after_manual_close() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut job = test_job(file.path().to_str().unwrap());
        let fail_fake = Fake::new(vec!["stop_docker".into()], true, true);
        run_workflow(&mut job, &fail_fake, |_| {});
        assert_eq!(job.status.state, VhdxCompactState::WaitingForDockerStop);

        let still_running = Fake::new(Vec::new(), true, true);
        still_running.docker_still_running.set(true);
        run_docker_stop_resolution(&mut job, DockerStopAction::CheckStopped, &still_running, &|_| {});
        assert_eq!(job.status.state, VhdxCompactState::WaitingForDockerStop);
        assert!(still_running.calls.borrow().is_empty());

        let stopped = Fake::new(Vec::new(), true, true);
        stopped.docker_still_running.set(false);
        run_docker_stop_resolution(&mut job, DockerStopAction::CheckStopped, &stopped, &|_| {});
        assert_eq!(
            *stopped.calls.borrow(),
            ["stop_wsl", "compact", "start_wsl", "start_docker"]
        );
        assert_eq!(job.status.state, VhdxCompactState::Succeeded);
    }

    #[test]
    fn paused_docker_stop_can_wait_or_retry_to_completion() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut job_wait = test_job(file.path().to_str().unwrap());
        let fail_fake = Fake::new(vec!["stop_docker".into()], true, true);
        run_workflow(&mut job_wait, &fail_fake, |_| {});
        assert_eq!(job_wait.status.state, VhdxCompactState::WaitingForDockerStop);

        let wait_fake = Fake::new(Vec::new(), true, true);
        run_docker_stop_resolution(&mut job_wait, DockerStopAction::WaitStop, &wait_fake, &|_| {});
        assert_eq!(
            *wait_fake.calls.borrow(),
            ["wait_for_docker_stop", "stop_wsl", "compact", "start_wsl", "start_docker"]
        );
        assert_eq!(job_wait.status.state, VhdxCompactState::Succeeded);

        let mut job_retry = test_job(file.path().to_str().unwrap());
        run_workflow(&mut job_retry, &fail_fake, |_| {});
        assert_eq!(job_retry.status.state, VhdxCompactState::WaitingForDockerStop);

        let retry_fake = Fake::new(Vec::new(), true, true);
        run_docker_stop_resolution(&mut job_retry, DockerStopAction::RetryStop, &retry_fake, &|_| {});
        assert_eq!(
            *retry_fake.calls.borrow(),
            ["stop_docker", "stop_wsl", "compact", "start_wsl", "start_docker"]
        );
        assert_eq!(job_retry.status.state, VhdxCompactState::Succeeded);
    }

    #[test]
    fn does_not_start_docker_when_it_was_not_running() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut job = test_job(file.path().to_str().unwrap());
        let fake = Fake::new(Vec::new(), false, false);
        run_workflow(&mut job, &fake, |_| {});
        assert_eq!(
            *fake.calls.borrow(),
            ["inspect", "stop_wsl", "compact", "start_wsl"]
        );
        assert_eq!(job.status.state, VhdxCompactState::Succeeded);
    }

    #[test]
    fn does_not_start_wsl_when_no_wsl_was_running() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut job = test_job(file.path().to_str().unwrap());
        let fake = Fake {
            wsl_distributions: Vec::new(),
            ..Fake::new(Vec::new(), false, false)
        };
        run_workflow(&mut job, &fake, |_| {});
        assert_eq!(*fake.calls.borrow(), ["inspect", "compact"]);
        assert_eq!(job.status.state, VhdxCompactState::Succeeded);
        assert!(!job.status.recovery_required);
        let stop_wsl = job
            .status
            .steps
            .iter()
            .find(|s| s.id == "stop_wsl")
            .unwrap();
        assert_eq!(stop_wsl.state, StepState::Skipped);
        assert!(stop_wsl.message.is_empty());
        let start_wsl = job
            .status
            .steps
            .iter()
            .find(|s| s.id == "start_wsl")
            .unwrap();
        assert_eq!(start_wsl.state, StepState::Skipped);
    }

    #[test]
    fn skips_wsl_stop_and_start_when_wsl_unavailable() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut job = test_job(file.path().to_str().unwrap());
        let fake = Fake {
            wsl_available: false,
            wsl_distributions: Vec::new(),
            ..Fake::new(Vec::new(), false, false)
        };
        run_workflow(&mut job, &fake, |_| {});
        assert_eq!(*fake.calls.borrow(), ["inspect", "compact"]);
        assert_eq!(job.status.state, VhdxCompactState::Succeeded);
        assert!(!job.status.recovery_required);
        let stop_wsl = job
            .status
            .steps
            .iter()
            .find(|s| s.id == "stop_wsl")
            .unwrap();
        assert_eq!(stop_wsl.state, StepState::Skipped);
        assert!(!stop_wsl.message.is_empty());
        let start_wsl = job
            .status
            .steps
            .iter()
            .find(|s| s.id == "start_wsl")
            .unwrap();
        assert_eq!(start_wsl.state, StepState::Skipped);
    }

    #[test]
    fn skips_docker_stop_and_restart_when_docker_unavailable() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut job = test_job(file.path().to_str().unwrap());
        let fake = Fake::new(Vec::new(), true, false);
        run_workflow(&mut job, &fake, |_| {});
        assert_eq!(
            *fake.calls.borrow(),
            ["inspect", "stop_wsl", "compact", "start_wsl"]
        );
        assert_eq!(job.status.state, VhdxCompactState::Succeeded);
        assert!(!job.status.recovery_required);
        let stop_docker = job
            .status
            .steps
            .iter()
            .find(|s| s.id == "stop_docker")
            .unwrap();
        assert_eq!(stop_docker.state, StepState::Skipped);
        assert!(!stop_docker.message.is_empty());
        let start_docker = job
            .status
            .steps
            .iter()
            .find(|s| s.id == "start_docker")
            .unwrap();
        assert_eq!(start_docker.state, StepState::Skipped);
    }

    #[test]
    fn successful_compaction_can_retry_failed_restoration_to_completion() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut job = test_job(file.path().to_str().unwrap());
        let fake = Fake::new(vec!["start_docker".into()], true, true);
        run_workflow(&mut job, &fake, |_| {});
        assert!(job.status.compact_completed);
        assert!(job.status.recovery_required);
        assert_eq!(job.status.state, VhdxCompactState::Failed);
        let retry = Fake::new(Vec::new(), true, true);
        restore_environment(&mut job, &retry, &|_| {});
        finish(&mut job);
        assert_eq!(*retry.calls.borrow(), ["start_docker"]);
        assert_eq!(job.status.state, VhdxCompactState::Succeeded);
        assert!(!job.status.recovery_required);
    }

    #[test]
    fn preflight_failure_changes_nothing() {
        let mut job = test_job("unused");
        let fake = Fake::new(vec!["inspect".into()], true, true);
        run_workflow(&mut job, &fake, |_| {});
        assert_eq!(*fake.calls.borrow(), ["inspect"]);
        assert!(!job.status.recovery_required);
    }

    #[test]
    fn parses_docker_system_df_json_lines() {
        let sample = concat!(
            "{\"Active\":\"45\",\"Reclaimable\":\"60.1GB (75%)\",\"Size\":\"80GB\",\"TotalCount\":\"97\",\"Type\":\"Images\"}\n",
            "{\"Active\":\"14\",\"Reclaimable\":\"363.2MB (69%)\",\"Size\":\"525MB\",\"TotalCount\":\"53\",\"Type\":\"Containers\"}\n",
            "{\"Active\":\"30\",\"Reclaimable\":\"365.8MB (15%)\",\"Size\":\"2.351GB\",\"TotalCount\":\"108\",\"Type\":\"Local Volumes\"}\n",
            "{\"Active\":\"0\",\"Reclaimable\":\"19.77GB\",\"Size\":\"19.77GB\",\"TotalCount\":\"358\",\"Type\":\"Build Cache\"}\n",
        );
        let report = parse_docker_df_json_lines(sample).unwrap();
        assert_eq!(report.items.len(), 4);
        assert_eq!(report.items[0].resource_type, "Images");
        assert_eq!(report.items[0].reclaimable, "60.1GB (75%)");
        assert_eq!(report.items[3].resource_type, "Build Cache");
        assert_eq!(report.items[3].size, "19.77GB");
    }

    #[test]
    fn extracts_docker_prune_reclaimed_summary() {
        let out = "Deleted build cache objects:\nabc123\n\nTotal reclaimed space: 19.77GB\n";
        assert_eq!(extract_reclaimed_summary(out).as_deref(), Some("19.77GB"));
        assert_eq!(
            extract_reclaimed_summary("ID\tSIZE\nabc\t1GB\nTotal:\t19.77GB\n").as_deref(),
            Some("19.77GB")
        );
        assert_eq!(
            extract_reclaimed_summary("Total:\t0B\n").as_deref(),
            Some("0B")
        );
        assert_eq!(extract_reclaimed_summary("no summary"), None);
    }

    #[test]
    fn resolves_reclaimed_summary_with_df_delta_fallback() {
        let before = DockerDiskUsageReport {
            items: vec![
                DockerDiskUsageItem {
                    resource_type: "Images".into(),
                    total_count: "97".into(),
                    active_count: "45".into(),
                    size: "80GB".into(),
                    reclaimable: "60.1GB (75%)".into(),
                },
                DockerDiskUsageItem {
                    resource_type: "Build Cache".into(),
                    total_count: "358".into(),
                    active_count: "0".into(),
                    size: "19.77GB".into(),
                    reclaimable: "19.77GB".into(),
                },
            ],
        };
        let after = DockerDiskUsageReport {
            items: vec![
                DockerDiskUsageItem {
                    resource_type: "Images".into(),
                    total_count: "97".into(),
                    active_count: "45".into(),
                    size: "80GB".into(),
                    reclaimable: "60.1GB (75%)".into(),
                },
                DockerDiskUsageItem {
                    resource_type: "Build Cache".into(),
                    total_count: "0".into(),
                    active_count: "0".into(),
                    size: "0B".into(),
                    reclaimable: "0B".into(),
                },
            ],
        };

        assert_eq!(
            resolve_reclaimed_summary("Total:\t19.77GB\n", Some(&before), Some(&after)),
            "19.77GB"
        );
        assert_eq!(
            resolve_reclaimed_summary("Total:\t0B\n", Some(&before), Some(&after)),
            "19.8 GB"
        );
        assert_eq!(
            resolve_reclaimed_summary("", Some(&before), Some(&after)),
            "19.8 GB"
        );
        assert_eq!(
            resolve_reclaimed_summary("Total:\t0B\n", Some(&after), Some(&after)),
            "0B"
        );
    }

    #[test]
    fn rejects_invalid_docker_prune_mode() {
        assert!(prune_docker_data("invalid").is_err());
    }

    #[test]
    fn explains_skipped_start_wsl_when_only_docker_wsl_was_running() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut job = test_job(file.path().to_str().unwrap());
        let fake = Fake {
            wsl_distributions: vec!["docker-desktop".into()],
            ..Fake::new(Vec::new(), true, true)
        };
        run_workflow(&mut job, &fake, |_| {});
        assert_eq!(
            *fake.calls.borrow(),
            ["inspect", "stop_docker", "stop_wsl", "compact", "start_docker"]
        );
        let start_wsl = job
            .status
            .steps
            .iter()
            .find(|s| s.id == "start_wsl")
            .unwrap();
        assert_eq!(start_wsl.state, StepState::Skipped);
        assert!(!start_wsl.message.is_empty());
        assert_eq!(job.status.state, VhdxCompactState::Succeeded);
    }
}
