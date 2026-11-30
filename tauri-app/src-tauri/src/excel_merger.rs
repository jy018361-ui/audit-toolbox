use crate::spreadsheet_input::is_text;
use calamine::{Data, DataRef, Reader, Sheets};
use crate::spreadsheet_input::open_workbook_auto;
use chrono::{Local, NaiveDateTime, NaiveTime};
#[cfg(test)]
use encoding_rs::GBK;
use parking_lot::Mutex;
use rust_xlsxwriter::{
    Format, FormatAlign, FormatBorder, FormatUnderline, Url, Workbook, Worksheet,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, Manager};
use walkdir::WalkDir;

use crate::{AllowedPaths, AppError, storage::Storage};
use crate::job_dispatch::WorkerLanes;

const SUPPORTED: &[&str] = &["xlsx", "xls", "xlsm", "csv", "txt"];
const EXCEL_MAX_ROWS: usize = 1_048_576;
const EXCEL_MAX_COLS: usize = 16_384;
/// Excel refuses to open a worksheet holding more hyperlinks than this and
/// offers to "repair" the file, which strips them all.  Past this point the
/// source column degrades to plain text, exactly like the legacy writer did.
const EXCEL_MAX_HYPERLINKS: usize = 65_530;

#[path = "job_read_plan.rs"]
mod read_plan;

#[derive(Clone)]
pub(crate) struct ExcelMergerService {
    events: JobEventTarget,
    allowed: AllowedPaths,
    jobs: Arc<Mutex<HashMap<String, (PathBuf, PathBuf, String, bool)>>>,
    /// 每个任务的启动时刻，终态事件到达时用于计算「执行任务」统计的耗时。
    job_starts: Arc<Mutex<HashMap<String, Instant>>>,
    lanes: Arc<WorkerLanes>,
    cancel_root: PathBuf,
    #[cfg(test)]
    worker_exe: Option<PathBuf>,
}

#[derive(Clone)]
enum JobEventTarget {
    App(AppHandle),
    #[cfg(test)]
    Test(Arc<dyn Fn(Value) + Send + Sync>),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerRequest {
    job_id: String,
    #[serde(default = "default_worker_method")]
    method: String,
    params: Value,
    cancel_path: String,
    pause_path: String,
    #[serde(default)]
    memory_protected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_plan: Option<crate::disk_table::ReadPlan>,
}

/// Cooperative pause gate shared by all native heavy jobs.
///
/// A checkpoint never busy-spins: while the marker exists it sleeps in short
/// intervals and continues to observe cancellation.  Callers place checkpoints
/// between workbook/file operations so a paused task cannot advance to its next
/// safe stage or publish another progress event.
#[derive(Clone, Debug)]
pub(crate) struct PauseCheckpoint {
    pause_path: PathBuf,
    cancel: Arc<AtomicBool>,
}

impl PauseCheckpoint {
    pub(crate) fn new(pause_path: PathBuf, cancel: Arc<AtomicBool>) -> Self {
        Self { pause_path, cancel }
    }

    pub(crate) fn wait(&self) -> Result<(), AppError> {
        while self.pause_path.exists() {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(error("JOB_CANCELLED", "任务已取消。", None));
            }
            thread::sleep(Duration::from_millis(50));
        }
        if self.cancel.load(Ordering::Relaxed) {
            Err(error("JOB_CANCELLED", "任务已取消。", None))
        } else {
            Ok(())
        }
    }

    /// 永不暂停的检查点（标记文件指向绝不存在的随机临时路径）。
    /// 单测与 fuzzy_match::run_job_for_test（集成测试进程内直连）共用。
    pub(crate) fn unpaused(cancel: Arc<AtomicBool>) -> Self {
        Self::new(
            std::env::temp_dir().join(format!(
                "AuditToolbox-never-paused-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            )),
            cancel,
        )
    }
}

fn default_worker_method() -> String {
    "excel_merger.merge".into()
}

impl ExcelMergerService {
    pub fn new(app: AppHandle, allowed: AllowedPaths) -> Self {
        let cancel_root = std::env::temp_dir()
            .join("AuditToolbox")
            .join("rust-job-cancel");
        let _ = fs::create_dir_all(&cancel_root);
        Self {
            events: JobEventTarget::App(app),
            allowed,
            jobs: Arc::new(Mutex::new(HashMap::new())),
            job_starts: Arc::new(Mutex::new(HashMap::new())),
            lanes: Arc::new(WorkerLanes::new()),
            cancel_root,
            #[cfg(test)]
            worker_exe: None,
        }
    }

    pub fn start(&self, method: &str, params: Value) -> Result<String, AppError> {
        if !is_supported_job_method(method) {
            return Err(error(
                "METHOD_NOT_FOUND",
                "未找到 Rust 表格任务方法。",
                Some(method.into()),
            ));
        }
        let job_id = uuid::Uuid::new_v4().simple().to_string();
        let cancel_path = self.cancel_root.join(format!("{job_id}.cancel"));
        let pause_path = self.cancel_root.join(format!("{job_id}.pause"));
        let read_plan = read_plan::for_job(method, &params);
        let memory_protected = read_plan.as_ref().map_or_else(
            || hard_memory_limited_job(method, &params),
            crate::disk_table::ReadPlan::uses_disk,
        );
        let _ = fs::remove_file(&cancel_path);
        let _ = fs::remove_file(&pause_path);
        self.jobs.lock().insert(
            job_id.clone(),
            (
                cancel_path.clone(),
                pause_path,
                method.to_owned(),
                memory_protected,
            ),
        );
        self.job_starts
            .lock()
            .insert(job_id.clone(), Instant::now());
        let service = self.clone();
        let worker_job_id = job_id.clone();
        let worker_method = method.to_owned();
        thread::spawn(move || {
            service.monitor(
                worker_job_id,
                worker_method,
                params,
                cancel_path,
                memory_protected,
                read_plan,
            )
        });
        Ok(job_id)
    }

    pub fn cancel(&self, job_id: &str) -> bool {
        let Some((path, _pause, method, _memory_protected)) = self.jobs.lock().get(job_id).cloned()
        else {
            return false;
        };
        if fs::write(path, b"cancel").is_err() {
            return false;
        }
        self.emit(event_for(
            tool_id(&method),
            job_id,
            "cancelling",
            0,
            1,
            "正在取消任务…",
            "warning",
            Vec::new(),
            None,
        ));
        true
    }

    pub fn pause(&self, job_id: &str, paused: bool) -> bool {
        let Some((_cancel, path, method, memory_protected)) = self.jobs.lock().get(job_id).cloned()
        else {
            return false;
        };
        let changed = if paused {
            let _ = fs::remove_file(crate::resource_budget::memory_retry_path(&path));
            fs::write(&path, b"pause").is_ok()
        } else {
            let resumed = !path.exists() || fs::remove_file(&path).is_ok();
            resumed && fs::write(crate::resource_budget::memory_retry_path(&path), b"retry").is_ok()
        };
        if changed {
            let memory_waiting = !paused
                && memory_protected
                && crate::resource_budget::memory_status()
                    .is_ok_and(|memory| memory.should_pause());
            self.emit(event_for(
                tool_id(&method),
                job_id,
                if paused {
                    "paused"
                } else if memory_waiting {
                    "memory_paused"
                } else {
                    "running"
                },
                0,
                1,
                if paused {
                    "任务已暂停；正在进行的单项请求完成后暂停。"
                } else if memory_waiting {
                    "当前内存仍不足，任务继续等待；内存恢复后将自动继续。"
                } else {
                    "任务已继续。"
                },
                if memory_waiting { "warning" } else { "info" },
                Vec::new(),
                None,
            ));
        }
        changed
    }

    fn monitor(
        &self,
        job_id: String,
        method: String,
        params: Value,
        cancel_path: PathBuf,
        memory_protected: bool,
        read_plan: Option<crate::disk_table::ReadPlan>,
    ) {
        let queued_at = Instant::now();
        let worker_tool_id = tool_id(&method);
        self.emit(event_for(
            worker_tool_id,
            &job_id,
            "queued",
            0,
            1,
            "任务已进入队列",
            "info",
            Vec::new(),
            None,
        ));
        let _guard = self.lanes.acquire(&method, &cancel_path);
        let queue_ms = queued_at.elapsed().as_secs_f64() * 1000.0;
        if cancel_path.exists() {
            self.emit(event_for(
                worker_tool_id,
                &job_id,
                "cancelled",
                1,
                1,
                "任务已取消。",
                "warning",
                Vec::new(),
                None,
            ));
            self.finish(&job_id, &cancel_path);
            return;
        }
        let pause_path = self.cancel_root.join(format!("{job_id}.pause"));
        let memory_retry_path = crate::resource_budget::memory_retry_path(&pause_path);
        let monitored = memory_protected;
        let _available_worker_memory = if monitored {
            let mut last_notice = None::<Instant>;
            Some(loop {
                if cancel_path.exists() {
                    self.emit(event_for(
                        worker_tool_id,
                        &job_id,
                        "cancelled",
                        1,
                        1,
                        "任务已取消。",
                        "warning",
                        Vec::new(),
                        None,
                    ));
                    self.finish(&job_id, &cancel_path);
                    return;
                }
                match crate::resource_budget::memory_status() {
                    Ok(memory) if memory.can_start_worker() => break memory.worker_bytes(),
                    Ok(memory) => {
                        if last_notice.is_none_or(|time| time.elapsed() >= Duration::from_secs(5)) {
                            self.emit(event_for(
                                worker_tool_id,
                                &job_id,
                                "memory_paused",
                                0,
                                1,
                                &format!(
                                    "内存紧张，任务尚未启动：当前可用 {:.2} GiB。正在等待恢复，可手动尝试继续或停止任务。",
                                    memory.available_gib()
                                ),
                                "warning",
                                Vec::new(),
                                None,
                            ));
                            last_notice = Some(Instant::now());
                        }
                    }
                    Err(err) => {
                        self.emit(event_for(
                            worker_tool_id,
                            &job_id,
                            "failed",
                            1,
                            1,
                            &err.user_message,
                            "error",
                            Vec::new(),
                            None,
                        ));
                        self.finish(&job_id, &cancel_path);
                        return;
                    }
                }
                let _ = fs::remove_file(&memory_retry_path);
                thread::sleep(Duration::from_millis(500));
            })
        } else {
            None
        };
        let request = WorkerRequest {
            job_id: job_id.clone(),
            method,
            params,
            cancel_path: cancel_path.to_string_lossy().into_owned(),
            pause_path: pause_path.to_string_lossy().into_owned(),
            memory_protected: monitored,
            read_plan,
        };
        let mut command = match self.worker_executable() {
            // 重任务靠"再启动一份自己"来跑。程序文件在运行期间被移走或重新构建过时
            // （开发机上很常见），这里会失败——直接说清楚该怎么办，
            // 否则用户只看到"无法启动"，无从下手。
            Ok(exe) if !exe.is_file() => {
                self.emit(event_for(
                    worker_tool_id,
                    &job_id,
                    "failed",
                    1,
                    1,
                    "程序文件已不在原位置，无法启动后台任务进程。这通常是应用运行期间被重新构建或移动过，请关闭并重新打开审计工具箱。",
                    "error",
                    Vec::new(),
                    Some(json!({
                        "code": "WORKER_EXE_MISSING",
                        "detail": exe.to_string_lossy(),
                    })),
                ));
                self.finish(&job_id, &cancel_path);
                return;
            }
            Ok(exe) => {
                let mut command = Command::new(exe);
                command.arg("--rust-table-worker");
                command
            }
            Err(err) => {
                self.emit(event_for(
                    worker_tool_id,
                    &job_id,
                    "failed",
                    1,
                    1,
                    "无法启动 Rust 表格处理进程。",
                    "error",
                    Vec::new(),
                    Some(json!({"code":"WORKER_START_FAILED","detail":err.to_string()})),
                ));
                self.finish(&job_id, &cancel_path);
                return;
            }
        };
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let child_result = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match child_result {
            Ok(child) => child,
            Err(err) => {
                self.emit(event_for(
                    worker_tool_id,
                    &job_id,
                    "failed",
                    1,
                    1,
                    "无法启动 Rust 表格处理进程。",
                    "error",
                    Vec::new(),
                    Some(json!({"code":"WORKER_START_FAILED","detail":err.to_string()})),
                ));
                self.finish(&job_id, &cancel_path);
                return;
            }
        };
        crate::diagnostics::record("worker_spawn", json!({"jobId":job_id,"method":request.method,"workerPid":child.id()}));
        let _worker_lifetime = if monitored {
            match crate::resource_budget::WorkerLifetime::attach(&child) {
                Ok(limit) => Some(limit),
                Err(err) => {
                    terminate_process_tree(&mut child);
                    self.emit(event_for(
                        worker_tool_id,
                        &job_id,
                        "failed",
                        1,
                        1,
                        &err.user_message,
                        "error",
                        Vec::new(),
                        None,
                    ));
                    self.finish(&job_id, &cancel_path);
                    return;
                }
            }
        } else {
            None
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = writeln!(
                stdin,
                "{}",
                serde_json::to_string(&request).unwrap_or_default()
            );
        }
        let (sender, receiver) = mpsc::channel::<Value>();
        if let Some(stdout) = child.stdout.take() {
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Ok(value) = serde_json::from_str(&line) {
                        let _ = sender.send(value);
                    }
                }
            });
        }
        let mut terminal = false;
        let mut cancel_started = None::<Instant>;
        let mut memory_paused = false;
        let mut last_memory_notice = None::<Instant>;
        let mut memory_recovery_started = None::<Instant>;
        let mut memory_emergency_started = None::<Instant>;
        let mut last_current = 0usize;
        let mut last_total = 1usize;
        loop {
            while let Ok(payload) = receiver.try_recv() {
                last_current = payload
                    .get("current")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize)
                    .unwrap_or(last_current);
                last_total = payload
                    .get("total")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize)
                    .unwrap_or(last_total);
                if payload.get("phase").and_then(Value::as_str) != Some("memory_paused") {
                    memory_paused = false;
                }
                terminal |= payload
                    .get("phase")
                    .and_then(Value::as_str)
                    .is_some_and(|phase| matches!(phase, "completed" | "failed" | "cancelled"));
                self.emit_worker_event(payload, queue_ms);
            }
            if monitored && !terminal {
                if let Ok(memory) = crate::resource_budget::memory_status() {
                    if memory.emergency() {
                        let emergency = memory_emergency_started.get_or_insert_with(Instant::now);
                        if emergency.elapsed() >= Duration::from_secs(15) {
                            terminate_process_tree(&mut child);
                            self.emit(event_for(
                                worker_tool_id,
                                &job_id,
                                "failed",
                                last_current,
                                last_total,
                                "系统内存持续处于危险水平，已停止任务以保护电脑。",
                                "error",
                                Vec::new(),
                                None,
                            ));
                            let _ = child.wait();
                            break;
                        }
                    } else {
                        memory_emergency_started = None;
                    }
                    if memory.should_pause() {
                        memory_recovery_started = None;
                        if !memory_paused
                            || last_memory_notice
                                .is_none_or(|time| time.elapsed() >= Duration::from_secs(5))
                        {
                            self.emit(event_for(
                                worker_tool_id,
                                &job_id,
                                "memory_paused",
                                last_current,
                                last_total,
                                &format!(
                                    "内存紧张，任务已自动暂停：当前可用 {:.2} GiB。内存恢复后将自动继续，也可手动尝试继续。",
                                    memory.available_gib()
                                ),
                                "warning",
                                Vec::new(),
                                None,
                            ));
                            memory_paused = true;
                            last_memory_notice = Some(Instant::now());
                        }
                    } else if memory_paused {
                        if memory.auto_resume_ready() {
                            let recovered =
                                memory_recovery_started.get_or_insert_with(Instant::now);
                            if recovered.elapsed() >= Duration::from_secs(5) {
                                self.emit(event_for(
                                    worker_tool_id,
                                    &job_id,
                                    "memory_resumed",
                                    last_current,
                                    last_total,
                                    "内存已稳定恢复，任务正在自动继续。",
                                    "info",
                                    Vec::new(),
                                    None,
                                ));
                                memory_paused = false;
                                last_memory_notice = None;
                                memory_recovery_started = None;
                            }
                        } else {
                            memory_recovery_started = None;
                        }
                    }
                }
            }
            if cancel_path.exists() {
                let started = cancel_started.get_or_insert_with(Instant::now);
                if started.elapsed() > Duration::from_secs(5) {
                    terminate_process_tree(&mut child);
                    if !terminal {
                        self.emit(event_for(
                            worker_tool_id,
                            &job_id,
                            "cancelled",
                            1,
                            1,
                            "任务已强制停止。",
                            "warning",
                            Vec::new(),
                            None,
                        ));
                    }
                    terminal = true;
                }
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    crate::diagnostics::record("worker_exit", json!({"jobId":job_id,"workerPid":child.id(),"exitCode":status.code(),"success":status.success()}));
                    while let Ok(payload) = receiver.recv_timeout(Duration::from_millis(100)) {
                        terminal |=
                            payload
                                .get("phase")
                                .and_then(Value::as_str)
                                .is_some_and(|phase| {
                                    matches!(phase, "completed" | "failed" | "cancelled")
                                });
                        self.emit_worker_event(payload, queue_ms);
                        if terminal {
                            break;
                        }
                    }
                    if !terminal {
                        let (phase, severity, message) = if status.success() {
                            ("completed", "success", "任务已结束。")
                        } else {
                            (
                                "failed",
                                "error",
                                if params_have_excel_input(&request.params) {
                                    "Excel 数据处理进程异常退出。请重试；若持续发生，请查看诊断记录。"
                                } else {
                                    "Rust Excel 处理进程异常退出。"
                                },
                            )
                        };
                        self.emit(event_for(
                            worker_tool_id,
                            &job_id,
                            phase,
                            1,
                            1,
                            message,
                            severity,
                            Vec::new(),
                            None,
                        ));
                    }
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(100)),
                Err(err) => {
                    self.emit(event_for(
                        worker_tool_id,
                        &job_id,
                        "failed",
                        1,
                        1,
                        "无法读取处理进程状态。",
                        "error",
                        Vec::new(),
                        Some(json!({"detail":err.to_string()})),
                    ));
                    break;
                }
            }
        }
        self.finish(&job_id, &cancel_path);
    }

    fn worker_executable(&self) -> std::io::Result<PathBuf> {
        #[cfg(test)]
        if let Some(exe) = &self.worker_exe { return Ok(exe.clone()); }
        std::env::current_exe()
    }

    fn emit_worker_event(&self, mut payload: Value, queue_ms: f64) {
        if let Some(timings) = payload.pointer_mut("/result/timings").and_then(Value::as_object_mut) {
            timings.insert("queueMs".into(), json!(queue_ms));
        }
        self.emit(payload);
    }

    fn emit(&self, mut payload: Value) {
        // Log only technical progress metadata, never output data or business messages.
        crate::diagnostics::record("job_event", json!({
            "jobId":payload.get("jobId"),"toolId":payload.get("toolId"),"phase":payload.get("phase"),
            "current":payload.get("current"),"total":payload.get("total"),"severity":payload.get("severity"),
            "message":crate::diagnostics::summary(&payload["message"]),
            "result":if matches!(payload["phase"].as_str(),Some("completed" | "failed")) { crate::diagnostics::summary(&payload["result"]) } else { Value::Null },
            "errorCode":payload.pointer("/result/code").and_then(Value::as_str).map(crate::diagnostics::identifier),
            "outputCount":payload.get("outputPaths").and_then(Value::as_array).map(Vec::len)
        }));
        let background = payload.get("jobId").and_then(Value::as_str)
            .and_then(|id| self.jobs.lock().get(id).map(|(_, _, method, _)| method == "loan.inspect_full"))
            .unwrap_or(false);
        if background { payload["background"] = json!(true); }
        if let Some(paths) = payload.get("outputPaths").and_then(Value::as_array) {
            for path in paths.iter().filter_map(Value::as_str) {
                self.allowed.0.lock().insert(PathBuf::from(path));
            }
        }
        let app = match &self.events {
            JobEventTarget::App(app) => app,
            #[cfg(test)]
            JobEventTarget::Test(sink) => { sink(payload); return; }
        };
        if !background { let _ = app.state::<Storage>().record_job_event(&payload); }
        // 使用统计：任务首次到达终态时记一条 job_run（取消/失败都算未成功）。
        // 从 job_starts 里取走时刻天然去重——同一任务重复的终态事件不会重复上报。
        let phase = payload.get("phase").and_then(Value::as_str);
        if matches!(phase, Some("completed" | "failed" | "cancelled")) {
            if let (Some(tool_id), Some(job_id)) = (
                payload.get("toolId").and_then(Value::as_str),
                payload.get("jobId").and_then(Value::as_str),
            ) {
                if let Some(started) = self.job_starts.lock().remove(job_id) {
                    if let Some(telemetry) = app.try_state::<crate::telemetry::Telemetry>() {
                        telemetry.track(
                            "job_run",
                            Some(tool_id),
                            None,
                            Some(phase == Some("completed")),
                            Some(started.elapsed().as_millis() as i64),
                        );
                    }
                }
            }
        }
        if payload.get("toolId").and_then(Value::as_str) == Some("meeting_minutes") {
            if let Some(meeting) = app.try_state::<Arc<crate::meeting_watch::MeetingState>>() {
                // 页面晚打开、WebView 重载时也能从快照取回进度与完整结果。
                meeting.update_job(&payload);
            }
        }
        let _ = app.emit("job-event", payload);
    }

    fn finish(&self, job_id: &str, cancel_path: &Path) {
        let _ = fs::remove_file(cancel_path);
        self.job_starts.lock().remove(job_id);
        if let Some((_cancel, pause, _method, _memory_protected)) = self.jobs.lock().remove(job_id)
        {
            let _ = fs::remove_file(crate::resource_budget::memory_retry_path(&pause));
            let _ = fs::remove_file(pause);
        }
    }
}

/// 走任务通道的方法全集。
///
/// **提成常量数组而不是写在 `matches!` 里**：`lib.rs` 的 `job_start` 另有一份
/// 分发白名单，两处必须同步。此前 `file_list.scan`、`tbje_check.*` 都栽在
/// 「只登记了一处」上——前端点下去只报「未找到对应的 Rust 任务方法」。
/// 现在有了这个数组，一致性可以直接用测试断言。
pub(crate) const SUPPORTED_JOB_METHODS: &[&str] = &[
    "wp.generate",
    "confirmation.process",
    "file_list.export",
    "file_list.scan",
    "ts.inspect",
    "kanzhang.inspect",
    "kanzhang.accounts",
    "excel_merger.merge",
    "ts.cache",
    "ts.filter",
    "ts.pivot",
    "ts.export",
    "kanzhang.map",
    "kanzhang.filter",
    "kanzhang.pivot",
    "kanzhang.export",
    "kanzhang.mark_inspect",
    "kanzhang.mark_export",
    "audipick.extract",
    "audipick.batch_extract",
    "audipick.ocr_page",
    "ocr.recognize_page",
    "ocr.extract",
    "ocr.export",
    "fa.match",
    "fa.preview",
    "fa.export",
    "fa.dep_export",
    "fa.policy_export",
    "fa.tbje_preview",
    "fa.tbje_export",
    "roll_forward.process",
    "roll_forward.process_companies",
    "fx.fetch_rates",
    "fx.preview",
    "fx.export",
    "fx.export_rates",
    "loan.preview",
    "loan.inspect_full",
    "loan.export",
    "deposit.preview",
    "deposit.export",
    "pdf2excel.convert",
    "fuzzy.match",
    "fuzzy.export",
    "tbje_check.run",
    "tbje_check.run_batch",
    "tbje_check.export",
    "tbje_check.export_batch",
    "meeting.generate",
    "meeting.summarize",
];

fn is_supported_job_method(method: &str) -> bool {
    SUPPORTED_JOB_METHODS.contains(&method)
}

/// 可能处理大表格的任务；实际保护由本次全部输入的联合预算决定。
fn memory_protected_method(method: &str) -> bool {
    method.starts_with("kanzhang.")
        || method.starts_with("fx.")
        || method.starts_with("loan.")
        || method.starts_with("deposit.")
        || method.starts_with("fa.")
        || method.starts_with("fuzzy.")
        || method.starts_with("tbje_check.")
}

/// 只收集明确的输入路径字段，避免把 outputPath 或结果目录计入保护阈值。
/// 递归扫描可同时覆盖直接参数、批量任务及各工具嵌套的 source。
fn collect_input_paths(value: &Value, paths: &mut HashSet<PathBuf>) {
    match value {
        Value::Object(values) => {
            for (key, value) in values {
                let normalized = key.to_ascii_lowercase();
                if matches!(normalized.as_str(), "sourcea" | "sourceb") {
                    if let Some(path) = value.get("path").and_then(Value::as_str) { paths.insert(PathBuf::from(path)); }
                }
                if matches!(
                    normalized.as_str(),
                    "inputpath" | "jepath" | "tbpath" | "sourcepath" | "ledgerpath" | "beginpath" | "endpath"
                ) {
                    if let Some(path) = value.as_str() {
                        paths.insert(PathBuf::from(path));
                    }
                } else if normalized == "inputpaths" {
                    if let Some(values) = value.as_array() {
                        paths.extend(values.iter().filter_map(Value::as_str).map(PathBuf::from));
                    }
                }
                collect_input_paths(value, paths);
            }
        }
        Value::Array(values) => {
            for value in values {
                collect_input_paths(value, paths);
            }
        }
        _ => {}
    }
}

fn is_excel_input_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["xls", "xlsx", "xlsm", "xlsb"]
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

fn params_have_excel_input(value: &Value) -> bool {
    let mut paths = HashSet::new();
    collect_input_paths(value, &mut paths);
    paths.iter().any(|path| is_excel_input_path(path))
}

/// 内存保护统一跟随大文件磁盘分流，不再仅凭文本文件超过 1 GiB 单独开启。
fn memory_protected_job(method: &str, params: &Value) -> bool {
    if !memory_protected_method(method) { return false; }
    if let Some(plan) = read_plan::for_job(method, params) {
        return plan.uses_disk();
    }
    if method.starts_with("fa.") && !method.starts_with("fa.tbje_") {
        return crate::fa::resources::job_uses_disk(method, params);
    }
    let mut paths = HashSet::new();
    collect_input_paths(params, &mut paths);
    let paths = paths.iter().filter(|p| p.is_file()).map(PathBuf::as_path).collect::<Vec<_>>();
    let factor = if method.starts_with("fa.tbje_") { 8 }
        else if method.starts_with("fuzzy.") || method.starts_with("deposit.") { 2 }
        else if method.starts_with("loan.") || method.starts_with("tbje_check.") || method.starts_with("fx.") { 4 }
        else { 1 };
    !paths.is_empty() && crate::disk_table::should_use_disk(&paths, factor)
}

fn hard_memory_limited_job(method: &str, params: &Value) -> bool {
    memory_protected_job(method, params)
}

pub fn worker_main() -> i32 {
    let _tb_analysis = crate::ledger_mapping::disk_tb::AnalysisScope::begin();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return 2;
    }
    let request: WorkerRequest = match serde_json::from_str(&line) {
        Ok(value) => value,
        Err(_) => return 2,
    };
    crate::diagnostics::record("worker_request", json!({"jobId":request.job_id,"method":request.method,"memoryProtected":request.memory_protected}));
    let cancel_path = PathBuf::from(&request.cancel_path);
    let cancel = Arc::new(AtomicBool::new(cancel_path.exists()));
    let watch = cancel.clone();
    thread::spawn(move || {
        while !watch.load(Ordering::Relaxed) {
            if cancel_path.exists() {
                watch.store(true, Ordering::Relaxed);
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    });
    let job_id = request.job_id.clone();
    let worker_tool_id = tool_id(&request.method);
    let pause = PauseCheckpoint::new(PathBuf::from(&request.pause_path), cancel.clone());
    // 发布 EXE 的独立 worker 入口没有父进程计划时，也只在这里生成一次。
    let read_plan = request.read_plan.clone().or_else(||
        read_plan::for_job(&request.method, &request.params));
    let memory_protected = read_plan.as_ref().map_or(request.memory_protected,
        crate::disk_table::ReadPlan::uses_disk);
    let _read_plan_guard = read_plan.map(crate::disk_table::ReadPlan::enter);
    if memory_protected {
        crate::resource_budget::install_runtime_memory_control(
            cancel.clone(),
            crate::resource_budget::memory_retry_path(Path::new(&request.pause_path)),
        );
    }
    let progress_pause = pause.clone();
    let progress = |phase: &str, current: usize, total: usize, message: &str| {
        if progress_pause.wait().is_err() {
            return;
        }
        print_event(event_for(
            worker_tool_id,
            &job_id,
            phase,
            current,
            total,
            message,
            "info",
            Vec::new(),
            None,
        ));
    };
    let running_message = if request.method.starts_with("ocr.") {
        "OCR 工具正在处理…"
    } else if request.method == "audipick.ocr_page" {
        "正在识别合同扫描页…"
    } else if request.method == "audipick.extract" {
        "正在提取合同条款…"
    } else if request.method == "file_list.export" {
        "正在生成文件夹超链接清单…"
    } else if request.method == "wp.generate" {
        "Rust WP 服务单引擎正在生成…"
    } else if request.method == "confirmation.process" {
        "Rust 函证统计引擎正在处理…"
    } else if request.method == "fa.dep_export" {
        "Rust 固定资产折旧测算引擎正在处理…"
    } else if request.method == "fa.policy_export" {
        "Rust 固定资产折旧政策对比引擎正在处理…"
    } else if request.method.starts_with("fa.") {
        "Rust FA List 引擎正在处理…"
    } else if request.method.starts_with("roll_forward.") {
        "Rust WP Roll Forward 引擎正在处理…"
    } else if request.method.starts_with("tbje_check.") {
        "Rust TBJE 完整性核对引擎正在处理…"
    } else if request.method.starts_with("fuzzy.") {
        "Rust 两列匹配引擎正在处理…"
    } else if request.method.starts_with("meeting.") {
        "会议纪要引擎正在处理…"
    } else {
        "Rust Polars 表格引擎正在处理…"
    };
    print_event(event_for(
        worker_tool_id,
        &request.job_id,
        "running",
        0,
        1,
        running_message,
        "info",
        Vec::new(),
        None,
    ));
    let result = if request.method.starts_with("ocr.") {
        crate::ocr::run_job(&request.method, request.params, &progress, cancel, &pause)
    } else if request.method == "wp.generate" {
        crate::wp::run_job(&request.method, request.params, &progress, cancel, &pause)
    } else if request.method == "confirmation.process" {
        crate::confirmation::run_job(&request.method, request.params, &progress, cancel, &pause)
    } else if request.method == "file_list.export" {
        crate::file_list::export(request.params, &progress, cancel, &pause)
    } else if request.method == "file_list.scan" {
        crate::file_list::scan_job(request.params, &progress, cancel, &pause)
    } else if request.method == "excel_merger.merge" {
        merge(request.params, &progress, cancel, &pause)
    } else if request.method == "audipick.ocr_page" {
        crate::audipick::run_ocr_page(
            request.params,
            &progress,
            cancel,
            Path::new(&request.pause_path),
        )
    } else if request.method == "audipick.extract" {
        crate::audipick::run_extract(
            request.params,
            &progress,
            cancel,
            Path::new(&request.pause_path),
        )
    } else if request.method == "audipick.batch_extract" {
        crate::audipick::run_batch(
            request.params,
            &progress,
            cancel,
            Path::new(&request.pause_path),
        )
    } else if request.method.starts_with("fa.") {
        crate::fa::run_job(&request.method, request.params, &progress, cancel, &pause)
    } else if request.method.starts_with("roll_forward.") {
        crate::roll_forward::run_job(&request.method, request.params, &progress, cancel, &pause)
    } else if request.method.starts_with("fx.") {
        crate::fx::run_job(&request.method, request.params, &progress, cancel, &pause)
    } else if request.method.starts_with("deposit.") {
        crate::deposit_interest::run_job(&request.method, request.params, &progress, cancel, &pause)
    } else if request.method.starts_with("loan.") {
        crate::loan_interest::run_job(&request.method, request.params, &progress, cancel, &pause)
    } else if request.method.starts_with("pdf2excel.") {
        crate::pdf_to_excel::run_job(&request.method, request.params, &progress, cancel, &pause)
    } else if request.method.starts_with("tbje_check.") {
        crate::tbje_check::run_job(&request.method, request.params, &progress, cancel, &pause)
    } else if request.method.starts_with("meeting.") {
        crate::meeting_minutes::run_job(&request.method, request.params, &progress, cancel, &pause)
    } else if request.method.starts_with("fuzzy.") {
        // 匹配结果按 jobId 落本机结果库（导出与跨会话恢复都靠它），worker 拿
        // 不到 Tauri state，这里把 WorkerRequest 自带的 jobId 注入 params。
        let mut params = request.params;
        if let Value::Object(ref mut map) = params {
            map.insert("__jobId".into(), json!(job_id));
        }
        crate::fuzzy_match::run_job(&request.method, params, &progress, cancel, &pause)
    } else {
        crate::tabular::run_job(&request.method, request.params, &progress, cancel, &pause)
    };
    match result {
        Ok(result) => {
            let incomplete = if matches!(request.method.as_str(), "tbje_check.run_batch" | "tbje_check.export_batch") {
                crate::tbje_check::incomplete_batch(&result)
            } else { None };
            let (phase, severity, current, total, message) = match incomplete.as_ref() {
                Some((0, total, message)) => ("failed", "error", 0, *total, message.as_str()),
                Some((current, total, message)) => ("completed", "warning", *current, *total, message.as_str()),
                None => ("completed", "success", 1, 1, "处理完成。"),
            };
            let outputs = result
                .get("outputPaths")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            print_event(event_for(
                worker_tool_id,
                &request.job_id,
                phase,
                current,
                total,
                message,
                severity,
                outputs,
                Some(result),
            ));
            if phase == "failed" { 1 } else { 0 }
        }
        Err(err) if err.code == "JOB_CANCELLED" => {
            print_event(event_for(
                worker_tool_id,
                &request.job_id,
                "cancelled",
                1,
                1,
                "任务已取消。",
                "warning",
                Vec::new(),
                Some(json!({"error":err})),
            ));
            0
        }
        Err(err) => {
            print_event(event_for(
                worker_tool_id,
                &request.job_id,
                "failed",
                1,
                1,
                &err.user_message,
                "error",
                Vec::new(),
                Some(json!({"error":err})),
            ));
            1
        }
    }
}

fn event_for(
    tool_id: &str,
    job_id: &str,
    phase: &str,
    current: usize,
    total: usize,
    message: &str,
    severity: &str,
    output_paths: Vec<String>,
    result: Option<Value>,
) -> Value {
    json!({"protocol":1,"jobId":job_id,"toolId":tool_id,"phase":phase,"current":current,"total":total,"message":message,"severity":severity,"outputPaths":output_paths,"result":result})
}

/// method 前缀 → 工具 id。job_start 在主进程存档参数时也要用它落 tool_id，
/// 因此对 crate 内可见。
pub(crate) fn tool_id(method: &str) -> &'static str {
    if method.starts_with("wp.") {
        "wp_service_generator"
    } else if method.starts_with("confirmation.") {
        "confirmation_progress"
    } else if method.starts_with("file_list.") {
        "file_list_directory"
    } else if method.starts_with("ts.") {
        "ts_manager"
    } else if method.starts_with("kanzhang.mark_") {
        "je_sign_mark"
    } else if method.starts_with("kanzhang.") {
        "kanzhang"
    } else if method.starts_with("audipick.") {
        "audipick"
    } else if method.starts_with("ocr.") {
        "ocr"
    } else if method.starts_with("tbje_check.") {
        "tbje_check"
    } else if method.starts_with("fa.dep_") {
        "fa_dep_calc"
    } else if method.starts_with("fa.policy_") {
        "fa_policy_compare"
    } else if method.starts_with("fa.") {
        "fa_list"
    } else if method.starts_with("roll_forward.") {
        "audit_roll_forward"
    } else if method.starts_with("fx.") {
        "fx_audit"
    } else if method.starts_with("deposit.") {
        "deposit_interest"
    } else if method.starts_with("loan.") {
        "loan_interest"
    } else if method.starts_with("pdf2excel.") {
        "pdf_to_excel"
    } else if method.starts_with("fuzzy.") {
        "fuzzy_match"
    } else if method.starts_with("meeting.") {
        "meeting_minutes"
    } else {
        "Excel_Merger"
    }
}

fn print_event(value: Value) {
    println!("{}", value);
    let _ = std::io::stdout().flush();
}

#[cfg(windows)]
fn terminate_process_tree(child: &mut std::process::Child) {
    use std::os::windows::process::CommandExt;
    let _ = Command::new("taskkill.exe")
        .creation_flags(0x08000000)
        .args(["/PID", &child.id().to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
#[cfg(not(windows))]
fn terminate_process_tree(child: &mut std::process::Child) {
    let _ = child.kill();
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeParams {
    pub input_paths: Vec<String>,
    pub output_path: Option<String>,
    pub output_directory: Option<String>,
    #[serde(default = "default_output_format")]
    pub output_format: String,
    #[serde(default = "default_output_mode")]
    pub output_mode: String,
    #[serde(default = "default_direction")]
    pub direction: String,
    #[serde(default = "default_sheet_action")]
    pub sheet_action: String,
    #[serde(default)]
    pub target_sheets: Vec<String>,
    #[serde(default = "default_true")]
    pub add_hyperlinks: bool,
    /// 智能表头匹配计划（前端匹配网格确认后的最终映射）。仅纵向单表合并
    /// 消费；缺席时走原样堆叠，行为与旧版完全一致。
    #[serde(default)]
    pub header_matching: Option<crate::excel_header_match::HeaderMatchingPlan>,
}

fn default_output_format() -> String {
    "xlsx".into()
}
fn default_output_mode() -> String {
    "one_sheet".into()
}
fn default_direction() -> String {
    "vertical".into()
}
fn default_sheet_action() -> String {
    "default".into()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct InspectedFile {
    path: String,
    name: String,
    size: u64,
    sheets: Vec<String>,
    format: String,
    error: Option<String>,
}

#[derive(Debug, Clone)]
enum Cell {
    Empty,
    String(String),
    Float(f64),
    Int(i64),
    Bool(bool),
    DateTime(NaiveDateTime),
}

impl Cell {
    fn from_excel(value: &Data) -> Self {
        match value {
            Data::Empty => Self::Empty,
            Data::String(value) => Self::String(value.clone()),
            Data::Float(value) => Self::Float(*value),
            Data::Int(value) => Self::Int(*value),
            Data::Bool(value) => Self::Bool(*value),
            Data::DateTime(value) => value
                .as_datetime()
                .map(Self::DateTime)
                .unwrap_or_else(|| Self::Float(value.as_f64())),
            other => Self::String(other.to_string()),
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Cell::Empty) || matches!(self, Cell::String(value) if value.is_empty())
    }

    fn display(&self) -> String {
        match self {
            Cell::Empty => String::new(),
            Cell::String(value) => value.clone(),
            Cell::Float(value) => value.to_string(),
            Cell::Int(value) => value.to_string(),
            Cell::Bool(value) => value.to_string(),
            Cell::DateTime(value) => value.format("%Y-%m-%d %H:%M:%S").to_string(),
        }
    }

    fn is_number_like(&self) -> bool {
        match self {
            Cell::Float(_) | Cell::Int(_) => true,
            Cell::String(value) => value.replace(',', "").parse::<f64>().is_ok(),
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
struct SheetRows {
    file_path: PathBuf,
    file_name: String,
    sheet_name: String,
    include_sheet_column: bool,
    rows: Vec<Vec<Cell>>,
}

type Progress<'a> = &'a dyn Fn(&str, usize, usize, &str);

pub fn call(method: &str, params: Value) -> Result<Value, AppError> {
    match method {
        "excel_merger.scan_folder" => {
            let folder = required_string(&params, "folder")?;
            scan_folder(Path::new(&folder))
        }
        "excel_merger.expand_paths" => {
            let values = params
                .get("paths")
                .and_then(Value::as_array)
                .ok_or_else(|| error("INVALID_ARGUMENT", "请选择文件或文件夹。", None))?;
            let paths = values
                .iter()
                .filter_map(Value::as_str)
                .map(PathBuf::from)
                .collect::<Vec<_>>();
            let files = expand_paths(&paths);
            Ok(json!({"inputPaths": strings(&files), "fileCount": files.len()}))
        }
        "excel_merger.inspect" => {
            let paths = parse_input_paths(&params)?;
            inspect(&paths)
        }
        "excel_merger.match_preview" => match_preview(&params),
        "excel_merger.rematch" => {
            // 人工修正表头行/层数后按新表头重跑机器匹配，避免全部归零重来。
            // `aliases` 为匹配网格「重新匹配」时携带的本次人工配对（教材提示），
            // 与本机对照表合并后参与打分——只补未匹配列由前端状态保证。
            let template_headers = params
                .get("templateHeaders")
                .and_then(Value::as_array)
                .ok_or_else(|| error("INVALID_ARGUMENT", "缺少模板列。", None))?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let headers = params
                .get("headers")
                .and_then(Value::as_array)
                .ok_or_else(|| error("INVALID_ARGUMENT", "缺少文件表头。", None))?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let mut aliases = crate::excel_header_match::load_aliases();
            aliases.extend(
                params
                    .get("aliases")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                let source = item.get("source")?.as_str()?.trim().to_string();
                                let target = item.get("target")?.as_str()?.trim().to_string();
                                if source.is_empty() || target.is_empty() {
                                    None
                                } else {
                                    Some((source, target))
                                }
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
            );
            Ok(json!({
                "matches": crate::excel_header_match::match_columns(&template_headers, &headers, &aliases),
            }))
        }
        "excel_merger.alias_import" => {
            let path = required_string(&params, "path")?;
            import_aliases(Path::new(&path))
        }
        "excel_merger.alias_list" => {
            let aliases = crate::excel_header_match::load_aliases();
            Ok(json!({"aliases": aliases
                .iter()
                .map(|(source, target)| json!({"source": source, "target": target}))
                .collect::<Vec<_>>()}))
        }
        "excel_merger.alias_delete" => {
            let source = required_string(&params, "source")?;
            let target = required_string(&params, "target")?;
            let aliases = crate::excel_header_match::delete_alias(&source, &target);
            Ok(json!({"deleted": true, "aliases": aliases
                .iter()
                .map(|(source, target)| json!({"source": source, "target": target}))
                .collect::<Vec<_>>()}))
        }
        _ => Err(error(
            "METHOD_NOT_FOUND",
            "未找到 Excel 合并方法。",
            Some(method.into()),
        )),
    }
}

pub fn merge(
    params: Value,
    progress: Progress<'_>,
    cancel: Arc<AtomicBool>,
    pause: &PauseCheckpoint,
) -> Result<Value, AppError> {
    pause.wait()?;
    let params: MergeParams = serde_json::from_value(params).map_err(|e| {
        error(
            "INVALID_ARGUMENT",
            "Excel 合并参数不完整。",
            Some(e.to_string()),
        )
    })?;
    validate_params(&params)?;
    let inputs = normalize_files(
        &params
            .input_paths
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>(),
    )?;
    let output = resolve_output(&params, &inputs)?;
    let normalized_output = output.canonicalize().unwrap_or_else(|_| output.clone());
    if inputs
        .iter()
        .any(|input| input.canonicalize().unwrap_or_else(|_| input.clone()) == normalized_output)
    {
        return Err(error(
            "OUTPUT_OVERWRITES_INPUT",
            "输出文件不能覆盖输入文件。",
            Some(output.display().to_string()),
        ));
    }
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).map_err(io_error)?;
    }
    let working_output = partial_output_path(&output);
    let _ = fs::remove_file(&working_output);
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    progress("inspect", 0, inputs.len(), "正在检查输入文件…");

    let operation = (|| -> Result<Vec<String>, AppError> {
        if params.output_mode == "one_workbook" {
            merge_workbook_exact(&inputs, &working_output, &params, progress, &cancel)?;
            return Ok(Vec::new());
        }
        if params.direction == "vertical" {
            if working_output
                .extension()
                .and_then(|v| v.to_str())
                .is_some_and(|v| v.eq_ignore_ascii_case("csv"))
            {
                return write_vertical_csv_stream(
                    &inputs,
                    &working_output,
                    &params,
                    progress,
                    &cancel,
                );
            } else {
                return write_vertical_xlsx_stream(
                    &inputs,
                    &working_output,
                    &params,
                    progress,
                    &cancel,
                );
            }
        }
        let (sheets, warnings) = load_selected_sheets(&inputs, &params, progress, &cancel)?;
        if working_output
            .extension()
            .and_then(|v| v.to_str())
            .is_some_and(|v| v.eq_ignore_ascii_case("csv"))
        {
            write_horizontal_csv(&sheets, &working_output, progress, &cancel)?;
        } else {
            write_horizontal_xlsx(&sheets, &working_output, &params, progress, &cancel)?;
        }
        Ok(warnings)
    })();
    let mut warnings = match operation {
        Ok(warnings) => warnings,
        Err(err) => {
            let _ = fs::remove_file(&working_output);
            return Err(err);
        }
    };
    if output.exists() {
        fs::remove_file(&output).map_err(io_error)?;
    }
    fs::rename(&working_output, &output).map_err(io_error)?;
    pause.wait()?;
    progress("finalize", 1, 1, "正在完成并校验输出…");
    let header_matched = params.header_matching.is_some();
    if let Some(plan) = params.header_matching.as_ref() {
        if !plan.remember_aliases.is_empty() {
            // 匹配网格确认计划时始终携带人工配对（对照表隐身化，无勾选）：
            // 合并成功后写入本机对照表，下次匹配直接按机器绿采信。
            crate::excel_header_match::save_aliases(&plan.remember_aliases);
        }
    }
    // 随行对照表：每次成功导出都写一份到输出目录（精确到秒命名），
    // 换电脑导入即可复现本次匹配口径。失败只提示，不影响合并结果。
    let alias_sidecar = match write_alias_sidecar(&output) {
        Ok(path) => path,
        Err(err) => {
            warnings.push(err.user_message);
            None
        }
    };
    Ok(json!({
        "engine": "rust",
        "inputFiles": inputs.len(),
        "outputMode": params.output_mode,
        "direction": params.direction,
        "sheetAction": params.sheet_action,
        "targetSheets": params.target_sheets,
        "headerMatching": header_matched,
        "excelAutomation": params.output_mode == "one_workbook",
        "aliasTablePath": alias_sidecar,
        "warnings": warnings,
        "outputPaths": [output.to_string_lossy()]
    }))
}

fn scan_folder(root: &Path) -> Result<Value, AppError> {
    if !root.is_dir() {
        return Err(error(
            "PATH_NOT_FOUND",
            "找不到所选文件夹。",
            Some(root.display().to_string()),
        ));
    }
    let files = expand_paths(&[root.to_path_buf()]);
    Ok(
        json!({"folder": root.to_string_lossy(), "inputPaths": strings(&files), "fileCount": files.len()}),
    )
}

fn expand_paths(values: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for value in values {
        let candidates: Vec<PathBuf> = if value.is_dir() {
            let mut paths = WalkDir::new(value)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_file())
                .map(|e| e.into_path())
                .collect::<Vec<_>>();
            paths.sort_by_key(|path| path.to_string_lossy().to_lowercase());
            paths
        } else {
            vec![value.clone()]
        };
        for path in candidates {
            if !supported(&path) || !path.is_file() {
                continue;
            }
            let key = path.to_string_lossy().to_lowercase();
            if seen.insert(key) {
                files.push(path);
            }
        }
    }
    files
}

fn inspect(paths: &[PathBuf]) -> Result<Value, AppError> {
    let files = normalize_files(paths)?;
    let mut rows = Vec::new();
    let mut available = Vec::<String>::new();
    for path in files {
        let mut sheets = Vec::new();
        let mut issue = None;
        let text_input = is_text(&path);
        if !text_input {
            match crate::disk_table::workbook_sheets(&path, None) {
                Ok((_, names)) => sheets = names,
                Err(err) => issue = Some(format!("无法读取工作簿：{}", err.user_message)),
            }
        }
        for sheet in &sheets {
            if !available.contains(sheet) {
                available.push(sheet.clone());
            }
        }
        rows.push(InspectedFile {
            format: if text_input {
                "分隔文本"
            } else if issue.is_some() {
                "格式未识别"
            } else {
                "Excel 工作簿"
            }
            .into(),
            path: path.to_string_lossy().into_owned(),
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            size: fs::metadata(&path).map(|v| v.len()).unwrap_or(0),
            sheets,
            error: issue,
        });
    }
    Ok(
        json!({"fileCount": rows.len(), "files": rows, "availableSheets": available, "engine": "rust"}),
    )
}

/// 智能表头匹配：读模板与各文件表头（自动识别表头行、拍平两层表头），
/// 给出每个文件每列 → 模板列的匹配建议与数据预览。同步直调（秒级，
/// 只读前若干行），前端进匹配网格前调用。
fn match_preview(params: &Value) -> Result<Value, AppError> {
    use crate::excel_header_match::{
        detect_header_with_merges, load_aliases, match_columns,
    };

    const PREVIEW_ROWS: usize = 34;
    const DATA_PREVIEW_ROWS: usize = 3;

    let paths = parse_input_paths(params)?;
    if paths.is_empty() {
        return Err(error("INVALID_ARGUMENT", "请先添加输入文件。", None));
    }
    let inputs = normalize_files(&paths)?;
    let sheet_action = params
        .get("sheetAction")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let target_sheets: Vec<String> = params
        .get("targetSheets")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if !matches!(
        sheet_action.as_str(),
        "default" | "match_selected" | "merge_all"
    ) {
        return Err(error(
            "MERGER_SHEET_ACTION_INVALID",
            "Sheet 范围不正确。",
            None,
        ));
    }
    if sheet_action == "match_selected" && target_sheets.is_empty() {
        return Err(error(
            "MERGER_SHEETS_REQUIRED",
            "请至少选择一个 Sheet。",
            None,
        ));
    }
    let probe = MergeParams {
        input_paths: Vec::new(),
        output_path: None,
        output_directory: None,
        output_format: "xlsx".into(),
        output_mode: "one_sheet".into(),
        direction: "vertical".into(),
        sheet_action: sheet_action.clone(),
        target_sheets: target_sheets.clone(),
        add_hyperlinks: false,
        header_matching: None,
    };

    // 模板文件：显式指定的路径存在但不输入清单里 = 外部模板（只借表头）；
    // 否则默认第一个输入文件。
    let template_path = params
        .get("templatePath")
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .unwrap_or_else(|| inputs[0].clone());
    let external = !inputs.iter().any(|path| path == &template_path);

    let header_detection_json = |detection: &Option<crate::excel_header_match::HeaderDetection>,
                                 fallback_row: usize, confirmed_empty: bool|
     -> Value {
        match detection {
            Some(detection) => json!({
                "kind": detection.kind,
                "headerRow": detection.header_row,
                "headerRowsCount": detection.header_rows_count,
                "confidence": detection.confidence,
                "needsReview": detection.needs_review,
            }),
            None => json!({
                "kind": if confirmed_empty { "empty" } else { "uncertain" },
                "headerRow": fallback_row,
                "headerRowsCount": 1,
                "confidence": 0.0,
                "needsReview": !confirmed_empty,
            }),
        }
    };

    // 基准由文件 + Sheet 唯一确定；显式选表必须精确读取，不能回退首表。
    let requested_sheet = params
        .get("templateSheet")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let mut template_sheet = if is_text(&template_path) {
        if requested_sheet.is_some_and(|name| name != "CSV") {
            return Err(error("SHEET_READ_FAILED", "文本文件仅支持 CSV 工作表。", None));
        }
        "CSV".to_string()
    } else {
        let (_, names) = crate::disk_table::workbook_sheets(&template_path, None).map_err(|err| {
            error("WORKBOOK_READ_FAILED", &format!("无法读取基准工作簿：{}", err.user_message), None)
        })?;
        match requested_sheet {
            Some(name) if names.iter().any(|sheet| sheet == name) => name.to_string(),
            Some(name) => return Err(error(
                "SHEET_READ_FAILED",
                &format!("基准工作簿中未找到工作表「{name}」，请重新选择。"),
                Some(template_path.display().to_string()),
            )),
            None => {
                let candidates = if external { names } else { target_sheet_names(&names, &probe) };
                candidates.first().cloned().ok_or_else(|| error(
                    "MERGER_NO_TARGET_SHEET", "基准工作簿中没有符合条件的工作表。", None,
                ))?
            }
        }
    };
    let (mut template_rows, mut template_merges) =
        read_sheet_preview_rows(&template_path, Some(&template_sheet), PREVIEW_ROWS)?;
    if requested_sheet.is_none() && !is_text(&template_path)
        && detect_header_with_merges(&display_rows(&template_rows), &template_merges)
            .is_none_or(|d| d.header_rows_count == 0) {
        let (_, names) = crate::disk_table::workbook_sheets(&template_path, None)?;
        let candidates = if external { names } else { target_sheet_names(&names, &probe) };
        for name in candidates {
            let (rows, merges) = read_sheet_preview_rows(&template_path, Some(&name), PREVIEW_ROWS)?;
            if detect_header_with_merges(&display_rows(&rows), &merges).is_some_and(|d| d.header_rows_count > 0) {
                template_sheet = name; template_rows = rows; template_merges = merges; break;
            }
        }
    }
    let template_detection = detect_header_with_merges(&display_rows(&template_rows), &template_merges);
    if template_detection.as_ref().is_some_and(|d| d.header_rows_count == 0) {
        return Err(error("HEADER_TEMPLATE_UNREADABLE", "该工作表是参数／说明页，没有常规表头。请选择数据表作为基准。", None));
    }
    let template_headers = flattened_headers(&template_rows, &template_detection);
    if template_headers
        .iter()
        .all(|header| header.trim().is_empty())
    {
        return Err(error(
            "HEADER_TEMPLATE_UNREADABLE",
            "无法识别模板文件的表头，请换一个模板或检查文件内容。",
            Some(template_path.display().to_string()),
        ));
    }

    let aliases = load_aliases();
    // 原始行（display 后）随预览返回：前端人工修正表头行/层数时本地重新
    // 拍平表头，不必回后端再读一遍文件。
    let raw_rows_json = |rows: &[Vec<Cell>]| -> Vec<Vec<String>> {
        rows.iter()
            .map(|row| row.iter().map(Cell::display).collect())
            .collect()
    };
    let mut file_rows = Vec::new();
    for path in &inputs {
        let name = file_name(path);
        if is_text(path) {
            let (rows, merges) = read_sheet_preview_rows(path, None, PREVIEW_ROWS)?;
            let detection = detect_header_with_merges(&display_rows(&rows), &merges);
            let headers = flattened_headers(&rows, &detection);
            let skip = detection
                .as_ref()
                .map(|d| d.header_row + d.header_rows_count)
                .unwrap_or(0);
            let preview = rows
                .iter()
                .skip(skip)
                .take(DATA_PREVIEW_ROWS)
                .map(|row| row.iter().map(Cell::display).collect::<Vec<_>>())
                .collect::<Vec<_>>();
            let matches = if detection.as_ref().is_some_and(|d| d.header_rows_count == 0) {
                headers.iter().map(|_| crate::excel_header_match::ColumnMatch {
                    target: None, confidence: 0.0, reason: "无常规表头，从首行原样保留".into(),
                }).collect()
            } else { match_columns(&template_headers, &headers, &aliases) };
            file_rows.push(json!({
                "path": path.to_string_lossy(), "name": name, "sheet": "CSV",
                "headers": headers,
                "detection": header_detection_json(&detection, 0, rows.is_empty()),
                "matches": matches,
                "preview": preview,
                "rawRows": raw_rows_json(&rows),
            }));
            continue;
        }
        let (_, all_names) = match crate::disk_table::workbook_sheets(path, None) {
            Ok(names) => names,
            Err(err) => {
                return Err(error(
                    "WORKBOOK_READ_FAILED",
                    &format!("无法读取工作簿：{}", err.user_message),
                    Some(path.display().to_string()),
                ));
            }
        };
        let names = target_sheet_names(&all_names, &probe);
        if names.is_empty() {
            return Err(error(
                "MERGER_NO_TARGET_SHEET",
                &format!("{name}：未找到符合条件的 Sheet"),
                None,
            ));
        }
        for sheet in names {
            let (rows, merges) = read_sheet_preview_rows(path, Some(&sheet), PREVIEW_ROWS)?;
            let detection = detect_header_with_merges(&display_rows(&rows), &merges);
            let headers = flattened_headers(&rows, &detection);
            let skip = detection
                .as_ref()
                .map(|d| d.header_row + d.header_rows_count)
                .unwrap_or(0);
            let preview = rows
                .iter()
                .skip(skip)
                .take(DATA_PREVIEW_ROWS)
                .map(|row| row.iter().map(Cell::display).collect::<Vec<_>>())
                .collect::<Vec<_>>();
            let matches = if detection.as_ref().is_some_and(|d| d.header_rows_count == 0) {
                headers.iter().map(|_| crate::excel_header_match::ColumnMatch {
                    target: None, confidence: 0.0, reason: "无常规表头，从首行原样保留".into(),
                }).collect()
            } else { match_columns(&template_headers, &headers, &aliases) };
            file_rows.push(json!({
                "path": path.to_string_lossy(), "name": name, "sheet": sheet,
                "headers": headers,
                "detection": header_detection_json(&detection, 0, rows.is_empty()),
                "matches": matches,
                "preview": preview,
                "rawRows": raw_rows_json(&rows),
            }));
        }
    }

    Ok(json!({
        "engine": "rust",
        "template": {
            "path": template_path.to_string_lossy(),
            "name": file_name(&template_path),
            "sheet": template_sheet,
            "headers": template_headers,
            "detection": header_detection_json(&template_detection, 0, template_rows.is_empty()),
            "external": external,
            "rawRows": raw_rows_json(&template_rows),
        },
        "rows": file_rows,
        "aliases": aliases.iter().map(|(s, t)| json!({"source": s, "target": t})).collect::<Vec<_>>(),
    }))
}

/// 只读一个 Sheet（或文本文件）的前 `limit` 个物理行。公共结构判定不再
/// 需要合并区域，保留空清单以兼容调用形状；省略 Sheet 时沿用首张表。
fn read_sheet_preview_rows(
    path: &Path,
    sheet: Option<&str>,
    limit: usize,
) -> Result<(Vec<Vec<Cell>>, Vec<(u32, u32, u32, u32)>), AppError> {
    // 表头判定已统一为公共结构候选，合并区域参数不再参与判断。
    // 不为尾部的 mergeCells 解析整张表；目录、前部行和同源基准均复用有界缓存。
    let (_, names) = crate::disk_table::workbook_sheets(path, sheet)?;
    let selected = sheet.or_else(|| names.first().map(String::as_str));
    let (_, _, mut rows) = crate::disk_table::preview_source(path, selected, limit)?;
    if !is_text(path) {
        for row in &mut rows {
            row.truncate(row.iter().rposition(|cell| !cell.is_empty()).map_or(0, |col| col + 1));
        }
    }
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let rows = rows.into_iter().map(|mut row| {
        row.resize(width, String::new());
        row.into_iter().map(Cell::String).collect()
    }).collect();
    Ok((rows, Vec::new()))
}

#[test]
fn excel_preview_does_not_parse_tail_or_change_header_cells() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("合并预览.xlsx");
    crate::table_read_cache::workbook_with_bad_tail(&path, &["资产编号", "资产名称", "原值"]);
    let (rows, _) = read_sheet_preview_rows(&path, Some("数据"), 34).unwrap();
    assert_eq!(rows.len(), 34);
    assert_eq!(display_rows(&rows)[0], ["资产编号", "资产名称", "原值"]);
    assert!(read_sheet_preview_rows(&path, Some("不存在"), 34).is_err());
}

#[test]
fn excel_preview_date_header_matches_export_snapshot_display() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("日期表头.xlsx");
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    let date = rust_xlsxwriter::ExcelDateTime::from_ymd(2025, 12, 31).unwrap();
    sheet.write_datetime_with_format(0, 0, &date,
        &rust_xlsxwriter::Format::new().set_num_format("yyyy-mm-dd")).unwrap();
    sheet.write_string(0, 1, "金额").unwrap();
    sheet.write_string(1, 0, "资产A").unwrap();
    workbook.save(&path).unwrap();
    let (preview, _) = read_sheet_preview_rows(&path, None, 34).unwrap();
    let mut book = open_workbook_auto(&path).unwrap();
    let range = book.worksheet_range("Sheet1").unwrap();
    let formal = physical_cell_rows(&range, None);
    assert_eq!(display_rows(&preview), display_rows(&formal));
}

/// Calamine 的 range 从首个非空格开始；预览和导出均恢复物理行列。
fn physical_cell_rows(range: &calamine::Range<Data>, limit: Option<usize>) -> Vec<Vec<Cell>> {
    let cap = limit.unwrap_or(usize::MAX);
    let (start_row, start_col) = range.start().unwrap_or((0, 0));
    let mut rows = vec![Vec::new(); (start_row as usize).min(cap)];
    let remaining = cap.saturating_sub(rows.len());
    rows.extend(range.rows().take(remaining).map(|row| {
        let mut cells = vec![Cell::String(String::new()); start_col as usize];
        cells.extend(row.iter().map(Cell::from_excel));
        cells
    }));
    rows
}

fn display_rows(rows: &[Vec<Cell>]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| row.iter().map(Cell::display).collect())
        .collect()
}

/// 按探测结果取拍平后的表头：两层用第二层行拍平，单层直接取该行。
fn flattened_headers(
    rows: &[Vec<Cell>],
    detection: &Option<crate::excel_header_match::HeaderDetection>,
) -> Vec<String> {
    let Some(detection) = detection else {
        return Vec::new();
    };
    let as_strings = |row: &[Cell]| -> Vec<String> { row.iter().map(Cell::display).collect() };
    if detection.header_rows_count == 0 {
        return (0..rows.iter().map(Vec::len).max().unwrap_or(0))
            .map(|i| format!("原样列{}", i + 1)).collect();
    }
    if detection.header_rows_count >= 2 {
        let first = rows
            .get(detection.header_row)
            .map(|row| as_strings(row))
            .unwrap_or_default();
        let second = rows
            .get(detection.header_row + 1)
            .map(|row| as_strings(row))
            .unwrap_or_default();
        crate::excel_header_match::flatten_two_layer(&first, &second)
    } else {
        crate::excel_header_match::single_layer_headers(
            &rows.get(detection.header_row).map(|row| as_strings(row)).unwrap_or_default(),
        )
    }
}

fn load_selected_sheets(
    inputs: &[PathBuf],
    params: &MergeParams,
    progress: Progress<'_>,
    cancel: &AtomicBool,
) -> Result<(Vec<SheetRows>, Vec<String>), AppError> {
    let mut result = Vec::new();
    let mut warnings = Vec::new();
    for (index, path) in inputs.iter().enumerate() {
        check_cancel(cancel)?;
        progress(
            "read",
            index,
            inputs.len(),
            &format!("正在读取：{}", file_name(path)),
        );
        if is_text(path) {
            let mut rows = Vec::new();
            let read = for_each_text_row_reported(path, cancel, |row| {
                rows.push(row);
                Ok(())
            });
            match read {
                Ok(report) => {
                    if report.replaced_chars > 0 {
                        warnings.push(replaced_chars_warning(path, report.replaced_chars));
                    }
                    result.push(SheetRows {
                        file_path: path.clone(),
                        file_name: file_name(path),
                        sheet_name: "CSV".into(),
                        include_sheet_column: params.sheet_action != "default",
                        rows,
                    })
                }
                Err(err) if err.code == "JOB_CANCELLED" => return Err(err),
                Err(err) => warnings.push(format!("{}: {}", file_name(path), err.user_message)),
            }
            continue;
        }
        let mut workbook = match open_workbook_auto(path) {
            Ok(workbook) => workbook,
            Err(err) => {
                warnings.push(format!("{}: 无法读取工作簿（{err}）", file_name(path)));
                continue;
            }
        };
        let names = target_sheet_names(&workbook.sheet_names(), params);
        if names.is_empty() {
            warnings.push(format!("{}: 未找到符合条件的 Sheet", file_name(path)));
            continue;
        }
        let include_sheet = names.len() > 1 || params.sheet_action != "default";
        for name in names {
            check_cancel(cancel)?;
            let range = match workbook.worksheet_range(&name) {
                Ok(range) => range,
                Err(err) => {
                    warnings.push(format!("{} / {}: 无法读取（{err}）", file_name(path), name));
                    continue;
                }
            };
            let rows = if params.header_matching.is_some() {
                physical_cell_rows(&range, None)
            } else {
                range.rows().map(|row| row.iter().map(Cell::from_excel).collect()).collect()
            };
            result.push(SheetRows {
                file_path: path.clone(),
                file_name: file_name(path),
                sheet_name: name,
                include_sheet_column: include_sheet,
                rows,
            });
        }
    }
    if result.iter().all(|sheet| sheet.rows.is_empty()) {
        return Err(no_data_error(&warnings));
    }
    Ok((result, warnings))
}

fn write_vertical_xlsx_stream(
    inputs: &[PathBuf],
    output: &Path,
    params: &MergeParams,
    progress: Progress<'_>,
    cancel: &AtomicBool,
) -> Result<Vec<String>, AppError> {
    let mut workbook = Workbook::new();
    let mut sheet_no = 1usize;
    let mut worksheet = new_constant_sheet(&mut workbook, sheet_no)?;
    let mut out_row = 0usize;
    let mut wrote = false;
    let mut warnings = Vec::new();
    let matched = prepare_matched_layout(inputs, params, progress, cancel, &mut warnings)?;
    if matched.is_some() {
        // 匹配模式固定输出「来源文件 + 来源Sheet + 模板列 + 独立列」，只保留
        // 一行表头；各文件的表头行由计划携带，不再混入数据。
        write_matched_header(&mut worksheet, 0, matched.as_ref().unwrap())?;
        out_row = 1;
    }
    for (file_index, path) in inputs.iter().enumerate() {
        check_cancel(cancel)?;
        progress(
            "read",
            file_index,
            inputs.len(),
            &format!("正在流式读取：{}", file_name(path)),
        );
        if is_text(path) {
            let source = text_source(path, params);
            let assignment = matched
                .as_ref()
                .and_then(|layout| layout.assignment(path, "CSV"));
            let assignment_pos = matched
                .as_ref()
                .and_then(|layout| layout.assignment_position(path, "CSV"));
            let skip = require_assignment(
                &matched,
                path,
                "CSV",
                assignment.map(|a| a.header_row + a.header_rows_count),
            )?;
            let mut count = 0usize;
            let mut reorder_buffer = Vec::new();
            // 预览确认后文件可能被改动：跳过表头前的行时顺手收集当前表头，
            // 与计划快照比对，不一致宁可停下也不按旧列位错排。
            let mut snapshot = HeaderSnapshot::new(assignment, path, "CSV");
            let report = for_each_text_row_reported(path, cancel, |row| {
                if count < skip {
                    count += 1;
                    snapshot.push(&row)?;
                    return Ok(());
                }
                count += 1;
                if row.iter().any(|cell| !cell.is_empty()) {
                    if let (Some(layout), Some(assignment), Some(pos)) =
                        (matched.as_ref(), assignment, assignment_pos)
                    {
                        reorder_matched_row(&mut reorder_buffer, &row, assignment, pos, layout)?;
                        write_matched_vertical_row(
                            &mut workbook,
                            &mut worksheet,
                            &mut sheet_no,
                            &mut out_row,
                            &source,
                            &reorder_buffer,
                            layout,
                            params,
                            cancel,
                        )?;
                    } else if matched.is_none() {
                        write_vertical_row(
                            &mut workbook,
                            &mut worksheet,
                            &mut sheet_no,
                            &mut out_row,
                            &source,
                            row.iter(),
                            params,
                            cancel,
                        )?;
                    }
                    wrote = true;
                }
                Ok(())
            })?;
            if report.replaced_chars > 0 {
                warnings.push(replaced_chars_warning(path, report.replaced_chars));
            }
            continue;
        }
        let mut source_workbook = match open_workbook_auto(path) {
            Ok(value) => value,
            Err(err) => {
                warnings.push(format!("{}: 无法读取工作簿（{err}）", file_name(path)));
                continue;
            }
        };
        let names = target_sheet_names(&source_workbook.sheet_names(), params);
        if names.is_empty() {
            warnings.push(format!("{}: 未找到符合条件的 Sheet", file_name(path)));
            continue;
        }
        let include_sheet = names.len() > 1 || params.sheet_action != "default";
        for name in names {
            check_cancel(cancel)?;
            progress(
                "read",
                file_index,
                inputs.len(),
                &format!("正在流式处理：{} / {}", file_name(path), name),
            );
            let range = match source_workbook.worksheet_range(&name) {
                Ok(v) => v,
                Err(err) => {
                    warnings.push(format!("{} / {}: 无法读取（{err}）", file_name(path), name));
                    continue;
                }
            };
            let source = SheetRows {
                file_path: path.clone(),
                file_name: file_name(path),
                sheet_name: name.clone(),
                include_sheet_column: include_sheet,
                rows: Vec::new(),
            };
            let assignment = matched
                .as_ref()
                .and_then(|layout| layout.assignment(path, &name));
            let assignment_pos = matched
                .as_ref()
                .and_then(|layout| layout.assignment_position(path, &name));
            let skip = require_assignment(
                &matched,
                path,
                &name,
                assignment.map(|a| a.header_row + a.header_rows_count),
            )?;
            if let (Some(layout), Some(assignment), Some(position)) =
                (matched.as_ref(), assignment, assignment_pos)
            {
                let current = display_rows(&physical_cell_rows(
                    &range, Some(assignment.header_row + assignment.header_rows_count),
                )).into_iter().skip(assignment.header_row).collect::<Vec<_>>();
                verify_current_headers(&current, path, &name, assignment, layout.confirmed_widths[position])?;
            }
            let mut reorder_buffer = Vec::new();
            let (start_row, start_col) = range.start().unwrap_or((0, 0));
            for (row_index, data_row) in range.rows().enumerate() {
                if row_index + (start_row as usize) < skip {
                    continue;
                }
                if !data_row.iter().any(|cell| {
                    !matches!(cell, Data::Empty) && !matches!(cell, Data::String(v) if v.is_empty())
                }) {
                    continue;
                }
                let mut cells = vec![Cell::String(String::new());
                    if matched.is_some() { start_col as usize } else { 0 }];
                cells.extend(data_row.iter().map(Cell::from_excel));
                if let (Some(layout), Some(assignment), Some(pos)) =
                    (matched.as_ref(), assignment, assignment_pos)
                {
                    reorder_matched_row(&mut reorder_buffer, &cells, assignment, pos, layout)?;
                    write_matched_vertical_row(
                        &mut workbook,
                        &mut worksheet,
                        &mut sheet_no,
                        &mut out_row,
                        &source,
                        &reorder_buffer,
                        layout,
                        params,
                        cancel,
                    )?;
                } else if matched.is_none() {
                    write_vertical_row(
                        &mut workbook,
                        &mut worksheet,
                        &mut sheet_no,
                        &mut out_row,
                        &source,
                        cells.iter(),
                        params,
                        cancel,
                    )?;
                }
                wrote = true;
            }
        }
    }
    if !wrote {
        return Err(no_data_error(&warnings));
    }
    if params.add_hyperlinks && (sheet_no > 0 || out_row > EXCEL_MAX_HYPERLINKS) {
        warnings.push(format!(
            "每张工作表最多 {EXCEL_MAX_HYPERLINKS} 个超链接，超出部分的来源文件已改为纯文本，文件仍可正常打开。"
        ));
    }
    if let Some(layout) = &matched {
        write_match_log_sheet(&mut workbook, layout)?;
    }
    workbook.push_worksheet(worksheet);
    workbook.save(output).map_err(xlsx_error)?;
    Ok(warnings)
}

/// 匹配模式启用时，输入的每个目标 Sheet 必须有映射计划——缺了宁可报错
/// 让用户重做预览，也不能不重排就落盘造成列错位。返回应跳过的行数
/// （表头行之前 + 表头本身）。
fn require_assignment(
    matched: &Option<MatchedLayout>,
    path: &Path,
    sheet: &str,
    skip: Option<usize>,
) -> Result<usize, AppError> {
    match (&matched, skip) {
        (Some(_), Some(skip)) => Ok(skip),
        (Some(_), None) => Err(error(
            "HEADER_PLAN_MISSING",
            &format!(
                "「{} / {}」不在智能表头匹配计划中，请返回匹配界面重新确认。",
                file_name(path),
                sheet
            ),
            Some(path.display().to_string()),
        )),
        (None, _) => Ok(0),
    }
}

/// 把当前文件读到的表头行（display 后）按计划层数拍平，与预览快照比对。
/// 表头列名或列数任何不同都判定"文件在预览后被改动"，中止合并——按旧
/// 列位继续重排只会整表错位落盘。
fn verify_current_headers(
    current_rows: &[Vec<String>],
    path: &Path,
    sheet: &str,
    assignment: &crate::excel_header_match::FileAssignment,
    confirmed_width: usize,
) -> Result<(), AppError> {
    // 无表头页从首行保留，不能拿占位列名去和参数内容复核。
    if assignment.header_rows_count == 0 { return Ok(()); }
    // 从已确认的列位恢复尾部空格，避免整表范围或样式空格改变表头列宽。
    let rows = current_rows.iter().map(|row| {
        let mut cells = row[..row.len().min(confirmed_width)].to_vec();
        cells.resize(confirmed_width, String::new());
        cells
    }).collect::<Vec<_>>();
    let flattened = if assignment.header_rows_count >= 2 {
        crate::excel_header_match::flatten_two_layer(
            rows.first().map(Vec::as_slice).unwrap_or(&[]),
            rows.get(1).map(Vec::as_slice).unwrap_or(&[]),
        )
    } else {
        crate::excel_header_match::single_layer_headers(
            rows.first().map(Vec::as_slice).unwrap_or(&[]),
        )
    };
    let same = current_rows.len() == assignment.header_rows_count
        && !current_rows.iter().any(|row| row.iter().skip(confirmed_width).any(|cell| !cell.is_empty()))
        && flattened.len() == confirmed_width
        && flattened
            .iter()
            .zip(&assignment.headers[..confirmed_width])
            .all(|(a, b)| a.trim() == b.trim());
    if same {
        return Ok(());
    }
    Err(error(
        "HEADER_PLAN_STALE",
        &format!(
            "「{} / {}」合并时读取到的表头与已确认表头不同，已停止导出以避免错列。请返回匹配网格核对表头行与层数后重试。",
            file_name(path),
            sheet
        ),
        Some(path.display().to_string()),
    ))
}

/// 文本文件的流式快照复核：跳过表头前的行时逐行收集，收齐即比对。
struct HeaderSnapshot<'a> {
    assignment: Option<&'a crate::excel_header_match::FileAssignment>,
    path: PathBuf,
    sheet: String,
    rows: Vec<Vec<String>>,
    seen: usize,
}

impl<'a> HeaderSnapshot<'a> {
    fn new(
        assignment: Option<&'a crate::excel_header_match::FileAssignment>,
        path: &Path,
        sheet: &str,
    ) -> HeaderSnapshot<'a> {
        HeaderSnapshot {
            assignment,
            path: path.to_path_buf(),
            sheet: sheet.to_string(),
            rows: Vec::new(),
            seen: 0,
        }
    }

    fn push(&mut self, row: &[Cell]) -> Result<(), AppError> {
        let Some(assignment) = self.assignment else {
            return Ok(());
        };
        let row_index = self.seen;
        self.seen += 1;
        if row_index < assignment.header_row {
            return Ok(());
        }
        if self.rows.len() >= assignment.header_rows_count {
            return Ok(());
        }
        self.rows.push(row.iter().map(Cell::display).collect());
        if self.rows.len() == assignment.header_rows_count {
            verify_current_headers(&self.rows, &self.path, &self.sheet, assignment, assignment.headers.len())?;
        }
        Ok(())
    }
}

/// 智能表头匹配的输出布局：模板列在前、独立列（跨文件同名合一）在后。
/// 独立列落位只认 `independent_slots`（计划 assignment 下标 + 源列下标 →
/// 独立列下标）——不按名字反查：同文件重名列会互相覆盖、手动移入未匹配
/// 区的模板同名列会因改名而查空，都是静默丢数据。
struct MatchedLayout {
    ordered: Vec<crate::excel_header_match::FileAssignment>,
    index: HashMap<(String, String), usize>,
    confirmed_widths: Vec<usize>,
    template_headers: Vec<String>,
    independent: Vec<String>,
    independent_slots: HashMap<(usize, usize), usize>,
}

impl MatchedLayout {
    fn assignment(
        &self,
        path: &Path,
        sheet: &str,
    ) -> Option<&crate::excel_header_match::FileAssignment> {
        self.index
            .get(&(path.to_string_lossy().to_lowercase(), sheet.to_string()))
            .map(|&i| &self.ordered[i])
    }

    fn assignment_position(&self, path: &Path, sheet: &str) -> Option<usize> {
        self.index
            .get(&(path.to_string_lossy().to_lowercase(), sheet.to_string()))
            .copied()
    }
}

fn build_matched_layout(
    plan: &crate::excel_header_match::HeaderMatchingPlan,
) -> Result<MatchedLayout, AppError> {
    let mut ordered = Vec::new();
    let mut index = HashMap::new();
    let mut independent: Vec<String> = Vec::new();
    // 输出列名 → 独立列下标：跨文件同名独立列并进同一列。
    let mut by_name: HashMap<String, usize> = HashMap::new();
    let mut slots: HashMap<(usize, usize), usize> = HashMap::new();
    for (assignment_index, assignment) in plan.assignments.iter().enumerate() {
        // 本文件内同名列各自成列（并进一列会互相覆盖），从第二个起加序号。
        let mut seen_in_file: HashMap<String, usize> = HashMap::new();
        // 独立列按用户在未匹配区排好的顺序落位（independent_order），
        // 未列出的列垫在后面按源顺序——排序即输出顺序。
        let mut independent_columns: Vec<&crate::excel_header_match::ColumnDecision> =
            assignment.columns.iter().collect();
        independent_columns.sort_by_key(|column| {
            let position = assignment
                .independent_order
                .iter()
                .position(|&source| source == column.source);
            (position.unwrap_or(usize::MAX), column.source)
        });
        for column in independent_columns {
            if column.discard || column.target.is_some() {
                continue;
            }
            let base = assignment
                .headers
                .get(column.source)
                .cloned()
                .unwrap_or_default();
            if base.trim().is_empty() {
                continue;
            }
            let occurrence = seen_in_file.entry(base.clone()).or_insert(0);
            *occurrence += 1;
            let mut candidate = if *occurrence == 1 {
                base.clone()
            } else {
                format!("{base}({occurrence})")
            };
            // 与模板列同名（用户手动移入未匹配区的场景）加标记后缀，既不
            // 撞模板列名，也保证数据有自己的落位。
            if plan
                .template_headers
                .iter()
                .any(|header| header == &candidate)
            {
                candidate = format!("{candidate}(独立)");
            }
            let slot = match by_name.get(&candidate) {
                Some(&slot) => slot,
                None => {
                    independent.push(candidate.clone());
                    let slot = independent.len() - 1;
                    by_name.insert(candidate, slot);
                    slot
                }
            };
            slots.insert((assignment_index, column.source), slot);
        }
        index.insert(
            (assignment.path.to_lowercase(), assignment.sheet.clone()),
            ordered.len(),
        );
        ordered.push(assignment.clone());
    }
    Ok(MatchedLayout {
        confirmed_widths: ordered.iter().map(|assignment| assignment.headers.len()).collect(),
        ordered,
        index,
        template_headers: plan.template_headers.clone(),
        independent,
        independent_slots: slots,
    })
}

/// 写出 XLSX/CSV 表头前确认有哪些正文列落在预览窗口之外。
fn prepare_matched_layout(
    inputs: &[PathBuf],
    params: &MergeParams,
    progress: Progress<'_>,
    cancel: &AtomicBool,
    warnings: &mut Vec<String>,
) -> Result<Option<MatchedLayout>, AppError> {
    let Some(plan) = &params.header_matching else { return Ok(None); };
    let mut layout = build_matched_layout(plan)?;
    let mut output_names: HashSet<String> = layout.template_headers.iter()
        .chain(&layout.independent).cloned().collect();
    for (file_index, path) in inputs.iter().enumerate() {
        check_cancel(cancel)?;
        if is_text(path) { continue; }
        progress("inspect", file_index, inputs.len(), &format!("正在核对合并列：{}", file_name(path)));
        let Ok(mut workbook) = open_workbook_auto(path) else { continue; };
        for sheet in target_sheet_names(&workbook.sheet_names(), params) {
            check_cancel(cancel)?;
            let Some(position) = layout.assignment_position(path, &sheet) else { continue; };
            let assignment = &mut layout.ordered[position];
            if assignment.header_rows_count == 0 { continue; }
            let first_data_row = assignment.header_row + assignment.header_rows_count;
            let occupied = unplanned_workbook_columns(&mut workbook, &sheet, first_data_row, assignment.headers.len(), cancel)?;
            let mut added = Vec::new();
            for source in occupied {
                if source >= EXCEL_MAX_COLS {
                    return Err(error("EXCEL_COLUMN_LIMIT", "合并结果超过 Excel 最大列数。", None));
                }
                let letter = rust_xlsxwriter::utility::column_number_to_name(source as u16);
                let label = format!("附加列 {letter}");
                assignment.headers.resize(source + 1, String::new());
                assignment.headers[source] = label.clone();
                let target = if plan.original_order {
                    while layout.template_headers.len() <= source {
                        let physical = rust_xlsxwriter::utility::column_number_to_name(layout.template_headers.len() as u16);
                        layout.template_headers.push(format!("附加列 {physical}"));
                    }
                    Some(source)
                } else {
                    let mut name = label.clone();
                    let mut suffix = 2;
                    while !output_names.insert(name.clone()) {
                        name = format!("{label}({suffix})");
                        suffix += 1;
                    }
                    layout.independent_slots.insert((position, source), layout.independent.len());
                    layout.independent.push(name);
                    None
                };
                assignment.columns.push(crate::excel_header_match::ColumnDecision {
                    source, target, discard: false, manual: false, reason: "预览范围外的正文列".into(),
                });
                added.push(letter);
            }
            if !added.is_empty() {
                warnings.push(format!("「{} / {}」已保留预览范围外有数据的列：{}。", file_name(path), sheet, added.join("、")));
            }
        }
    }
    Ok(Some(layout))
}

fn unplanned_workbook_columns(
    workbook: &mut Sheets<BufReader<fs::File>>,
    sheet: &str,
    first_data_row: usize,
    first_tail_column: usize,
    cancel: &AtomicBool,
) -> Result<BTreeSet<usize>, AppError> {
    let mut occupied = BTreeSet::new();
    if let Sheets::Xlsx(book) = workbook {
        // 复用导出解析器的单元格读法。声明的 dimension 可能偏小，
        // 必须扫描实际物理列；只记录有值的列号，避免再物化一张大表。
        let Ok(mut cells) = book.worksheet_cells_reader(sheet) else { return Ok(occupied); };
        for index in 0usize.. {
            if index % 4096 == 0 { check_cancel(cancel)?; }
            let cell = match cells.next_cell() {
                Ok(Some(cell)) => cell,
                Ok(None) => break,
                // 正式读取仍会报告这张工作表读取失败。
                Err(_) => return Ok(BTreeSet::new()),
            };
            let (row, col) = cell.get_position();
            if row as usize >= first_data_row && col as usize >= first_tail_column
                && !matches!(cell.get_value(), DataRef::Empty)
                && !matches!(cell.get_value(), DataRef::String(value) if value.is_empty())
                && !matches!(cell.get_value(), DataRef::SharedString(value) if value.is_empty())
            {
                occupied.insert(col as usize);
            }
        }
    } else {
        let Ok(range) = workbook.worksheet_range(sheet) else { return Ok(occupied); };
        let Some((start_row, start_col)) = range.start() else { return Ok(occupied); };
        let first_row = first_data_row.saturating_sub(start_row as usize);
        let first_col = first_tail_column.saturating_sub(start_col as usize);
        if first_col >= range.width() { return Ok(occupied); }
        for (index, row) in range.rows().skip(first_row).enumerate() {
            if index % 1024 == 0 { check_cancel(cancel)?; }
            for (col, value) in row.iter().enumerate().skip(first_col) {
                if !matches!(value, Data::Empty) && !matches!(value, Data::String(v) if v.is_empty()) {
                    occupied.insert(start_col as usize + col);
                }
            }
        }
    }
    Ok(occupied)
}

/// 按映射计划把一行源数据重排进「模板列 + 独立列」布局；独立列落位只认
/// 槽位映射（见 [`MatchedLayout`]），与模板列同下标无关。
fn reorder_matched_row(
    buffer: &mut Vec<Cell>,
    row: &[Cell],
    assignment: &crate::excel_header_match::FileAssignment,
    assignment_index: usize,
    layout: &MatchedLayout,
) -> Result<(), AppError> {
    if assignment.headers.is_empty() && row.iter().any(|v| !v.is_empty()) {
        return Err(error("HEADER_PLAN_STALE", "预览中未识别到表头的工作表实际含有数据，请重新指定表头或选择原样保留后导出。", None));
    }
    if row.iter().enumerate().skip(layout.confirmed_widths[assignment_index])
        .any(|(col, value)| !value.is_empty() && assignment.headers.get(col).is_none_or(String::is_empty))
    {
        return Err(error("HEADER_PLAN_STALE", "合并时读到了尚未纳入计划的正文列，请重新检查文件列数后导出。", None));
    }
    let width = layout.template_headers.len() + layout.independent.len();
    buffer.clear();
    buffer.resize(width, Cell::Empty);
    for column in &assignment.columns {
        if column.discard {
            continue;
        }
        let value = row.get(column.source).cloned().unwrap_or(Cell::Empty);
        if value.is_empty() {
            continue;
        }
        match column.target {
            Some(target) => buffer[target] = value,
            None => {
                if let Some(&slot) = layout
                    .independent_slots
                    .get(&(assignment_index, column.source))
                {
                    buffer[layout.template_headers.len() + slot] = value;
                }
            }
        }
    }
    Ok(())
}

/// 匹配模式的表头行：来源文件、来源Sheet、模板列、独立列，加粗。
fn write_matched_header(
    worksheet: &mut Worksheet,
    row: usize,
    layout: &MatchedLayout,
) -> Result<(), AppError> {
    let format = Format::new().set_bold();
    worksheet
        .write_string_with_format(row as u32, 0, "来源文件", &format)
        .map_err(xlsx_error)?;
    worksheet
        .write_string_with_format(row as u32, 1, "来源Sheet", &format)
        .map_err(xlsx_error)?;
    let mut col = 2usize;
    for header in layout
        .template_headers
        .iter()
        .chain(layout.independent.iter())
    {
        if col >= EXCEL_MAX_COLS {
            return Err(error(
                "EXCEL_COLUMN_LIMIT",
                "合并结果超过 Excel 最大列数。",
                None,
            ));
        }
        worksheet
            .write_string_with_format(row as u32, col as u16, header, &format)
            .map_err(xlsx_error)?;
        col += 1;
    }
    Ok(())
}

/// 匹配模式的数据行：来源列 + Sheet 列 + 已重排的值；分表时新表重写表头。
#[allow(clippy::too_many_arguments)]
fn write_matched_vertical_row(
    workbook: &mut Workbook,
    worksheet: &mut Worksheet,
    sheet_no: &mut usize,
    out_row: &mut usize,
    source: &SheetRows,
    values: &[Cell],
    layout: &MatchedLayout,
    params: &MergeParams,
    cancel: &AtomicBool,
) -> Result<(), AppError> {
    if *out_row % 1000 == 0 {
        check_cancel(cancel)?;
    }
    if *out_row >= EXCEL_MAX_ROWS {
        let old = std::mem::replace(worksheet, new_constant_sheet(workbook, *sheet_no + 1)?);
        workbook.push_worksheet(old);
        *sheet_no += 1;
        *out_row = 0;
        write_matched_header(worksheet, 0, layout)?;
        *out_row = 1;
    }
    let hyperlink = params.add_hyperlinks && *out_row < EXCEL_MAX_HYPERLINKS;
    write_source_cell(worksheet, *out_row, 0, source, hyperlink)?;
    worksheet
        .write_string(*out_row as u32, 1, &source.sheet_name)
        .map_err(xlsx_error)?;
    let mut col = 2usize;
    let end = values
        .iter()
        .rposition(|value| !value.is_empty())
        .map(|v| v + 1)
        .unwrap_or(0);
    for value in values.iter().take(end) {
        if col >= EXCEL_MAX_COLS {
            return Err(error(
                "EXCEL_COLUMN_LIMIT",
                "合并结果超过 Excel 最大列数。",
                None,
            ));
        }
        write_cell(worksheet, *out_row, col, value)?;
        col += 1;
    }
    *out_row += 1;
    Ok(())
}

/// 匹配日志 Sheet：每个文件每一列的去向（并入哪列/保留独立/丢弃）与依据
/// （机器理由/人工调整），外加表头识别行数，底稿可复核。
fn write_match_log_sheet(workbook: &mut Workbook, layout: &MatchedLayout) -> Result<(), AppError> {
    let sheet = workbook.add_worksheet();
    sheet.set_name("匹配日志").map_err(xlsx_error)?;
    let format = Format::new().set_bold();
    let headers = [
        "文件",
        "Sheet",
        "原表头",
        "处理方式",
        "匹配依据",
        "表头识别",
    ];
    for (col, header) in headers.iter().enumerate() {
        sheet
            .write_string_with_format(0, col as u16, *header, &format)
            .map_err(xlsx_error)?;
    }
    let mut row = 1usize;
    for assignment in &layout.ordered {
        for (position, column) in assignment.columns.iter().enumerate() {
            let header = assignment
                .headers
                .get(column.source)
                .cloned()
                .unwrap_or_else(|| format!("列{}", column.source + 1));
            let action = match column.target {
                Some(target) => format!("并入「{}」", layout.template_headers[target]),
                None if column.discard => "不合并（丢弃）".to_string(),
                None => "保留为独立列".to_string(),
            };
            let basis = if column.manual {
                "人工调整".to_string()
            } else if column.reason.is_empty() {
                "—".to_string()
            } else {
                column.reason.clone()
            };
            let detection = if position == 0 {
                format!(
                    "第 {} 行 · {} 层",
                    assignment.header_row + 1,
                    assignment.header_rows_count
                )
            } else {
                String::new()
            };
            sheet
                .write_string(row as u32, 0, file_name(Path::new(&assignment.path)))
                .map_err(xlsx_error)?;
            sheet
                .write_string(row as u32, 1, &assignment.sheet)
                .map_err(xlsx_error)?;
            sheet
                .write_string(row as u32, 2, &header)
                .map_err(xlsx_error)?;
            sheet
                .write_string(row as u32, 3, &action)
                .map_err(xlsx_error)?;
            sheet
                .write_string(row as u32, 4, &basis)
                .map_err(xlsx_error)?;
            sheet
                .write_string(row as u32, 5, &detection)
                .map_err(xlsx_error)?;
            row += 1;
        }
    }
    Ok(())
}

fn write_vertical_row<'a, I: Iterator<Item = &'a Cell>>(
    workbook: &mut Workbook,
    worksheet: &mut Worksheet,
    sheet_no: &mut usize,
    out_row: &mut usize,
    source: &SheetRows,
    row: I,
    params: &MergeParams,
    cancel: &AtomicBool,
) -> Result<(), AppError> {
    if *out_row % 1000 == 0 {
        check_cancel(cancel)?;
    }
    if *out_row >= EXCEL_MAX_ROWS {
        let old = std::mem::replace(worksheet, new_constant_sheet(workbook, *sheet_no + 1)?);
        workbook.push_worksheet(old);
        *sheet_no += 1;
        *out_row = 0;
    }
    // One source cell per row, so the row index is also the number of
    // hyperlinks already written to this worksheet.
    let hyperlink = params.add_hyperlinks && *out_row < EXCEL_MAX_HYPERLINKS;
    write_source_cell(worksheet, *out_row, 0, source, hyperlink)?;
    let mut col = 1usize;
    if source.include_sheet_column {
        worksheet
            .write_string(*out_row as u32, col as u16, &source.sheet_name)
            .map_err(xlsx_error)?;
        col += 1;
    }
    let values = row.collect::<Vec<_>>();
    let end = values
        .iter()
        .rposition(|value| !value.is_empty())
        .map(|v| v + 1)
        .unwrap_or(0);
    for value in values.into_iter().take(end) {
        if col >= EXCEL_MAX_COLS {
            return Err(error(
                "EXCEL_COLUMN_LIMIT",
                "合并结果超过 Excel 最大列数。",
                None,
            ));
        }
        write_cell(worksheet, *out_row, col, value)?;
        col += 1;
    }
    *out_row += 1;
    Ok(())
}

fn write_vertical_csv_stream(
    inputs: &[PathBuf],
    output: &Path,
    params: &MergeParams,
    progress: Progress<'_>,
    cancel: &AtomicBool,
) -> Result<Vec<String>, AppError> {
    let mut file = fs::File::create(output).map_err(io_error)?;
    file.write_all(&[0xEF, 0xBB, 0xBF]).map_err(io_error)?;
    let mut writer = csv::WriterBuilder::new().flexible(true).from_writer(file);
    let mut count = 0usize;
    let mut warnings = Vec::new();
    let matched = prepare_matched_layout(inputs, params, progress, cancel, &mut warnings)?;
    if let Some(layout) = &matched {
        let mut header = vec!["来源文件".to_string(), "来源Sheet".to_string()];
        header.extend(layout.template_headers.iter().cloned());
        header.extend(layout.independent.iter().cloned());
        writer.write_record(header).map_err(csv_error)?;
    }
    for (index, path) in inputs.iter().enumerate() {
        check_cancel(cancel)?;
        progress(
            "write",
            index,
            inputs.len(),
            &format!("正在合并：{}", file_name(path)),
        );
        let mut write_row = |source: &SheetRows, row: &[Cell]| -> Result<(), AppError> {
            if row.iter().all(Cell::is_empty) {
                return Ok(());
            }
            if count % 1000 == 0 {
                check_cancel(cancel)?;
                progress(
                    "write",
                    index,
                    inputs.len(),
                    &format!("正在合并：{}，已写出 {} 行", file_name(path), count),
                );
            }
            if let Some(layout) = &matched {
                let position = layout
                    .assignment_position(&source.file_path, &source.sheet_name)
                    .ok_or_else(|| {
                        error(
                            "HEADER_PLAN_MISSING",
                            &format!(
                                "「{} / {}」不在智能表头匹配计划中，请返回匹配界面重新确认。",
                                source.file_name, source.sheet_name
                            ),
                            Some(source.file_path.display().to_string()),
                        )
                    })?;
                let assignment = &layout.ordered[position];
                let mut buffer = Vec::new();
                reorder_matched_row(&mut buffer, row, assignment, position, layout)?;
                let mut record = vec![source.file_name.clone(), source.sheet_name.clone()];
                record.extend(buffer.iter().map(Cell::display));
                writer.write_record(record).map_err(csv_error)?;
                count += 1;
                return Ok(());
            }
            let mut record = vec![source.file_name.clone()];
            if source.include_sheet_column {
                record.push(source.sheet_name.clone());
            }
            record.extend(row.iter().map(Cell::display));
            writer.write_record(record).map_err(csv_error)?;
            count += 1;
            Ok(())
        };
        if is_text(path) {
            let source = text_source(path, params);
            let assignment = matched
                .as_ref()
                .and_then(|layout| layout.assignment(path, "CSV"));
            let skip = matched.as_ref().and_then(|layout| {
                layout
                    .assignment(path, "CSV")
                    .map(|assignment| assignment.header_row + assignment.header_rows_count)
            });
            let skip = require_assignment(&matched, path, "CSV", skip)?;
            let mut seen = 0usize;
            let mut snapshot = HeaderSnapshot::new(assignment, path, "CSV");
            // A late text decoding error must abort, never publish a partially read file.
            let report = for_each_text_row_reported(path, cancel, |row| {
                if seen < skip {
                    seen += 1;
                    snapshot.push(&row)?;
                    return Ok(());
                }
                seen += 1;
                write_row(&source, &row)
            })?;
            if report.replaced_chars > 0 {
                warnings.push(replaced_chars_warning(path, report.replaced_chars));
            }
        } else {
            match load_selected_sheets(std::slice::from_ref(path), params, progress, cancel) {
                Ok((sheets, issues)) => {
                    warnings.extend(issues);
                    for source in &sheets {
                        let assignment = matched.as_ref().and_then(|layout| {
                            layout
                                .assignment_position(&source.file_path, &source.sheet_name)
                                .map(|position| (&layout.ordered[position], layout.confirmed_widths[position]))
                        });
                        let skip = require_assignment(
                            &matched,
                            &source.file_path,
                            &source.sheet_name,
                            assignment.map(|(assignment, _)| assignment.header_row + assignment.header_rows_count),
                        )?;
                        if let Some((assignment, confirmed_width)) = assignment {
                            let current: Vec<Vec<String>> = source
                                .rows
                                .iter()
                                .skip(assignment.header_row)
                                .take(assignment.header_rows_count)
                                .map(|row| row.iter().map(Cell::display).collect())
                                .collect();
                            verify_current_headers(
                                &current,
                                &source.file_path,
                                &source.sheet_name,
                                assignment,
                                confirmed_width,
                            )?;
                        }
                        for row in source.rows.iter().skip(skip) {
                            write_row(source, row)?;
                        }
                    }
                }
                Err(err) if err.code == "MERGER_NO_DATA" => {
                    warnings.push(format!("{}：{}", file_name(path), err.user_message))
                }
                Err(err) => return Err(err),
            }
        }
    }
    if count == 0 {
        return Err(no_data_error(&warnings));
    }
    writer.flush().map_err(io_error)?;
    Ok(warnings)
}

fn horizontal_blocks(sheets: &[SheetRows]) -> Vec<(SheetRows, Vec<String>, Vec<Vec<Cell>>)> {
    sheets
        .iter()
        .cloned()
        .map(|sheet| {
            let (headers, rows) = normalize_horizontal(&sheet.rows);
            (sheet, headers, rows)
        })
        .collect()
}

fn write_horizontal_xlsx(
    sheets: &[SheetRows],
    output: &Path,
    params: &MergeParams,
    progress: Progress<'_>,
    cancel: &AtomicBool,
) -> Result<(), AppError> {
    let blocks = horizontal_blocks(sheets);
    let width: usize = blocks.iter().map(|(_, headers, _)| headers.len()).sum();
    if width > EXCEL_MAX_COLS {
        return Err(error(
            "EXCEL_COLUMN_LIMIT",
            "横向合并超过 Excel 最大 16,384 列。",
            None,
        ));
    }
    let height = blocks
        .iter()
        .map(|(_, _, rows)| rows.len())
        .max()
        .unwrap_or(0);
    let mut workbook = Workbook::new();
    let worksheet = workbook.add_worksheet();
    worksheet.set_name("合并结果").map_err(xlsx_error)?;
    let header_format = Format::new()
        .set_bold()
        .set_border(FormatBorder::Thin)
        .set_align(FormatAlign::Center)
        .set_background_color("#D7E4BC");
    let link_format = header_format
        .clone()
        .set_font_color("#0563C1")
        .set_underline(FormatUnderline::Single);
    let mut start_col = 0usize;
    for (block, headers, rows) in &blocks {
        progress(
            "write",
            start_col,
            width,
            &format!("正在横向写入：{} / {}", block.file_name, block.sheet_name),
        );
        for (offset, header) in headers.iter().enumerate() {
            write_horizontal_source_cell(
                worksheet,
                start_col + offset,
                block,
                params,
                &header_format,
                &link_format,
            )?;
            worksheet
                .write_string_with_format(1, (start_col + offset) as u16, header, &header_format)
                .map_err(xlsx_error)?;
        }
        for (row_index, row) in rows.iter().enumerate() {
            if row_index % 1000 == 0 {
                check_cancel(cancel)?;
            }
            for (offset, value) in row.iter().enumerate() {
                write_cell(worksheet, row_index + 2, start_col + offset, value)?;
            }
        }
        start_col += headers.len();
    }
    if height + 2 > EXCEL_MAX_ROWS {
        return Err(error(
            "EXCEL_ROW_LIMIT",
            "横向合并超过 Excel 最大行数。",
            None,
        ));
    }
    workbook.save(output).map_err(xlsx_error)
}

fn write_horizontal_csv(
    sheets: &[SheetRows],
    output: &Path,
    progress: Progress<'_>,
    cancel: &AtomicBool,
) -> Result<(), AppError> {
    let blocks = horizontal_blocks(sheets);
    let mut file = fs::File::create(output).map_err(io_error)?;
    file.write_all(&[0xEF, 0xBB, 0xBF]).map_err(io_error)?;
    let mut writer = csv::WriterBuilder::new().from_writer(file);
    let mut source_row = Vec::new();
    let mut header_row = Vec::new();
    for (block, headers, _) in &blocks {
        let display = if block.include_sheet_column {
            format!("{} ({})", block.file_name, block.sheet_name)
        } else {
            block.file_name.clone()
        };
        source_row.extend(std::iter::repeat_n(display, headers.len()));
        header_row.extend(headers.clone());
    }
    writer.write_record(source_row).map_err(csv_error)?;
    writer.write_record(header_row).map_err(csv_error)?;
    let height = blocks
        .iter()
        .map(|(_, _, rows)| rows.len())
        .max()
        .unwrap_or(0);
    for row_index in 0..height {
        if row_index % 1000 == 0 {
            check_cancel(cancel)?;
        }
        progress("write", row_index, height, "正在横向写出 CSV…");
        let mut record = Vec::new();
        for (_, headers, rows) in &blocks {
            for col in 0..headers.len() {
                record.push(
                    rows.get(row_index)
                        .and_then(|row| row.get(col))
                        .map(Cell::display)
                        .unwrap_or_default(),
                );
            }
        }
        writer.write_record(record).map_err(csv_error)?;
    }
    writer.flush().map_err(io_error)
}

#[cfg(windows)]
fn merge_workbook_exact(
    inputs: &[PathBuf],
    output: &Path,
    params: &MergeParams,
    progress: Progress<'_>,
    cancel: &AtomicBool,
) -> Result<(), AppError> {
    let mut used = HashSet::new();
    used.insert("reference".to_string());
    let mut plans = Vec::new();
    let mut prepared_inputs = Vec::new();
    for path in inputs {
        check_cancel(cancel)?;
        let prepared = crate::spreadsheet_input::prepare_xlsx(path)?;
        let source_path = prepared.path().to_path_buf();
        let names = if is_text(&source_path) {
            vec![String::new()]
        } else {
            let workbook = open_workbook_auto(&source_path).map_err(|e| {
                error(
                    "WORKBOOK_READ_FAILED",
                    "无法读取工作簿。",
                    Some(format!("{}: {e}", path.display())),
                )
            })?;
            target_sheet_names(&workbook.sheet_names(), params)
        };
        for sheet_name in &names {
            let preferred = if names.len() > 1 || params.sheet_action != "default" {
                format!(
                    "{}_{}",
                    stem(path),
                    if sheet_name.is_empty() {
                        "Sheet1"
                    } else {
                        sheet_name
                    }
                )
            } else {
                stem(path)
            };
            plans.push(crate::excel_com::CopySheet {
                source_path: source_path.clone(),
                source_sheet: sheet_name.clone(),
                output_sheet: unique_sheet_name(&preferred, &mut used),
                source_file: file_name(path),
            });
        }
        prepared_inputs.push(prepared);
    }
    crate::excel_com::copy_sheets_exact(&plans, output, params.add_hyperlinks, progress, &|| {
        check_cancel(cancel)
    })?;
    crate::xlsx_numbers::normalize_copied_workbook(output, &|| check_cancel(cancel))
}

#[cfg(not(windows))]
fn merge_workbook_exact(
    _inputs: &[PathBuf],
    _output: &Path,
    _params: &MergeParams,
    _progress: Progress<'_>,
    _cancel: &AtomicBool,
) -> Result<(), AppError> {
    Err(error(
        "EXCEL_COM_UNAVAILABLE",
        "多 Sheet 原样复制仅支持 Windows 与 Microsoft Excel。",
        None,
    ))
}

fn normalize_horizontal(rows: &[Vec<Cell>]) -> (Vec<String>, Vec<Vec<Cell>>) {
    let mut first_row = None;
    let mut first_col = 0usize;
    for (row_index, row) in rows.iter().take(20).enumerate() {
        if let Some(col) = row.iter().position(|cell| !cell.is_empty()) {
            first_row = Some(row_index);
            first_col = col;
            break;
        }
    }
    let Some(row_index) = first_row else {
        return (Vec::new(), Vec::new());
    };
    let candidate = rows[row_index][first_col..].to_vec();
    let has_number = candidate
        .iter()
        .filter(|v| !v.is_empty())
        .any(Cell::is_number_like);
    let headers: Vec<String> = if has_number {
        (0..candidate.len())
            .map(|index| format!("column_{}", index + 1))
            .collect()
    } else {
        candidate.iter().map(Cell::display).collect()
    };
    let start = if has_number { row_index } else { row_index + 1 };
    let data = rows[start..]
        .iter()
        .filter_map(|row| {
            let mut values = row.get(first_col..).unwrap_or(&[]).to_vec();
            if values.iter().all(Cell::is_empty) {
                return None;
            }
            values.resize(headers.len(), Cell::Empty);
            values.truncate(headers.len());
            Some(values)
        })
        .collect();
    (headers, data)
}

#[cfg(test)]
fn read_text_rows(path: &Path) -> Result<Vec<Vec<Cell>>, AppError> {
    let mut rows = Vec::new();
    for_each_text_row(path, &AtomicBool::new(false), |row| {
        rows.push(row);
        Ok(())
    })?;
    Ok(rows)
}

fn for_each_text_row(
    path: &Path,
    cancel: &AtomicBool,
    mut visit: impl FnMut(Vec<Cell>) -> Result<(), AppError>,
) -> Result<(), AppError> {
    crate::spreadsheet_input::for_each_text_row(path, cancel, |row| {
        visit(row.into_iter().map(Cell::String).collect())
    })
}

/// 逐行读取文本表格，带回替换留痕：源文件里解不出的字符已按 U+FFFD
/// 占位读入，调用方要把它转成结果里用户可见的警告。
fn for_each_text_row_reported(
    path: &Path,
    cancel: &AtomicBool,
    mut visit: impl FnMut(Vec<Cell>) -> Result<(), AppError>,
) -> Result<crate::spreadsheet_input::TextReadReport, AppError> {
    crate::spreadsheet_input::for_each_text_row_reported(path, cancel, |row| {
        visit(row.into_iter().map(Cell::String).collect())
    })
}

/// 源文本存在编码瑕疵时的统一警告话术（审计留痕：替换了多少处要写明）。
fn replaced_chars_warning(path: &Path, replaced_chars: u64) -> String {
    format!(
        "{}：源文件有 {} 处字符无法按检测编码解读，已用「�」占位继续处理，建议向数据提供方索取 UTF-8 版本复核该等字段。",
        file_name(path),
        replaced_chars
    )
}

fn text_source(path: &Path, params: &MergeParams) -> SheetRows {
    SheetRows {
        file_path: path.to_path_buf(),
        file_name: file_name(path),
        sheet_name: "CSV".into(),
        include_sheet_column: params.sheet_action != "default",
        rows: Vec::new(),
    }
}

fn new_constant_sheet(workbook: &mut Workbook, number: usize) -> Result<Worksheet, AppError> {
    let mut worksheet = workbook.new_worksheet_with_constant_memory();
    worksheet
        .set_name(if number == 1 {
            "Merged".into()
        } else {
            format!("Merged_{number}")
        })
        .map_err(xlsx_error)?;
    Ok(worksheet)
}

fn write_source_cell(
    worksheet: &mut Worksheet,
    row: usize,
    col: usize,
    source: &SheetRows,
    hyperlink: bool,
) -> Result<(), AppError> {
    if hyperlink {
        let link = format!("file:///{}", source.file_path.to_string_lossy());
        worksheet
            .write(
                row as u32,
                col as u16,
                Url::new(link).set_text(&source.file_name),
            )
            .map_err(xlsx_error)?;
    } else {
        worksheet
            .write_string(row as u32, col as u16, &source.file_name)
            .map_err(xlsx_error)?;
    }
    Ok(())
}

fn write_horizontal_source_cell(
    worksheet: &mut Worksheet,
    col: usize,
    source: &SheetRows,
    params: &MergeParams,
    header_format: &Format,
    link_format: &Format,
) -> Result<(), AppError> {
    let display = if params.sheet_action != "default" {
        format!("{} ({})", source.file_name, source.sheet_name)
    } else {
        source.file_name.clone()
    };
    if params.add_hyperlinks {
        let link = format!("file:///{}", source.file_path.to_string_lossy());
        worksheet
            .write_url_with_format(
                0,
                col as u16,
                Url::new(link).set_text(&display),
                link_format,
            )
            .map_err(xlsx_error)?;
    } else {
        worksheet
            .write_string_with_format(0, col as u16, &display, header_format)
            .map_err(xlsx_error)?;
    }
    Ok(())
}

fn write_cell(
    worksheet: &mut Worksheet,
    row: usize,
    col: usize,
    value: &Cell,
) -> Result<(), AppError> {
    match value {
        Cell::Empty => {}
        Cell::String(value) => {
            worksheet
                .write_string(row as u32, col as u16, value)
                .map_err(xlsx_error)?;
        }
        Cell::Float(value) => {
            worksheet.set_column_width(col as u16, 24).map_err(xlsx_error)?;
            worksheet
                .write_number_with_format(row as u32, col as u16, *value,
                    crate::xlsx_numbers::number_format())
                .map_err(xlsx_error)?;
        }
        Cell::Int(value) => {
            worksheet.set_column_width(col as u16, 24).map_err(xlsx_error)?;
            worksheet
                .write_number_with_format(row as u32, col as u16, *value as f64,
                    crate::xlsx_numbers::integer_format())
                .map_err(xlsx_error)?;
        }
        Cell::Bool(value) => {
            worksheet
                .write_boolean(row as u32, col as u16, *value)
                .map_err(xlsx_error)?;
        }
        Cell::DateTime(value) => {
            let number_format = if value.time() == NaiveTime::MIN {
                "yyyy-mm-dd"
            } else {
                "yyyy-mm-dd hh:mm:ss"
            };
            let format = Format::new().set_num_format(number_format);
            worksheet
                .write_with_format(row as u32, col as u16, value, &format)
                .map_err(xlsx_error)?;
        }
    }
    Ok(())
}

fn validate_params(params: &MergeParams) -> Result<(), AppError> {
    if params.input_paths.is_empty() {
        return Err(error("INVALID_ARGUMENT", "请至少添加一个输入文件。", None));
    }
    if !matches!(params.output_mode.as_str(), "one_sheet" | "one_workbook") {
        return Err(error("MERGER_MODE_INVALID", "输出模式不正确。", None));
    }
    if !matches!(params.direction.as_str(), "vertical" | "horizontal") {
        return Err(error("MERGER_DIRECTION_INVALID", "拼接方向不正确。", None));
    }
    if !matches!(
        params.sheet_action.as_str(),
        "default" | "match_selected" | "merge_all"
    ) {
        return Err(error(
            "MERGER_SHEET_ACTION_INVALID",
            "Sheet 范围不正确。",
            None,
        ));
    }
    if params.sheet_action == "match_selected" && params.target_sheets.is_empty() {
        return Err(error(
            "MERGER_SHEETS_REQUIRED",
            "请至少选择一个 Sheet。",
            None,
        ));
    }
    if params.output_mode == "one_workbook" && params.output_format.eq_ignore_ascii_case("csv") {
        return Err(error(
            "MERGER_WORKBOOK_REQUIRES_XLSX",
            "多 Sheet 工作簿必须输出 XLSX。",
            None,
        ));
    }
    if let Some(plan) = params.header_matching.as_ref() {
        if params.output_mode != "one_sheet" || params.direction != "vertical" {
            return Err(error(
                "HEADER_MATCH_MODE_INVALID",
                "智能表头匹配仅支持纵向合并成一张大表。",
                None,
            ));
        }
        crate::excel_header_match::validate_plan(plan)?;
    }
    Ok(())
}

/// 导入对照表：接受「源列名、目标列名」两列布局的 Excel（随合并结果
/// 导出的随行对照表即此格式），并入本机对照表（去重）。表头行可写
/// 「源列名/目标列名」也可省略——省略时按首行起的前两列非空取值。
fn import_aliases(path: &Path) -> Result<Value, AppError> {
    if !path.is_file() {
        return Err(error(
            "PATH_NOT_FOUND",
            "找不到所选对照表文件。",
            Some(path.display().to_string()),
        ));
    }
    let mut workbook = open_workbook_auto(path).map_err(|err| {
        error(
            "WORKBOOK_READ_FAILED",
            &format!("无法读取对照表：{err}"),
            Some(path.display().to_string()),
        )
    })?;
    let Some(sheet) = workbook.sheet_names().first().cloned() else {
        return Err(error(
            "WORKBOOK_READ_FAILED",
            "对照表文件里没有工作表。",
            Some(path.display().to_string()),
        ));
    };
    let range = workbook.worksheet_range(&sheet).map_err(|err| {
        error(
            "SHEET_READ_FAILED",
            &format!("无法读取对照表工作表：{err}"),
            Some(format!("{} / {sheet}", path.display())),
        )
    })?;
    let rows: Vec<Vec<String>> = range
        .rows()
        .map(|row| {
            row.iter()
                .map(|cell| cell.to_string().trim().to_string())
                .collect()
        })
        .collect();
    let pairs = parse_alias_pairs(&rows);
    if !pairs.is_empty() {
        crate::excel_header_match::save_aliases(&pairs);
    }
    let aliases = crate::excel_header_match::load_aliases();
    Ok(json!({
        "imported": pairs.len(),
        "total": aliases.len(),
        "aliases": aliases
            .iter()
            .map(|(source, target)| json!({"source": source, "target": target}))
            .collect::<Vec<_>>(),
    }))
}

/// 从「源列名、目标列名」两列布局提取配对（纯逻辑，便于单测）：
/// 首行若恰含「源列名/目标列名」表头则跳过；之后每行取这两列，双双
/// 非空才成一对，空行跳过。
fn parse_alias_pairs(rows: &[Vec<String>]) -> Vec<(String, String)> {
    let Some(first) = rows.first() else {
        return Vec::new();
    };
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    if width < 2 {
        return Vec::new();
    }
    let source_col = first
        .iter()
        .position(|cell| cell.trim() == "源列名")
        .unwrap_or(0);
    let target_col = first
        .iter()
        .position(|cell| cell.trim() == "目标列名")
        .unwrap_or(if source_col == 0 { 1 } else { 0 });
    let has_header = source_col != target_col
        && first
            .get(source_col)
            .map(|value| value.trim())
            .unwrap_or("")
            == "源列名";
    rows.iter()
        .skip(if has_header { 1 } else { 0 })
        .filter_map(|row| {
            let source = row.get(source_col)?.trim().to_string();
            let target = row.get(target_col)?.trim().to_string();
            if source.is_empty() || target.is_empty() {
                None
            } else {
                Some((source, target))
            }
        })
        .collect()
}

/// 随行对照表：每次成功导出合并结果时，在输出同目录写一份
/// 「对照表_年月日_时分秒.xlsx」（精确到秒，重名顺延 _2），两列布局、
/// 人可直接编辑。它是可携带的匹配口径：换电脑/同事导入即可复现。
/// 写失败不拦合并，只进 warnings。
fn write_alias_sidecar(output: &Path) -> Result<Option<PathBuf>, AppError> {
    let aliases = crate::excel_header_match::load_aliases();
    if aliases.is_empty() {
        return Ok(None);
    }
    let Some(directory) = output.parent() else {
        return Ok(None);
    };
    let stamp = Local::now().format("%Y%m%d_%H%M%S");
    let mut path = directory.join(format!("对照表_{stamp}.xlsx"));
    let mut index = 1usize;
    while path.exists() {
        path = directory.join(format!("对照表_{stamp}_{index}.xlsx"));
        index += 1;
    }
    let mut workbook = Workbook::new();
    let mut sheet = new_constant_sheet(&mut workbook, 1)?;
    sheet.write_string(0, 0, "源列名").map_err(xlsx_error)?;
    sheet.write_string(0, 1, "目标列名").map_err(xlsx_error)?;
    for (index, (source, target)) in aliases.iter().enumerate() {
        let row = (index + 1) as u32;
        sheet.write_string(row, 0, source).map_err(xlsx_error)?;
        sheet.write_string(row, 1, target).map_err(xlsx_error)?;
    }
    workbook.save(&path).map_err(|err| {
        error(
            "XLSX_WRITE_FAILED",
            "对照表随行文件写入失败。",
            Some(err.to_string()),
        )
    })?;
    Ok(Some(path))
}

fn resolve_output(params: &MergeParams, inputs: &[PathBuf]) -> Result<PathBuf, AppError> {
    if let Some(path) = params
        .output_path
        .as_deref()
        .filter(|v| !v.trim().is_empty())
    {
        return Ok(PathBuf::from(path));
    }
    let directory = params
        .output_directory
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| inputs[0].parent().unwrap_or(Path::new(".")).to_path_buf());
    if !directory.is_dir() {
        return Err(error(
            "PATH_NOT_FOUND",
            "找不到输出目录。",
            Some(directory.display().to_string()),
        ));
    }
    let extension = if params.output_mode == "one_workbook" {
        "xlsx"
    } else if params.output_format.eq_ignore_ascii_case("csv") {
        "csv"
    } else {
        "xlsx"
    };
    let stamp = Local::now().format("%Y%m%d_%H%M%S");
    let mut output = directory.join(format!("Excel合并结果_{stamp}.{extension}"));
    let mut index = 1;
    while output.exists() {
        output = directory.join(format!("Excel合并结果_{stamp}_{index}.{extension}"));
        index += 1;
    }
    Ok(output)
}

fn partial_output_path(output: &Path) -> PathBuf {
    let extension = output
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("xlsx");
    let stem = output.file_stem().unwrap_or_default().to_string_lossy();
    output.with_file_name(format!(
        ".{stem}.{}.partial.{extension}",
        uuid::Uuid::new_v4().simple()
    ))
}

fn target_sheet_names(all: &[String], params: &MergeParams) -> Vec<String> {
    match params.sheet_action.as_str() {
        "merge_all" => all.to_vec(),
        "match_selected" => all
            .iter()
            .filter(|name| params.target_sheets.contains(name))
            .cloned()
            .collect(),
        _ => all.first().cloned().into_iter().collect(),
    }
}

fn unique_sheet_name(preferred: &str, used: &mut HashSet<String>) -> String {
    let cleaned: String = preferred
        .chars()
        .map(|c| if "[]:*?/\\".contains(c) { '_' } else { c })
        .collect();
    let base: String = cleaned.chars().take(31).collect();
    for index in 0..10_000 {
        let suffix = if index == 0 {
            String::new()
        } else {
            format!("_{index}")
        };
        let keep = 31usize.saturating_sub(suffix.chars().count());
        let candidate = format!("{}{}", base.chars().take(keep).collect::<String>(), suffix);
        if used.insert(candidate.to_lowercase()) {
            return candidate;
        }
    }
    "Sheet".into()
}

fn parse_input_paths(params: &Value) -> Result<Vec<PathBuf>, AppError> {
    let values = params
        .get("inputPaths")
        .and_then(Value::as_array)
        .ok_or_else(|| error("INVALID_ARGUMENT", "请至少添加一个输入文件。", None))?;
    Ok(values
        .iter()
        .filter_map(Value::as_str)
        .map(PathBuf::from)
        .collect())
}

fn normalize_files(values: &[PathBuf]) -> Result<Vec<PathBuf>, AppError> {
    let files = expand_paths(values);
    if files.is_empty() {
        return Err(error("INVALID_ARGUMENT", "没有找到支持的输入文件。", None));
    }
    Ok(files)
}

fn strings(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}
fn supported(path: &Path) -> bool {
    // Office owner files keep the workbook extension but contain lock metadata.
    if path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("~$")) {
        return false;
    }
    path.extension()
        .and_then(|v| v.to_str())
        .is_some_and(|v| SUPPORTED.contains(&v.to_ascii_lowercase().as_str()))
}
fn no_data_error(warnings: &[String]) -> AppError {
    let detail = warnings
        .iter()
        .take(8)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let message = if detail.is_empty() {
        "没有读取到有效数据，请检查源文件是否为空。".into()
    } else {
        format!("没有读取到有效数据。\n{detail}")
    };
    error("MERGER_NO_DATA", &message, None)
}
fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
fn stem(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
fn required_string(params: &Value, key: &str) -> Result<String, AppError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| error("INVALID_ARGUMENT", "缺少必填路径。", Some(key.into())))
}
fn check_cancel(cancel: &AtomicBool) -> Result<(), AppError> {
    if cancel.load(Ordering::Relaxed) {
        Err(cancelled())
    } else {
        Ok(())
    }
}
fn cancelled() -> AppError {
    error("JOB_CANCELLED", "任务已取消。", None)
}
fn error(code: &str, message: &str, detail: Option<String>) -> AppError {
    AppError::new(code, message, true, detail)
}
fn io_error(error_value: std::io::Error) -> AppError {
    error("IO_ERROR", "文件读写失败。", Some(error_value.to_string()))
}
fn csv_error(error_value: csv::Error) -> AppError {
    error(
        "CSV_ERROR",
        "CSV 文件处理失败。",
        Some(error_value.to_string()),
    )
}
fn xlsx_error(error_value: rust_xlsxwriter::XlsxError) -> AppError {
    error(
        "XLSX_WRITE_FAILED",
        "Excel 文件写出失败。",
        Some(error_value.to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::Reader;
    use std::io::Read;

    #[test]
    fn thousands_export_preserves_values_text_dates_and_booleans() {
        let mut book = Workbook::new();
        let sheet = book.add_worksheet();
        for (column, value) in [
            Cell::Float(1234567.891234), Cell::Int(-1234567),
            Cell::String("001234567890123456".into()), Cell::Bool(true),
            Cell::DateTime(chrono::NaiveDate::from_ymd_opt(2026, 11, 5).unwrap().and_hms_opt(0, 0, 0).unwrap()),
        ].iter().enumerate() {
            write_cell(sheet, 0, column, value).unwrap();
        }
        let bytes = book.save_to_buffer().unwrap();
        crate::xlsx_numbers::assert_cell_format(&bytes, 1, "A1", crate::xlsx_numbers::NUMBER_FORMAT);
        crate::xlsx_numbers::assert_cell_format(&bytes, 1, "B1", "#,##0");
        crate::xlsx_numbers::assert_cell_format(&bytes, 1, "E1", "yyyy-mm-dd");
        let mut read = calamine::Xlsx::new(std::io::Cursor::new(bytes)).unwrap();
        let range = read.worksheet_range("Sheet1").unwrap();
        assert_eq!(range[(0, 0)], Data::Float(1234567.891234));
        assert_eq!(range[(0, 2)], Data::String("001234567890123456".into()));
        assert_eq!(range[(0, 3)], Data::Bool(true));
    }
    include!("excel_merger_header_tests.rs");
    include!("excel_merger_dispatch_tests.rs");

    fn test_merge(params: Value, cancel: Arc<AtomicBool>) -> Result<Value, AppError> {
        let pause = PauseCheckpoint::unpaused(cancel.clone());
        merge(params, &|_, _, _, _| {}, cancel, &pause)
    }

    #[test]
    fn owner_files_are_excluded_from_expansion_inspection_and_merge() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("子目录");
        fs::create_dir(&nested).unwrap();
        let normal = root.path().join("正常.xlsx");
        let tilde = nested.join("~预算.xlsx");
        let dollar = nested.join("预算$明细.xlsx");
        for path in [&normal, &tilde, &dollar] {
            sample_book(path, "明细", &[&["编号", "金额"], &["001", "100"]]);
        }
        let locks = [root.path().join("~$正常.xlsx"), nested.join("~$预算.XLSX"),
            nested.join("~$旧表.xls"), nested.join("~$宏表.xlsm")];
        for path in &locks { fs::write(path, b"owner lock metadata").unwrap(); }
        let explicit = vec![locks[0].clone(), normal.clone(), tilde.clone(), dollar.clone(), locks[1].clone()];
        let expanded = call("excel_merger.expand_paths", json!({"paths":explicit})).unwrap();
        assert_eq!(expanded["inputPaths"], json!([normal, tilde, dollar]));
        for method in ["excel_merger.scan_folder", "excel_merger.expand_paths"] {
            let params = if method.ends_with("scan_folder") { json!({"folder":root.path()}) }
                else { json!({"paths":[root.path(),normal,locks[0]]}) };
            let value = call(method, params).unwrap();
            assert_eq!(value["fileCount"], 3);
            assert!(value["inputPaths"].as_array().unwrap().iter().all(|p|
                !Path::new(p.as_str().unwrap()).file_name().unwrap().to_string_lossy().starts_with("~$")));
        }
        let inspected = call("excel_merger.inspect", json!({"inputPaths":explicit})).unwrap();
        assert_eq!(inspected["files"].as_array().unwrap().len(), 3);
        assert!(inspected["files"].as_array().unwrap().iter().all(|f| f["error"].is_null()));
        // A direct worker/old saved request must not try to parse a lock file.
        let output = root.path().join("合并.csv");
        let mut params = base_params(&explicit, &output);
        params["outputFormat"] = json!("csv");
        test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
        let rows = crate::spreadsheet_input::read_rows(&output).unwrap();
        assert!(rows.iter().any(|row| row.iter().any(|v| v == "001")));
        assert!(!rows.iter().flatten().any(|v| v.contains("~$")));
        let empty = call("excel_merger.expand_paths", json!({"paths":locks})).unwrap();
        assert_eq!(empty["fileCount"], 0);
        assert_eq!(call("excel_merger.inspect", json!({"inputPaths":locks})).unwrap_err().code, "INVALID_ARGUMENT");
        for path in locks { assert_eq!(fs::read(path).unwrap(), b"owner lock metadata"); }
    }

    #[test]
    fn pause_checkpoint_blocks_progress_and_output_until_resumed() {
        let root =
            std::env::temp_dir().join(format!("audit-pause-resume-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let marker = root.join("job.pause");
        fs::write(&marker, b"pause").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let gate = PauseCheckpoint::new(marker.clone(), cancel);
        let progress_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let output = root.join("output.done");
        let count = progress_count.clone();
        let output_in_worker = output.clone();
        let worker = thread::spawn(move || {
            gate.wait().unwrap();
            count.fetch_add(1, Ordering::SeqCst);
            fs::write(output_in_worker, b"complete").unwrap();
        });

        thread::sleep(Duration::from_millis(200));
        assert_eq!(progress_count.load(Ordering::SeqCst), 0);
        assert!(!output.exists());
        fs::remove_file(marker).unwrap();
        worker.join().unwrap();
        assert_eq!(progress_count.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(&output).unwrap(), b"complete");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pause_checkpoint_cancels_promptly_while_paused() {
        let root =
            std::env::temp_dir().join(format!("audit-pause-cancel-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let marker = root.join("job.pause");
        fs::write(&marker, b"pause").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let gate = PauseCheckpoint::new(marker, cancel.clone());
        let started = Instant::now();
        let worker = thread::spawn(move || gate.wait());
        thread::sleep(Duration::from_millis(100));
        cancel.store(true, Ordering::Relaxed);
        let error = worker.join().unwrap().unwrap_err();
        assert_eq!(error.code, "JOB_CANCELLED");
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = fs::remove_dir_all(root);
    }

    fn sample_book(path: &Path, sheet: &str, rows: &[&[&str]]) {
        let mut workbook = Workbook::new();
        let worksheet = workbook.add_worksheet();
        worksheet.set_name(sheet).unwrap();
        for (row, values) in rows.iter().enumerate() {
            for (col, value) in values.iter().enumerate() {
                worksheet
                    .write_string(row as u32, col as u16, *value)
                    .unwrap();
            }
        }
        workbook.save(path).unwrap();
    }

    #[cfg(windows)]
    fn rich_book(path: &Path, sheet: &str, label: &str) {
        let mut workbook = Workbook::new();
        let worksheet = workbook.add_worksheet();
        worksheet.set_name(sheet).unwrap();
        let title = Format::new().set_bold().set_background_color("#FFF2CC");
        worksheet.merge_range(0, 0, 0, 1, label, &title).unwrap();
        worksheet.write_number(1, 0, 1).unwrap();
        worksheet.write_formula(1, 1, "=A2+1").unwrap();
        worksheet.set_column_width(0, 24).unwrap();
        workbook.save(path).unwrap();
    }

    fn base_params(inputs: &[PathBuf], output: &Path) -> Value {
        json!({
            "inputPaths": strings(inputs),
            "outputPath": output.to_string_lossy(),
            "outputFormat": "xlsx",
            "outputMode": "one_sheet",
            "direction": "vertical",
            "sheetAction": "default",
            "targetSheets": [],
            "addHyperlinks": false
        })
    }

    fn assignment_json(
        path: &Path,
        sheet: &str,
        header_row: usize,
        header_rows_count: usize,
        headers: &[&str],
        columns: &[Value],
    ) -> Value {
        json!({
            "path": path.to_string_lossy(),
            "sheet": sheet,
            "headerRow": header_row,
            "headerRowsCount": header_rows_count,
            "headers": headers,
            "columns": columns,
        })
    }

    fn column_json(source: usize, target: Option<usize>, discard: bool) -> Value {
        json!({"source": source, "target": target, "discard": discard, "manual": false, "reason": ""})
    }

    fn read_merged_sheet(output: &Path, sheet: &str) -> Vec<Vec<String>> {
        open_workbook_auto(output)
            .unwrap()
            .worksheet_range(sheet)
            .unwrap()
            .rows()
            .map(|row| {
                row.iter()
                    .map(Cell::from_excel)
                    .map(|cell| cell.display())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn matched_vertical_merge_reorders_columns_and_skips_title_rows() {
        let root = std::env::temp_dir().join(format!("audit-match-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let template = root.join("A.xlsx");
        let other = root.join("B.xlsx");
        sample_book(
            &template,
            "Sheet1",
            &[
                &["日期", "凭证号", "金额"],
                &["2026-01-01", "记-001", "100.00"],
            ],
        );
        // B 的表头乱序且前面有标题行；第 0 行标题必须被跳过而不是混进数据。
        sample_book(
            &other,
            "Sheet1",
            &[
                &["XX公司2026年度明细账"],
                &["凭证号", "金额", "日期"],
                &["记-101", "300.00", "2026-02-01"],
            ],
        );
        let output = root.join("matched.xlsx");
        let mut params = base_params(&[template.clone(), other.clone()], &output);
        params["headerMatching"] = json!({
            "templatePath": template.to_string_lossy(),
            "templateHeaders": ["日期", "凭证号", "金额"],
            "rememberAliases": [],
            "assignments": [
                assignment_json(&template, "Sheet1", 0, 1,
                    &["日期", "凭证号", "金额"],
                    &[column_json(0, Some(0), false), column_json(1, Some(1), false), column_json(2, Some(2), false)]),
                assignment_json(&other, "Sheet1", 1, 1,
                    &["凭证号", "金额", "日期"],
                    &[column_json(0, Some(1), false), column_json(1, Some(2), false), column_json(2, Some(0), false)]),
            ],
        });
        let result = test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(result["headerMatching"], json!(true));
        let rows = read_merged_sheet(&output, "Merged");
        assert_eq!(
            rows[0],
            vec!["来源文件", "来源Sheet", "日期", "凭证号", "金额"]
        );
        assert_eq!(rows.len(), 3, "一行表头 + 两个文件各一行数据，标题行不混入");
        assert_eq!(rows[1][2], "2026-01-01");
        assert_eq!(rows[2][2], "2026-02-01", "B 的日期列重排到模板日期列");
        assert_eq!(rows[2][3], "记-101");
        assert_eq!(rows[2][4], "300.00");
        let log = read_merged_sheet(&output, "匹配日志");
        assert_eq!(
            log[0],
            vec![
                "文件",
                "Sheet",
                "原表头",
                "处理方式",
                "匹配依据",
                "表头识别"
            ]
        );
        assert_eq!(log.len(), 7, "表头 + 两个文件各 3 列");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn matched_merge_keeps_independent_columns_and_drops_discarded() {
        let root = std::env::temp_dir().join(format!("audit-match-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let template = root.join("A.xlsx");
        let other = root.join("B.xlsx");
        sample_book(
            &template,
            "Sheet1",
            &[&["日期", "金额"], &["2026-01-01", "100.00"]],
        );
        sample_book(
            &other,
            "Sheet1",
            &[
                &["日期", "备注", "临时列", "金额"],
                &["2026-02-01", "银行回单", "垃圾值", "300.00"],
            ],
        );
        for extension in ["xlsx", "csv"] {
            let output = root.join(format!("independent.{extension}"));
            let mut params = base_params(&[template.clone(), other.clone()], &output);
            params["outputFormat"] = extension.into();
            params["headerMatching"] = json!({
                "templatePath": template.to_string_lossy(),
                "templateHeaders": ["日期", "金额"],
                "rememberAliases": [],
                "assignments": [
                    assignment_json(&template, "Sheet1", 0, 1,
                        &["日期", "金额"],
                        &[column_json(0, Some(0), false), column_json(1, Some(1), false)]),
                    assignment_json(&other, "Sheet1", 0, 1,
                        &["日期", "备注", "临时列", "金额"],
                        &[
                            column_json(0, Some(0), false),
                            column_json(1, None, false),
                            column_json(2, None, true),
                            column_json(3, Some(1), false),
                        ]),
                ],
            });
            test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
            let rows: Vec<Vec<String>> = if extension == "csv" {
                read_text_rows(&output)
                    .unwrap()
                    .into_iter()
                    .map(|row| row.into_iter().map(|cell| cell.display()).collect())
                    .collect()
            } else {
                read_merged_sheet(&output, "Merged")
            };
            assert_eq!(
                rows[0],
                vec!["来源文件", "来源Sheet", "日期", "金额", "备注"]
            );
            assert_eq!(rows[2][4], "银行回单", "未匹配列保留为独立列");
            assert!(
                !rows
                    .iter()
                    .any(|row| row.iter().any(|cell| cell == "垃圾值")),
                "丢弃列的数据不能出现在结果里"
            );
            assert!(
                !rows
                    .iter()
                    .any(|row| row.iter().any(|cell| cell == "临时列")),
                "丢弃列本身也不该出现在表头"
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn matched_merge_orders_independent_columns_by_user_order() {
        let root = std::env::temp_dir().join(format!("audit-match-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let template = root.join("A.xlsx");
        let other = root.join("B.xlsx");
        sample_book(
            &template,
            "Sheet1",
            &[&["日期", "金额"], &["2026-01-01", "100.00"]],
        );
        sample_book(
            &other,
            "Sheet1",
            &[
                &["日期", "备注", "附注", "金额"],
                &["2026-02-01", "银行回单", "补充说明", "300.00"],
            ],
        );
        let output = root.join("independent-order.xlsx");
        let mut params = base_params(&[template.clone(), other.clone()], &output);
        params["headerMatching"] = json!({
            "templatePath": template.to_string_lossy(),
            "templateHeaders": ["日期", "金额"],
            "rememberAliases": [],
            "assignments": [
                assignment_json(&template, "Sheet1", 0, 1,
                    &["日期", "金额"],
                    &[column_json(0, Some(0), false), column_json(1, Some(1), false)]),
                // 用户在未匹配区把「附注」拖到「备注」前面：输出顺序跟随。
                assignment_json(&other, "Sheet1", 0, 1,
                    &["日期", "备注", "附注", "金额"],
                    &[
                        column_json(0, Some(0), false),
                        column_json(1, None, false),
                        column_json(2, None, false),
                        column_json(3, Some(1), false),
                    ]),
            ],
        });
        params["headerMatching"]["assignments"][1]["independentOrder"] = json!([2, 1]);
        test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
        let rows = read_merged_sheet(&output, "Merged");
        assert_eq!(
            rows[0],
            vec!["来源文件", "来源Sheet", "日期", "金额", "附注", "备注"],
            "独立列按用户排序输出"
        );
        assert_eq!(rows[2][4], "补充说明");
        assert_eq!(rows[2][5], "银行回单");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn alias_import_parses_two_column_layout() {
        let with_header = vec![
            vec!["源列名".into(), "目标列名".into()],
            vec!["记账日期".into(), "日期".into()],
            vec!["".into(), "".into()],
            vec!["本月合计".into(), "金额".into()],
        ];
        assert_eq!(
            parse_alias_pairs(&with_header),
            vec![
                ("记账日期".to_string(), "日期".to_string()),
                ("本月合计".to_string(), "金额".to_string()),
            ],
            "表头行跳过，空行跳过"
        );
        let without_header = vec![
            vec!["记账日期".into(), "日期".into()],
            vec!["本月合计".into(), "金额".into()],
        ];
        assert_eq!(
            parse_alias_pairs(&without_header).len(),
            2,
            "无表头时首行即数据"
        );
        let single_column = vec![vec!["只有一列".into()]];
        assert!(parse_alias_pairs(&single_column).is_empty());
        assert!(parse_alias_pairs(&[]).is_empty());
    }

    #[test]
    fn rematch_accepts_session_hint_aliases() {
        let value = call(
            "excel_merger.rematch",
            json!({
                "templateHeaders": ["金额"],
                "headers": ["本月合计"],
                "aliases": [{"source": "本月合计", "target": "金额"}],
            }),
        )
        .unwrap();
        let matches = value["matches"].as_array().unwrap();
        assert_eq!(matches[0]["target"], json!(0));
        assert_eq!(matches[0]["reason"], "我的对照表");
    }

    #[test]
    fn matched_merge_supports_two_layer_template_headers() {
        let root = std::env::temp_dir().join(format!("audit-match-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let template = root.join("A.xlsx");
        // 两层表头：「金额」横向合并跨两列，读取层只有首格有值。
        let mut workbook = Workbook::new();
        let worksheet = workbook.add_worksheet();
        worksheet.set_name("Sheet1").unwrap();
        let header_format = Format::new().set_bold();
        worksheet
            .write_string_with_format(0, 0, "日期", &header_format)
            .unwrap();
        worksheet
            .merge_range(0, 1, 0, 2, "金额", &header_format)
            .unwrap();
        worksheet
            .write_string_with_format(1, 1, "借方", &header_format)
            .unwrap();
        worksheet
            .write_string_with_format(1, 2, "贷方", &header_format)
            .unwrap();
        worksheet.write_string(2, 0, "2026-01-01").unwrap();
        worksheet.write_number(2, 1, 100.0).unwrap();
        worksheet.write_number(2, 2, 50.0).unwrap();
        workbook.save(&template).unwrap();
        let flat = ["日期", "金额-借方", "金额-贷方"];

        let preview = call(
            "excel_merger.match_preview",
            json!({"inputPaths": [template.to_string_lossy()], "sheetAction": "default"}),
        )
        .unwrap();
        assert_eq!(
            preview["template"]["headers"],
            json!(flat),
            "两层表头拍平成单层"
        );
        assert_eq!(
            preview["template"]["detection"]["headerRowsCount"],
            json!(2)
        );
        let output = root.join("two-layer.xlsx");
        let mut params = base_params(&[template.clone()], &output);
        params["headerMatching"] = json!({
            "templatePath": template.to_string_lossy(),
            "templateHeaders": flat,
            "rememberAliases": [],
            "assignments": [assignment_json(&template, "Sheet1", 0, 2, &flat,
                &[column_json(0, Some(0), false), column_json(1, Some(1), false), column_json(2, Some(2), false)])],
        });
        test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
        let rows = read_merged_sheet(&output, "Merged");
        assert_eq!(
            rows[0],
            vec!["来源文件", "来源Sheet", "日期", "金额-借方", "金额-贷方"]
        );
        assert_eq!(rows[1][3], "100");
        assert_eq!(rows[1][4], "50");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn matched_merge_keeps_duplicate_and_template_named_independent_columns() {
        let root = std::env::temp_dir().join(format!("audit-match-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let template = root.join("A.xlsx");
        let other = root.join("B.xlsx");
        // A 有两个同名「金额」：一个并入模板，另一个进未匹配区；
        // B 的「日期」被手动移入未匹配区（与模板列同名）——独立列数据都不能丢。
        sample_book(
            &template,
            "Sheet1",
            &[
                &["日期", "金额", "金额"],
                &["2026-01-01", "100.00", "200.00"],
            ],
        );
        sample_book(
            &other,
            "Sheet1",
            &[&["金额", "日期"], &["300.00", "2026-02-01"]],
        );
        let output = root.join("independent.xlsx");
        let mut params = base_params(&[template.clone(), other.clone()], &output);
        params["headerMatching"] = json!({
            "templatePath": template.to_string_lossy(),
            "templateHeaders": ["日期", "金额"],
            "rememberAliases": [],
            "assignments": [
                assignment_json(&template, "Sheet1", 0, 1,
                    &["日期", "金额", "金额"],
                    &[
                        column_json(0, Some(0), false),
                        column_json(1, Some(1), false),
                        column_json(2, None, false),
                    ]),
                assignment_json(&other, "Sheet1", 0, 1,
                    &["金额", "日期"],
                    &[
                        column_json(0, Some(1), false),
                        column_json(1, None, false),
                    ]),
            ],
        });
        test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
        let rows = read_merged_sheet(&output, "Merged");
        assert_eq!(
            rows[0],
            vec![
                "来源文件",
                "来源Sheet",
                "日期",
                "金额",
                "金额(独立)",
                "日期(独立)"
            ],
            "独立列：A 的第二个「金额」撞模板名加标记，B 被移入未匹配区的「日期」同"
        );
        // A 行：第一个金额并入模板「金额」，第二个金额落在自己的独立列。
        assert_eq!(rows[1][3], "100.00");
        assert_eq!(rows[1][4], "200.00");
        // B 行：金额并入模板列，被移入未匹配区的「日期」数据必须保留。
        assert_eq!(rows[2][3], "300.00");
        assert_eq!(rows[2][5], "2026-02-01");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn matched_merge_cross_file_same_name_independents_share_one_column() {
        let root = std::env::temp_dir().join(format!("audit-match-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let template = root.join("A.xlsx");
        let other = root.join("B.xlsx");
        sample_book(&template, "Sheet1", &[&["日期"], &["2026-01-01"]]);
        sample_book(
            &other,
            "Sheet1",
            &[&["日期", "备注"], &["2026-02-01", "B备注"]],
        );
        let output = root.join("shared.xlsx");
        let mut params = base_params(&[template.clone(), other.clone()], &output);
        params["headerMatching"] = json!({
            "templatePath": template.to_string_lossy(),
            "templateHeaders": ["日期"],
            "rememberAliases": [],
            "assignments": [
                assignment_json(&template, "Sheet1", 0, 1, &["日期"],
                    &[column_json(0, Some(0), false)]),
                assignment_json(&other, "Sheet1", 0, 1, &["日期", "备注"],
                    &[column_json(0, Some(0), false), column_json(1, None, false)]),
            ],
        });
        test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
        let rows = read_merged_sheet(&output, "Merged");
        assert_eq!(rows[0], vec!["来源文件", "来源Sheet", "日期", "备注"]);
        assert_eq!(rows[2][3], "B备注");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn matched_merge_rejects_file_modified_after_preview() {
        let root = std::env::temp_dir().join(format!("audit-match-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let input = root.join("A.xlsx");
        // 文件当前表头是「日期/金额」：模拟预览确认后用户删了「凭证号」、加了「金额」。
        sample_book(
            &input,
            "Sheet1",
            &[&["日期", "金额"], &["2026-01-01", "100.00"]],
        );
        let output = root.join("stale.xlsx");
        let mut params = base_params(&[input.clone()], &output);
        // 快照与实际不符：模拟预览确认后用户删了「凭证号」列、加了「金额」列。
        params["headerMatching"] = json!({
            "templatePath": input.to_string_lossy(),
            "templateHeaders": ["日期", "凭证号"],
            "rememberAliases": [],
            "assignments": [assignment_json(&input, "Sheet1", 0, 1, &["日期", "凭证号"],
                &[column_json(0, Some(0), false), column_json(1, Some(1), false)])],
        });
        let error = test_merge(params, Arc::new(AtomicBool::new(false))).unwrap_err();
        assert_eq!(error.code, "HEADER_PLAN_STALE");
        assert!(!output.exists(), "表头不符时不能产出文件");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn match_preview_selects_exact_template_sheet_and_exports_its_column_order() {
        let root = std::env::temp_dir().join(format!("audit-match-sheet-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let input = root.join("多工作表.xlsx");
        let mut workbook = Workbook::new();
        for (name, headers, values) in [
            ("原表", ["日期", "凭证号", "金额"], ["2026-01-01", "记-001", "100"]),
            ("新增清单", ["金额", "日期", "凭证号"], ["200", "2026-02-01", "记-002"]),
        ] {
            let sheet = workbook.add_worksheet();
            sheet.set_name(name).unwrap();
            for (col, header) in headers.iter().enumerate() {
                sheet.write_string(0, col as u16, *header).unwrap();
                sheet.write_string(1, col as u16, values[col]).unwrap();
            }
        }
        workbook.save(&input).unwrap();
        let request = json!({
            "inputPaths": [input.to_string_lossy()], "templatePath": input.to_string_lossy(),
            "templateSheet": "新增清单", "sheetAction": "merge_all",
        });
        let preview = match_preview(&request).unwrap();
        assert_eq!(preview["template"]["sheet"], "新增清单");
        assert_eq!(preview["template"]["headers"], json!(["金额", "日期", "凭证号"]));
        assert_eq!(preview["template"]["rawRows"][1][0], "200");
        assert_eq!(preview["rows"][0]["sheet"], "原表");
        assert_eq!(preview["rows"][0]["matches"][0]["target"], 1);
        assert_eq!(preview["rows"][1]["matches"][0]["target"], 0);
        let assignments: Vec<Value> = preview["rows"].as_array().unwrap().iter().map(|row| {
            let columns: Vec<Value> = row["matches"].as_array().unwrap().iter().enumerate()
                .map(|(source, matched)| json!({
                    "source": source, "target": matched["target"], "discard": false,
                    "manual": false, "reason": matched["reason"],
                })).collect();
            json!({
                "path": row["path"], "sheet": row["sheet"], "headers": row["headers"],
                "headerRow": row["detection"]["headerRow"],
                "headerRowsCount": row["detection"]["headerRowsCount"], "columns": columns,
            })
        }).collect();
        let output = root.join("切换后导出.xlsx");
        let mut params = base_params(&[input.clone()], &output);
        params["sheetAction"] = json!("merge_all");
        params["headerMatching"] = json!({
            "templatePath": input.to_string_lossy(), "templateHeaders": preview["template"]["headers"],
            "rememberAliases": [], "assignments": assignments,
        });
        test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
        let rows = read_merged_sheet(&output, "Merged");
        assert_eq!(rows[0], vec!["来源文件", "来源Sheet", "金额", "日期", "凭证号"]);
        assert_eq!(&rows[1][2..], &["100", "2026-01-01", "记-001"]);
        assert_eq!(&rows[2][2..], &["200", "2026-02-01", "记-002"]);

        let mut invalid = request.clone();
        invalid["templateSheet"] = json!("不存在");
        assert_eq!(match_preview(&invalid).unwrap_err().code, "SHEET_READ_FAILED");

        let mut default_request = request.clone();
        default_request.as_object_mut().unwrap().remove("templateSheet");
        assert_eq!(match_preview(&default_request).unwrap()["template"]["sheet"], "原表");
        default_request["sheetAction"] = json!("match_selected");
        default_request["targetSheets"] = json!(["新增清单"]);
        assert_eq!(match_preview(&default_request).unwrap()["template"]["sheet"], "新增清单");

        // 外部模板同样精确按 Sheet 取表头，数据只来自输入清单。
        let text = root.join("明细.csv");
        fs::write(&text, "日期,凭证号,金额\n2026-03-01,记-003,300\n").unwrap();
        let mut external = request;
        external["inputPaths"] = json!([text.to_string_lossy()]);
        let external_preview = match_preview(&external).unwrap();
        assert_eq!(external_preview["template"]["sheet"], "新增清单");
        assert_eq!(external_preview["template"]["external"], true);
        assert_eq!(external_preview["rows"].as_array().unwrap().len(), 1);
        external["templatePath"] = json!(text.to_string_lossy());
        external["templateSheet"] = json!("CSV");
        assert_eq!(match_preview(&external).unwrap()["template"]["sheet"], "CSV");
        external["templateSheet"] = json!("不存在");
        assert_eq!(match_preview(&external).unwrap_err().code, "SHEET_READ_FAILED");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn match_preview_reports_detection_and_suggestions() {
        let root = std::env::temp_dir().join(format!("audit-match-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let template = root.join("A.xlsx");
        let other = root.join("B.xlsx");
        sample_book(
            &template,
            "Sheet1",
            &[
                &["日期", "凭证号", "借方金额"],
                &["2026-01-01", "记-001", "100.00"],
            ],
        );
        sample_book(
            &other,
            "Sheet1",
            &[
                &["XX公司明细账"],
                &["记账日期", "单据编号", "贷方金额"],
                &["2026-02-01", "D-101", "300.00"],
            ],
        );
        let preview = call(
            "excel_merger.match_preview",
            json!({"inputPaths": [template.to_string_lossy(), other.to_string_lossy()], "sheetAction": "default"}),
        )
        .unwrap();
        assert_eq!(
            preview["template"]["headers"],
            json!(["日期", "凭证号", "借方金额"])
        );
        assert_eq!(preview["template"]["external"], json!(false));
        let other_row = &preview["rows"][1];
        assert_eq!(
            other_row["detection"]["headerRow"],
            json!(1),
            "B 的表头在第二行"
        );
        assert_eq!(
            other_row["headers"],
            json!(["记账日期", "单据编号", "贷方金额"])
        );
        assert_eq!(
            other_row["matches"][0]["target"],
            json!(0),
            "记账日期 → 日期（别名）"
        );
        assert_eq!(
            other_row["matches"][1]["target"],
            json!(1),
            "单据编号 → 凭证号（别名）"
        );
        assert_eq!(
            other_row["matches"][2]["target"],
            json!(null),
            "贷方金额与借方金额对立，不能匹配"
        );
        assert_eq!(
            other_row["preview"][0][0], "2026-02-01",
            "预览数据从表头之后取"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn real_biff8_xls_and_text_xls_merge_together() {
        let root = std::env::temp_dir().join(format!("audit-biff8-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let binary = root.join("真正.XLS");
        fs::write(
            &binary,
            include_bytes!("../../tests/fixtures/Excel Merger/simple-biff8.xls"),
        )
        .unwrap();
        assert!(!is_text(&binary));
        assert_eq!(
            inspect(std::slice::from_ref(&binary)).unwrap()["files"][0]["sheets"][0],
            "明细"
        );
        let text = root.join("文本.xls");
        fs::write(&text, GBK.encode("编号\t金额\n002\t456.50\n").0.as_ref()).unwrap();
        for extension in ["csv", "xlsx"] {
            let output = root.join(format!("混合.{extension}"));
            let mut params = base_params(&[binary.clone(), text.clone()], &output);
            params["outputFormat"] = extension.into();
            test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
            let rows: Vec<Vec<Cell>> = if extension == "csv" {
                read_text_rows(&output).unwrap()
            } else {
                open_workbook_auto(&output)
                    .unwrap()
                    .worksheet_range("Merged")
                    .unwrap()
                    .rows()
                    .map(|row| row.iter().map(Cell::from_excel).collect())
                    .collect()
            };
            assert_eq!(rows.len(), 4);
            assert_eq!(rows[1][1].display(), "001");
            assert_eq!(rows[1][2].display(), "123.5");
            assert_eq!(rows[3][1].display(), "002");
            assert_eq!(rows[3][2].display(), "456.50");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn text_xls_encodings_stream_to_csv_and_xlsx() {
        let root = std::env::temp_dir().join(format!("audit-text-xls-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let text = "公司代码\t公司名称\t金额\r\n001009\t\"中文\t名称\"\t1,234.50\r\n001010\t\"跨行\r\n名称\"\t-2\r\n";
        let mut encodings = vec![GBK.encode(text).0.into_owned(), text.as_bytes().to_vec()];
        encodings.push([vec![0xEF, 0xBB, 0xBF], text.as_bytes().to_vec()].concat());
        encodings.push(
            [
                vec![0xFF, 0xFE],
                text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            ]
            .concat(),
        );
        encodings.push(
            [
                vec![0xFE, 0xFF],
                text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            ]
            .concat(),
        );
        for (index, bytes) in encodings.iter().enumerate() {
            let input = root.join(format!("输入{index}.XLS"));
            fs::write(&input, bytes).unwrap();
            assert!(is_text(&input));
            let inspected = inspect(std::slice::from_ref(&input)).unwrap();
            assert_eq!(inspected["files"][0]["format"], "分隔文本");
            assert!(inspected["files"][0]["error"].is_null());
            for extension in ["csv", "xlsx"] {
                let output = root.join(format!("输出{index}.{extension}"));
                let mut params = base_params(std::slice::from_ref(&input), &output);
                params["outputFormat"] = extension.into();
                params["sheetAction"] = "merge_all".into();
                test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
                let rows = if extension == "csv" {
                    read_text_rows(&output).unwrap()
                } else {
                    open_workbook_auto(&output)
                        .unwrap()
                        .worksheet_range("Merged")
                        .unwrap()
                        .rows()
                        .map(|row| row.iter().map(Cell::from_excel).collect())
                        .collect()
                };
                assert_eq!(rows.len(), 3);
                assert_eq!(rows[0][2].display(), "公司代码");
                assert_eq!(rows[1][2].display(), "001009");
                assert_eq!(rows[1][3].display(), "中文\t名称");
                assert_eq!(rows[1][4].display(), "1,234.50");
                assert_eq!(rows[2][3].display(), "跨行\r\n名称");
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn text_xls_stream_boundaries_cancel_and_late_decode_failure() {
        let root = std::env::temp_dir().join(format!("audit-text-stream-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let input = root.join("长文本.XLS");
        let text = format!("编号\t名称\n{}", "001\t中文名称\n".repeat(20_000));
        fs::write(&input, GBK.encode(&text).0.as_ref()).unwrap();
        let cancel = AtomicBool::new(false);
        let mut count = 0;
        for_each_text_row(&input, &cancel, |row| {
            if count > 0 {
                assert_eq!(row[1].display(), "中文名称");
            }
            count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 20_001);
        let err = for_each_text_row(&input, &cancel, |_| {
            cancel.store(true, Ordering::Relaxed);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(err.code, "JOB_CANCELLED");
        let mut bytes = GBK.encode(&text).0.into_owned();
        bytes.push(0x81); // dangling GBK lead byte, beyond the sniff sample
        fs::write(&input, bytes).unwrap();
        let output = root.join("结果.csv");
        let mut params = base_params(&[input.clone()], &output);
        params["outputFormat"] = "csv".into();
        // 零星编码瑕疵（如导出时个别字符写坏）：不再整档报错，替换为 U+FFFD
        // 继续合并，并在结果警告里留痕。
        let summary = test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
        let warnings = summary["warnings"].as_array().unwrap();
        assert!(warnings
            .iter()
            .any(|w| w.as_str().unwrap().contains("占位继续处理")));
        assert!(output.exists());
        // 大面积解码替换说明编码判断错了：仍然中止，绝不发布读了一半的文件。
        fs::remove_file(&output).unwrap();
        let mut dense = GBK.encode(&text).0.into_owned();
        dense.extend(std::iter::repeat(0xFF).take(120 * 1024));
        fs::write(&input, dense).unwrap();
        let mut params = base_params(&[input], &output);
        params["outputFormat"] = "csv".into();
        let err = test_merge(params, Arc::new(AtomicBool::new(false))).unwrap_err();
        assert_eq!(err.code, "TEXT_ENCODING_INVALID");
        assert!(err.user_message.contains("长文本.XLS"));
        assert!(!output.exists());
        assert!(!partial_output_path(&output).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn xls_detection_does_not_swallow_workbooks_or_markup_and_keeps_errors() {
        let root = std::env::temp_dir().join(format!("audit-xls-detect-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let input = root.join("源.XLS");
        sample_book(&input, "明细", &[&["编号", "金额"], &["001", "2"]]);
        assert!(!is_text(&input));
        assert_eq!(
            inspect(std::slice::from_ref(&input)).unwrap()["files"][0]["sheets"][0],
            "明细"
        );
        let output = root.join("结果.csv");
        let mut params = base_params(std::slice::from_ref(&input), &output);
        params["outputFormat"] = "csv".into();
        test_merge(params.clone(), Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(read_text_rows(&output).unwrap()[1][1].display(), "001");
        fs::remove_file(&output).unwrap();
        for bytes in [
            b"<html>\t<table>\na\tb".as_slice(),
            b"\xD0\xCF\x11\xE0\ta\nb\tc",
            b"broken workbook",
        ] {
            fs::write(&input, bytes).unwrap();
            assert!(!is_text(&input));
            let err = test_merge(params.clone(), Arc::new(AtomicBool::new(false))).unwrap_err();
            assert_eq!(err.code, "MERGER_NO_DATA");
            assert!(err.user_message.contains("源.XLS"));
            assert!(!output.exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fa_jobs_have_a_dedicated_native_tool_id() {
        for method in [
            "fa.match",
            "fa.preview",
            "fa.export",
            "fa.tbje_preview",
            "fa.tbje_export",
        ] {
            assert_eq!(tool_id(method), "fa_list");
            assert!(is_supported_job_method(method));
        }
        assert_eq!(tool_id("fa.unknown"), "fa_list");
        assert!(!is_supported_job_method("fa.unknown"));
    }

    /// 正负数智能标记复用 kanzhang. 前缀（读取、科目取值都是同一套），
    /// 但它的 job 事件必须走自己的 toolId，否则会被看账页面接走。
    #[test]
    fn je_mark_jobs_route_to_their_own_tool() {
        for method in ["kanzhang.mark_inspect", "kanzhang.mark_export"] {
            assert_eq!(tool_id(method), "je_sign_mark");
            assert!(is_supported_job_method(method));
        }
        // 看账自己的方法不能被 mark_ 分支顺手带走。
        for method in [
            "kanzhang.inspect",
            "kanzhang.accounts",
            "kanzhang.filter",
            "kanzhang.export",
        ] {
            assert_eq!(tool_id(method), "kanzhang");
        }
        assert!(!is_supported_job_method("kanzhang.mark_unknown"));
    }

    #[test]
    fn memory_protection_covers_all_je_workers() {
        assert!(memory_protected_method("kanzhang.export"));
        assert!(memory_protected_method("fx.preview"));
        assert!(memory_protected_method("fx.export"));
        assert!(memory_protected_method("deposit.preview"));
        assert!(memory_protected_method("deposit.export"));
        assert!(memory_protected_method("loan.preview"));
        assert!(memory_protected_method("loan.export"));
        assert!(memory_protected_method("fa.tbje_preview"));
        assert!(memory_protected_method("fa.tbje_export"));
        assert!(memory_protected_method("tbje_check.run"));
        assert!(memory_protected_method("tbje_check.export_batch"));
        for method in ["fa.dep_calculate", "fa.policy_compare", "fa.match", "fuzzy.match", "fuzzy.export"] {
            assert!(memory_protected_method(method));
        }
        assert!(!memory_protected_method("file_list.export"));
    }

    #[test]
    fn missing_excel_paths_do_not_force_worker_memory_limits() {
        let cases = [
            ("loan.inspect_full", json!({"kind":"je","source":{"inputPath":"C:\\data\\missing-je.xlsx"}})),
            ("loan.preview", json!({"mode":"ledger","ledgerSource":{"source":{"inputPath":"C:\\data\\missing-ledger.xlsx"}}})),
            ("kanzhang.inspect", json!({"inputPath":"C:\\data\\je.xlsx"})),
            (
                "fx.preview",
                json!({"jeSource":{"inputPath":"C:\\data\\je.xls"}}),
            ),
            (
                "deposit.export",
                json!({"jeSource":{"inputPath":"C:\\data\\je.xlsm"}}),
            ),
            (
                "loan.preview",
                json!({"jeSource":{"source":{"inputPath":"C:\\data\\je.xlsb"}}}),
            ),
            (
                "fa.tbje_preview",
                json!({"tbSource":{"inputPath":"C:\\data\\tb.xlsx"}}),
            ),
            (
                "tbje_check.run",
                json!({"inputPaths":["C:\\data\\tb.xlsx", "C:\\data\\je.xlsx"]}),
            ),
        ];

        for (method, params) in cases {
            assert!(memory_protected_method(method));
            assert!(!memory_protected_job(method, &params));
            assert!(!hard_memory_limited_job(method, &params));
        }
    }

    #[test]
    fn tbje_mapping_preflight_uses_the_same_read_plan_as_the_check() {
        let params = json!({"prepareMappings":true,"groups":[
            {"tbSource":{"inputPath":"C:/not-yet-read/tb.csv"},"jeSource":{"inputPath":"C:/not-yet-read/je.csv"}}
        ]});
        assert!(!hard_memory_limited_job("tbje_check.run_batch", &params));
        assert!(!hard_memory_limited_job("tbje_check.run_batch", &json!({"groups":[]})));
    }

    #[test]
    fn joint_input_discovery_covers_card_lists_fuzzy_and_nested_sources() {
        let params=json!({"beginPath":"begin.xlsx","endPath":"end.xlsx",
            "sourceA":{"path":"a.csv"},"sourceB":{"path":"b.xlsx"},
            "tbSource":{"source":{"inputPath":"tb.xlsx"}},"inputPaths":["a.csv","other.csv"],
            "outputPath":"result.xlsx","snapshot":{"path":"cache.json"}});
        let mut paths=HashSet::new();collect_input_paths(&params,&mut paths);
        let expected=["begin.xlsx","end.xlsx","a.csv","b.xlsx","tb.xlsx","other.csv"].into_iter().map(PathBuf::from).collect();
        assert_eq!(paths,expected);
    }

    #[test]
    fn loan_read_plan_matches_reader_and_survives_worker_transfer() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("多表读取策略.xlsx");
        let mut archive = zip::ZipWriter::new(fs::File::create(&input).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, body) in [
            ("xl/workbook.xml", "<workbook><sheets><sheet name=\"序时账\" r:id=\"r1\"/><sheet name=\"其他\" r:id=\"r2\"/></sheets></workbook>"),
            ("xl/_rels/workbook.xml.rels", "<Relationships><Relationship Id=\"r1\" Target=\"worksheets/sheet1.xml\"/><Relationship Id=\"r2\" Target=\"worksheets/sheet2.xml\"/></Relationships>"),
        ] {
            archive.start_file(name, options).unwrap();
            archive.write_all(body.as_bytes()).unwrap();
        }
        for (name, blocks) in [("sheet1.xml", 192), ("sheet2.xml", 1024)] {
            archive.start_file(format!("xl/worksheets/{name}"), options).unwrap();
            archive.write_all(b"<worksheet><sheetData/>").unwrap();
            for _ in 0..blocks { archive.write_all(&[b' '; 65536]).unwrap(); }
            archive.write_all(b"</worksheet>").unwrap();
        }
        crate::disk_table::pad_policy_test_archive(&mut archive);
        archive.finish().unwrap();
        let gib = 1024_u64 * 1024 * 1024;
        let params = json!({"kind":"je","source":{"inputPath":input,"sheet":"序时账"}});
        let low = crate::resource_budget::MemoryStatus {
            total:16*gib, available:gib/8, commit_available:gib/8,
        };
        let normal = crate::resource_budget::with_test_memory(low, || {
            // 复现旧监控乘4判磁盘，而实际JE读取乘1仍为普通模式。
            assert!(crate::disk_table::should_use_disk(&[&input], 4));
            assert!(!crate::disk_table::should_use_disk_for_sheets(&[(&input, Some("序时账"))], 1));
            assert!(!hard_memory_limited_job("loan.inspect_full", &params));
            crate::loan_interest::job_read_plan("loan.inspect_full", &params).unwrap()
        });
        assert!(!normal.uses_disk());
        let request = WorkerRequest {
            job_id:"read-plan".into(), method:"loan.inspect_full".into(), params:params.clone(),
            cancel_path:String::new(), pause_path:String::new(), memory_protected:false,
            read_plan:Some(normal),
        };
        let transferred: WorkerRequest = serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap();
        let guard = transferred.read_plan.unwrap().enter();
        crate::resource_budget::with_test_memory(low, || {
            // worker内包括公共嵌套读表也遵守计划，不重新按整本/其他倍数判磁盘。
            assert!(!crate::disk_table::should_use_disk(&[&input], 4));
            assert!(!crate::tabular::disk_ledger_applies(&input));
        });
        drop(guard);
        let disk = crate::resource_budget::with_test_memory(low, || {
            let tb = json!({"kind":"tb","source":{"inputPath":input,"sheet":"序时账"}});
            assert!(hard_memory_limited_job("loan.inspect_full", &tb));
            let other = json!({"kind":"je","source":{"inputPath":input,"sheet":"其他"}});
            assert!(hard_memory_limited_job("loan.inspect_full", &other));
            crate::loan_interest::job_read_plan("loan.inspect_full", &other).unwrap()
        });
        let guard = disk.enter();
        crate::resource_budget::with_test_memory(crate::resource_budget::MemoryStatus {
            total:64*gib, available:60*gib, commit_available:60*gib,
        }, || {
            assert!(crate::disk_table::should_use_disk(&[&input], 1), "内存恢复也不切回整表读取");
        });
        drop(guard);
        crate::resource_budget::with_test_memory(low, || {
            assert!(crate::disk_table::should_use_disk(&[&input], 4), "计划作用域结束后恢复动态判断");
        });
    }

    #[test]
    fn loan_read_plan_preserves_joint_tb_je_and_ledger_policies() {
        let dir = tempfile::tempdir().unwrap();
        let tb = dir.path().join("tb.csv");
        let je = dir.path().join("je.csv");
        // 每份恰好50MiB：单份普通，TB+JE乘4的联合工作集进入磁盘。
        fs::File::create(&tb).unwrap().set_len(50*1024*1024).unwrap();
        fs::File::create(&je).unwrap().set_len(50*1024*1024).unwrap();
        let gib = 1024_u64 * 1024 * 1024;
        crate::resource_budget::with_test_memory(crate::resource_budget::MemoryStatus {
            total:16*gib, available:45*gib/10, commit_available:8*gib,
        }, || {
            assert!(!crate::disk_table::should_use_disk(&[&tb], 4));
            for method in ["loan.preview", "loan.export"] {
                let params = json!({"mode":"tb","tbSource":{"source":{"inputPath":tb}},
                    "jeSource":{"source":{"inputPath":je}}});
                let plan = crate::loan_interest::job_read_plan(method, &params).unwrap();
                assert!(hard_memory_limited_job(method, &params));
                let _guard = plan.enter();
                assert!(crate::disk_table::should_use_disk(&[&tb], 4));
                assert!(crate::tabular::disk_ledger_applies(&je));
            }
            let params = json!({"mode":"ledger","ledgerSource":{"source":{"inputPath":tb}},
                "tbSource":{"source":{"inputPath":tb}}, "jeSource":{"source":{"inputPath":je}},
                "rateLedgerSource":{"source":{"inputPath":je}}});
            assert!(!hard_memory_limited_job("loan.preview", &params), "台账不沿用TB+JE的乘4口径");
            let plan = crate::loan_interest::job_read_plan("loan.export", &params).unwrap();
            assert!(!plan.uses_disk());
            let _guard = plan.enter();
            assert!(!crate::tabular::disk_ledger_applies(&tb));
            assert!(!crate::tabular::disk_ledger_applies(&je));
        });
    }

    #[test]
    fn ordinary_mode_workers_skip_low_memory_gate_but_disk_inputs_remain_protected() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.csv");
        fs::write(&small, "科目,金额\n1002,10\n").unwrap();
        let expanded = dir.path().join("expanded.xlsx");
        let mut archive = zip::ZipWriter::new(fs::File::create(&expanded).unwrap());
        archive.start_file("xl/worksheets/sheet1.xml", zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)).unwrap();
        for _ in 0..1024 { archive.write_all(&[b' '; 65536]).unwrap(); }
        crate::disk_table::pad_policy_test_archive(&mut archive);
        archive.finish().unwrap();
        crate::resource_budget::with_test_memory(crate::resource_budget::MemoryStatus {
            total: 16 * 1024 * 1024 * 1024, available: 128 * 1024 * 1024, commit_available: 128 * 1024 * 1024,
        }, || {
            for method in ["loan.preview", "deposit.preview", "fx.preview", "fa.tbje_preview", "tbje_check.run", "kanzhang.export", "fuzzy.match"] {
                assert!(!hard_memory_limited_job(method, &json!({"inputPath":small})), "{method}");
                assert!(hard_memory_limited_job(method, &json!({"inputPath":expanded})), "{method}");
            }
            assert!(!hard_memory_limited_job("file_list.export", &json!({"inputPath":expanded})));
        });
    }

    /// FA 子工具的 job 事件必须路由到各自的页面（useJobEvents 按 toolId 过滤），
    /// 不能落进 fa. 前缀兜底被当成 fa_list。
    #[test]
    fn fa_subtool_jobs_route_to_their_own_tools() {
        assert_eq!(tool_id("fa.dep_export"), "fa_dep_calc");
        assert!(is_supported_job_method("fa.dep_export"));
        assert_eq!(tool_id("fa.policy_export"), "fa_policy_compare");
        assert!(is_supported_job_method("fa.policy_export"));
        // 主工具路由不受影响。
        assert_eq!(tool_id("fa.preview"), "fa_list");
    }

    #[test]
    fn roll_forward_jobs_have_a_dedicated_native_tool_id() {
        for method in ["roll_forward.process", "roll_forward.process_companies"] {
            assert_eq!(tool_id(method), "audit_roll_forward");
            assert!(is_supported_job_method(method));
        }
        assert_eq!(tool_id("roll_forward.unknown"), "audit_roll_forward");
        assert!(!is_supported_job_method("roll_forward.unknown"));
    }

    #[test]
    fn scan_inspect_and_vertical_merge_are_rust_native() {
        let root = std::env::temp_dir().join(format!("audit-rust-merger-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let first = root.join("一.xlsx");
        let second = root.join("二.xlsx");
        let output = root.join("结果.xlsx");
        sample_book(&first, "明细", &[&["姓名", "金额"], &["甲", "100"]]);
        sample_book(&second, "明细", &[&["姓名", "金额"], &["乙", "200"]]);

        let scanned = call("excel_merger.scan_folder", json!({"folder":root})).unwrap();
        assert_eq!(scanned["fileCount"], 2);
        let inspected = call(
            "excel_merger.inspect",
            json!({"inputPaths":[first, second]}),
        )
        .unwrap();
        assert_eq!(inspected["engine"], "rust");
        assert_eq!(inspected["availableSheets"], json!(["明细"]));

        let params = base_params(&[root.join("一.xlsx"), root.join("二.xlsx")], &output);
        let result = test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(result["engine"], "rust");
        let mut book = open_workbook_auto(&output).unwrap();
        let range = book.worksheet_range("Merged").unwrap();
        let values = range
            .rows()
            .map(|row| row.iter().map(ToString::to_string).collect::<Vec<_>>())
            .collect::<Vec<_>>();
        assert_eq!(values.len(), 4);
        assert_eq!(values[0][1], "姓名");
        assert_eq!(values[3][2], "200");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn horizontal_merge_detects_headers_and_pads_short_tables() {
        let root =
            std::env::temp_dir().join(format!("audit-rust-horizontal-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let first = root.join("左.xlsx");
        let second = root.join("右.xlsx");
        let output = root.join("横向.csv");
        sample_book(
            &first,
            "数据",
            &[&["姓名", "金额"], &["甲", "100"], &["乙", "200"]],
        );
        sample_book(&second, "数据", &[&["合同", "日期"], &["A", "2026-01-01"]]);
        let mut params = base_params(&[first, second], &output);
        params["outputFormat"] = "csv".into();
        params["direction"] = "horizontal".into();
        test_merge(params, Arc::new(AtomicBool::new(false))).unwrap();
        let bytes = fs::read(&output).unwrap();
        assert!(bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
        let text = String::from_utf8_lossy(&bytes[3..]);
        assert!(text.contains("姓名,金额,合同,日期"));
        assert!(text.contains("乙,200,,"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn cancelled_job_does_not_create_output() {
        let root = std::env::temp_dir().join(format!("audit-rust-cancel-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let input = root.join("输入.xlsx");
        let output = root.join("结果.xlsx");
        sample_book(&input, "Sheet1", &[&["A"]]);
        let cancel = Arc::new(AtomicBool::new(true));
        let error = test_merge(base_params(&[input], &output), cancel).unwrap_err();
        assert_eq!(error.code, "JOB_CANCELLED");
        assert!(!output.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn automatic_output_names_do_not_overwrite_and_csv_has_bom() {
        let root = std::env::temp_dir().join(format!("audit-rust-output-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let input = root.join("输入.xlsx");
        sample_book(&input, "Sheet1", &[&["编号", "金额"], &["1", "100"]]);
        let params = json!({
            "inputPaths":[input], "outputDirectory":root, "outputFormat":"xlsx",
            "outputMode":"one_sheet", "direction":"vertical", "sheetAction":"default",
            "targetSheets":[], "addHyperlinks":false
        });
        let first = test_merge(params.clone(), Arc::new(AtomicBool::new(false))).unwrap();
        let second = test_merge(params.clone(), Arc::new(AtomicBool::new(false))).unwrap();
        assert_ne!(first["outputPaths"][0], second["outputPaths"][0]);
        let mut csv_params = params;
        csv_params["outputFormat"] = "csv".into();
        let csv = test_merge(csv_params, Arc::new(AtomicBool::new(false))).unwrap();
        let csv_path = PathBuf::from(csv["outputPaths"][0].as_str().unwrap());
        assert!(fs::read(csv_path).unwrap().starts_with(&[0xEF, 0xBB, 0xBF]));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unreadable_workbook_is_reported_without_losing_valid_files() {
        let root =
            std::env::temp_dir().join(format!("audit-rust-warning-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let valid = root.join("正常.xlsx");
        let broken = root.join("损坏.xlsx");
        let output = root.join("结果.xlsx");
        sample_book(&valid, "Sheet1", &[&["A"], &["1"]]);
        fs::write(&broken, b"not an xlsx").unwrap();
        let result = test_merge(
            base_params(&[broken, valid], &output),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(result["warnings"].as_array().unwrap().len(), 1);
        assert!(output.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn output_cannot_replace_an_input_file() {
        let root =
            std::env::temp_dir().join(format!("audit-rust-overwrite-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let input = root.join("输入.xlsx");
        sample_book(&input, "Sheet1", &[&["A"]]);
        let error = test_merge(
            base_params(std::slice::from_ref(&input), &input),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert_eq!(error.code, "OUTPUT_OVERWRITES_INPUT");
        assert!(input.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sheet_names_are_excel_safe_and_case_insensitively_unique() {
        let mut used = HashSet::new();
        assert_eq!(unique_sheet_name("A/B:*?[]\\", &mut used), "A_B______");
        assert_eq!(unique_sheet_name("a_b______", &mut used), "a_b_______1");
        assert!(
            unique_sheet_name(&"中".repeat(40), &mut used)
                .chars()
                .count()
                <= 31
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires desktop Microsoft Excel"]
    fn excel_com_preserves_formula_and_sheet_order() {
        let root = std::env::temp_dir().join(format!("audit-rust-com-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let first = root.join("甲.xlsx");
        let second = root.join("乙.xlsx");
        let output = root.join("原样复制.xlsx");
        rich_book(&first, "底稿一", "甲标题");
        rich_book(&second, "底稿二", "乙标题");
        let plans = vec![
            crate::excel_com::CopySheet {
                source_path: first,
                source_sheet: "底稿一".into(),
                output_sheet: "甲".into(),
                source_file: "甲.xlsx".into(),
            },
            crate::excel_com::CopySheet {
                source_path: second,
                source_sheet: "底稿二".into(),
                output_sheet: "乙".into(),
                source_file: "乙.xlsx".into(),
            },
        ];
        crate::excel_com::copy_sheets_exact(&plans, &output, true, &|_, _, _, _| {}, &|| Ok(()))
            .unwrap();
        crate::xlsx_numbers::normalize_copied_workbook(&output, &|| Ok(())).unwrap();
        let mut workbook = open_workbook_auto(&output).unwrap();
        assert_eq!(workbook.sheet_names(), &["Reference", "甲", "乙"]);
        let formulas = workbook.worksheet_formula("甲").unwrap();
        assert!(
            formulas
                .rows()
                .flatten()
                .any(|formula| formula.contains("A2+1"))
        );
        drop(workbook);
        let mut archive = zip::ZipArchive::new(fs::File::open(&output).unwrap()).unwrap();
        let mut reference_xml = String::new();
        archive
            .by_name("xl/worksheets/sheet1.xml")
            .unwrap()
            .read_to_string(&mut reference_xml)
            .unwrap();
        assert!(reference_xml.contains("<hyperlink"));
        let mut copied_xml = String::new();
        archive
            .by_name("xl/worksheets/sheet2.xml")
            .unwrap()
            .read_to_string(&mut copied_xml)
            .unwrap();
        assert!(copied_xml.contains("mergeCell ref=\"A1:B1\""));
        let _ = fs::remove_dir_all(root);
    }
}
