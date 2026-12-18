use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::app_config::AppType;
use crate::services::ProviderService;
use crate::store::AppState;

pub(crate) fn stop_prompt() -> &'static str {
    crate::t!(
        "Close Codex processes using this configuration before switching? Running sessions will be interrupted.",
        "切换前是否关闭正在使用这份配置的 Codex 进程？正在运行的会话会中断。"
    )
}

pub(crate) fn copy_prompt() -> &'static str {
    crate::t!(
        "Use Codex fork to copy local conversations from all accounts into the current provider?",
        "是否使用 Codex 自带的会话复制功能，将本机各账号的会话同步到当前供应商？"
    )
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn stop_processes() -> Result<&'static str, String> {
    let uid = unsafe { libc::geteuid() }.to_string();
    let status = std::process::Command::new("pkill")
        .args(["-TERM", "-u", &uid, "-x", "codex"])
        .status()
        .map_err(|err| format!("pkill: {err}"))?;
    match status.code() {
        Some(0) => Ok(crate::t!(
            "Sent the exit signal to your Codex processes.",
            "已向当前用户的 Codex 进程发送退出信号。"
        )),
        Some(1) => Ok(crate::t!(
            "No running Codex processes were signaled.",
            "当前用户没有可结束的 Codex 进程。"
        )),
        _ => Err(format!("pkill: {status}")),
    }
}

#[cfg(not(unix))]
pub(crate) fn stop_processes() -> Result<&'static str, String> {
    Err(crate::t!(
        "Closing Codex processes is supported on Unix.",
        "当前系统无法从此处关闭 Codex 进程。"
    )
    .into())
}

/// Limit the restart to the current user and the Codex home being switched.
/// Multiple independent Codex homes can run on the same machine.
#[cfg(target_os = "linux")]
fn running_codex_pids(home: &Path) -> Result<Vec<i32>, crate::error::AppError> {
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};

    let home = home.canonicalize().unwrap_or_else(|_| home.to_owned());
    let uid = unsafe { libc::geteuid() };
    let proc = Path::new("/proc");
    let entries = fs::read_dir(proc).map_err(|error| crate::error::AppError::io(proc, error))?;
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        let path = entry.path();
        if !fs::metadata(&path).is_ok_and(|metadata| metadata.uid() == uid)
            || !fs::read(path.join("comm")).is_ok_and(|name| name == b"codex\n")
        {
            continue;
        }
        let is_exited = || match fs::read_to_string(path.join("stat")) {
            Ok(stat) => stat
                .rsplit_once(") ")
                .is_some_and(|(_, fields)| fields.starts_with("Z ") || fields.starts_with("X ")),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        };
        let environment = match fs::read(path.join("environ")) {
            Ok(environment) if environment.is_empty() => continue,
            Ok(environment) => environment,
            Err(error) if error.kind() == io::ErrorKind::NotFound || is_exited() => continue,
            Err(error) => return Err(crate::error::AppError::io(path.join("environ"), error)),
        };
        let env_path = |key: &[u8]| {
            environment
                .split(|byte| *byte == 0)
                .find_map(|entry| entry.strip_prefix(key).filter(|x| !x.is_empty()))
                .map(|entry| PathBuf::from(std::ffi::OsStr::from_bytes(entry)))
        };
        let candidate =
            env_path(b"CODEX_HOME=").or_else(|| env_path(b"HOME=").map(|dir| dir.join(".codex")));
        if let Some(candidate) = candidate {
            let candidate = if candidate.is_relative() {
                let Ok(cwd) = fs::read_link(path.join("cwd")) else {
                    continue;
                };
                cwd.join(candidate)
            } else {
                candidate
            };
            if candidate.canonicalize().unwrap_or(candidate) == home {
                pids.push(pid);
            }
        }
    }
    Ok(pids)
}

pub(crate) fn has_running_codex(home: &Path) -> Result<bool, crate::error::AppError> {
    #[cfg(target_os = "linux")]
    {
        Ok(!running_codex_pids(home)?.is_empty())
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let _ = home;
        let uid = unsafe { libc::geteuid() }.to_string();
        let status = std::process::Command::new("pgrep")
            .args(["-u", &uid, "-x", "codex"])
            .stdout(Stdio::null())
            .status()
            .map_err(|error| crate::error::AppError::Message(format!("pgrep: {error}")))?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(crate::error::AppError::Message(format!("pgrep: {status}"))),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = home;
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn stop_processes() -> Result<&'static str, String> {
    let home = crate::codex_config::get_codex_config_dir();
    let pids = running_codex_pids(&home).map_err(|error| error.to_string())?;
    if pids.is_empty() {
        return Ok(crate::t!(
            "No Codex processes to close.",
            "没有需要关闭的 Codex 进程。"
        ));
    }
    for pid in pids {
        if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(format!("Cannot stop Codex PID {pid}: {error}"));
            }
        }
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while has_running_codex(&home).map_err(|error| error.to_string())? {
        if std::time::Instant::now() >= deadline {
            return Err(crate::t!(
                "Codex is still running. Close the client and retry the provider switch.",
                "Codex 仍在运行。请关闭客户端后重试切换供应商。"
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(75));
    }
    Ok(crate::t!("Closed Codex processes.", "已关闭 Codex 进程。"))
}

pub(crate) fn needs_restart(
    state: &AppState,
    app: &AppType,
) -> Result<bool, crate::error::AppError> {
    if !matches!(app, AppType::Codex) || !crate::sync_policy::should_sync_live(app) {
        return Ok(false);
    }
    if state
        .proxy_service
        .is_app_takeover_active_sync(app)
        .map_err(crate::error::AppError::Message)?
    {
        return Ok(false);
    }
    has_running_codex(&crate::codex_config::get_codex_config_dir())
}

pub(crate) fn switch_provider(
    state: &AppState,
    app: AppType,
    target: &str,
) -> Result<(), crate::error::AppError> {
    use crate::error::AppError;
    use crate::live::project::codex::{CodexProjection, Route, RowInput};

    if needs_restart(state, &app)? {
        return Err(AppError::Message(crate::t!(
            "Codex is still running with the current provider. Close it before switching, or use --restart-codex.",
            "Codex 仍在用当前供应商。请先关闭 Codex，或用 --restart-codex 切换。"
        ).into()));
    }
    let shared_route = if matches!(app, AppType::Codex)
        && crate::sync_policy::should_sync_live(&app)
        && !state
            .proxy_service
            .is_app_takeover_active_sync(&app)
            .map_err(AppError::Message)?
    {
        let row = state
            .db
            .get_provider_by_id(target, app.as_str())?
            .ok_or_else(|| AppError::Message(format!("Provider not found: {target}")))?;
        matches!(
            CodexProjection::of(&RowInput {
                settings: &row.settings_config,
                official: ProviderService::codex_live_write_category(&row) == Some("official"),
                proxy_injected_oauth: false,
            })?
            .route,
            Route::Official | Route::Custom { .. }
        )
    } else {
        false
    };

    let _switch_lock = if shared_route {
        let path =
            crate::codex_config::get_codex_config_dir().join(".cc-switch-provider-switch.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| AppError::io(&path, error))?;
        file.try_lock().map_err(|error| {
            AppError::Message(format!(
                "Another Codex provider switch is in progress: {error}"
            ))
        })?;
        Some(file)
    } else {
        None
    };
    let enabled = if shared_route {
        crate::services::codex_history::enable_shared_route_for_switch(state)?
    } else {
        false
    };
    if let Err(error) = ProviderService::switch(state, app, target) {
        if enabled {
            // Leave the intent in place if the live write already committed.
            log::warn!("Shared Codex history enabled; retry the provider switch if needed");
        }
        return Err(error);
    }
    if shared_route {
        let outcome = crate::codex_history_migration::reconcile_codex_history_on_switch().map_err(|error| {
            AppError::Message(crate::t!(
                format!("Provider selected; repairing existing Codex sessions failed: {error}. Retry the same switch."),
                format!("供应商已选择，但修复原有 Codex 会话失败：{error}。可重试切换到同一供应商。")
            ))
        })?;
        if outcome.skipped_reason.as_deref() == Some("codex_running") {
            return Err(AppError::Message(crate::t!(
                "Provider selected, but Codex started before the history repair. Close it and retry the same switch.",
                "供应商已选择，但 Codex 在修复历史前启动了。请关闭后重试切换到同一供应商。"
            ).into()));
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct HistoryCopy {
    home: PathBuf,
    target: String,
    target_revision: Option<Result<LiveRevision, String>>,
}

impl HistoryCopy {
    pub(crate) fn before_switch(state: &AppState, app: &AppType, target: &str) -> Option<Self> {
        if !matches!(app, AppType::Codex)
            || !crate::sync_policy::should_sync_live(app)
            || ProviderService::current(state, AppType::Codex).ok()? == target
        {
            return None;
        }

        Some(Self {
            home: crate::codex_config::get_codex_config_dir(),
            target: target.into(),
            target_revision: None,
        })
    }

    pub(crate) fn after_switch(mut self) -> Self {
        self.target_revision = Some(live_revision(&self.home));
        self
    }

    pub(crate) fn run(&self, state: &AppState) -> Result<CopyOutcome, String> {
        let _live_guard = crate::live::engine::lock_app("codex");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.home.join(".cc-switch-history-copy.lock"))
            .map_err(|err| format!("Codex history lock: {err}"))?;
        lock.try_lock()
            .map_err(|err| format!("Codex history lock: {err}"))?;

        let revision = self.target_revision.as_ref().ok_or_else(account_changed)?;
        let revision = revision.as_ref().map_err(Clone::clone)?;
        if ProviderService::current(state, AppType::Codex).map_err(|err| err.to_string())?
            != self.target
            || crate::codex_config::get_codex_config_dir() != self.home
            || live_revision(&self.home)? != *revision
        {
            return Err(account_changed());
        }

        with_runtime(async {
            let mut server = CodexServer::start(&self.home).await?;
            let result = self.copy_missing(&mut server, revision).await;
            server.close().await;
            result
        })
    }

    async fn copy_missing(
        &self,
        server: &mut CodexServer,
        revision: &LiveRevision,
    ) -> Result<CopyOutcome, String> {
        let config = server.request("config/read", json!({})).await?;
        let provider = config["config"]["model_provider"]
            .as_str()
            .unwrap_or("openai");
        let mut source = server.list(&[], false).await?;
        // Visit older source threads before their forks so a failed source copy
        // does not cause us to skip an otherwise usable fork.
        source.sort_unstable_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        let existing = server.list(&[provider], true).await?;
        let mut covered: HashSet<String> = existing
            .iter()
            .map(|thread| thread.id.clone())
            .chain(existing.iter().filter_map(LocalThread::fork_parent))
            .collect();
        let mut latest_turns = HashMap::new();
        let mut outcome = CopyOutcome::default();
        for thread in &source {
            if covered.contains(&thread.id) {
                outcome.skipped += 1;
                continue;
            }
            // A fork that ends at the same turn as its source adds no conversation
            // history. A fork with its own turns must remain eligible for copying.
            if let Some(parent) = thread.fork_parent().filter(|id| covered.contains(id)) {
                let latest = server.latest_turn(&thread.id, &mut latest_turns).await;
                if latest.is_some()
                    && latest == server.latest_turn(&parent, &mut latest_turns).await
                {
                    covered.insert(thread.id.clone());
                    outcome.skipped += 1;
                    continue;
                }
            }
            if live_revision(&self.home)? != *revision {
                outcome.failed = source.len() - outcome.copied - outcome.skipped;
                outcome.first_error = Some(account_changed());
                break;
            }
            match server.fork(thread, provider).await {
                Ok(()) => {
                    covered.insert(thread.id.clone());
                    outcome.copied += 1;
                }
                Err(err) => {
                    outcome.failed += 1;
                    outcome.first_error.get_or_insert(err);
                }
            }
        }
        Ok(outcome)
    }
}

fn account_changed() -> String {
    crate::t!(
        "The Codex account or configuration changed before the copy could finish.",
        "Codex 账号或配置发生了变化，历史同步已停止。"
    )
    .into()
}

#[derive(Debug, Default)]
pub(crate) struct CopyOutcome {
    pub(crate) copied: usize,
    pub(crate) skipped: usize,
    pub(crate) failed: usize,
    pub(crate) first_error: Option<String>,
}

impl CopyOutcome {
    pub(crate) fn summary(&self) -> String {
        let mut text = crate::t!(
            format!(
                "Codex history copied {} · skipped {} · failed {}",
                self.copied, self.skipped, self.failed
            ),
            format!(
                "Codex 历史已复制 {} 条 · 跳过 {} 条 · 失败 {} 条",
                self.copied, self.skipped, self.failed
            )
        );
        if let Some(ref error) = self.first_error {
            text.push('\n');
            text.push_str(error);
        }
        text
    }
}

type LiveRevision = [Option<(SystemTime, u64)>; 2];

fn live_revision(home: &Path) -> Result<LiveRevision, String> {
    let metadata = |name| match fs::metadata(home.join(name)) {
        Ok(metadata) => Ok(Some((
            metadata.modified().map_err(|err| err.to_string())?,
            metadata.len(),
        ))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
    };
    Ok([metadata("auth.json")?, metadata("config.toml")?])
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocalThread {
    id: String,
    path: Option<PathBuf>,
    forked_from_id: Option<String>,
    #[serde(default)]
    created_at: i64,
    #[serde(skip)]
    archived: bool,
}

impl LocalThread {
    fn fork_parent(&self) -> Option<String> {
        if self.forked_from_id.is_some() {
            return self.forked_from_id.clone();
        }
        // Some Codex versions only include fork provenance in the rollout header.
        let path = self.path.as_ref()?;
        let mut reader = io::BufReader::new(File::open(path).ok()?.take(256 * 1024));
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let header: Value = serde_json::from_str(&header).ok()?;
        if header["type"].as_str()? != "session_meta" {
            return None;
        }
        header["payload"]["forked_from_id"]
            .as_str()
            .map(str::to_owned)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadPage {
    data: Vec<LocalThread>,
    next_cursor: Option<String>,
}

fn with_runtime<T>(
    future: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?;
    runtime.block_on(future)
}

struct CodexServer {
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    request_id: u64,
}

impl CodexServer {
    async fn start(home: &Path) -> Result<Self, String> {
        let mut child = Command::new("codex")
            .args(["app-server", "--listen", "stdio://"])
            .env("CODEX_HOME", home)
            .current_dir(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| format!("codex app-server: {err}"))?;
        let input = child
            .stdin
            .take()
            .ok_or("Codex app-server stdin unavailable")?;
        let output = child
            .stdout
            .take()
            .ok_or("Codex app-server stdout unavailable")?;
        let mut server = Self {
            child,
            input,
            output: BufReader::new(output).lines(),
            request_id: 0,
        };
        server
            .request(
                "initialize",
                json!({
                    "clientInfo": { "name": "cc-switch-cli", "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await?;
        server
            .write(json!({"method": "initialized"}))
            .await
            .map_err(|err| format!("Codex initialized: {err}"))?;
        Ok(server)
    }

    async fn write(&mut self, message: Value) -> io::Result<()> {
        let mut line = message.to_string();
        line.push('\n');
        self.input.write_all(line.as_bytes()).await
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.request_id += 1;
        let id = self.request_id;
        tokio::time::timeout(Duration::from_secs(25), async {
            self.write(json!({ "id": id, "method": method, "params": params }))
                .await
                .map_err(|err| format!("Codex {method}: {err}"))?;
            while let Some(line) = self
                .output
                .next_line()
                .await
                .map_err(|err| format!("Codex {method}: {err}"))?
            {
                let Ok(mut response) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if response["id"].as_u64() != Some(id) {
                    continue;
                }
                if let Some(result) = response.get_mut("result") {
                    return Ok(result.take());
                }
                return Err(format!(
                    "Codex {method} (RPC {})",
                    response["error"]["code"]
                ));
            }
            Err(format!("Codex {method}: app-server closed"))
        })
        .await
        .map_err(|_| format!("Codex {method} timed out"))?
    }

    async fn list(
        &mut self,
        providers: &[&str],
        current_account_only: bool,
    ) -> Result<Vec<LocalThread>, String> {
        let mut threads = Vec::new();
        let mut ids = HashSet::new();
        for archived in [false, true] {
            let mut cursor = None;
            let mut cursors = HashSet::new();
            loop {
                let page = self
                    .request(
                        "thread/list",
                        json!({
                            "cursor": cursor,
                            "limit": 100,
                            "archived": archived,
                            "modelProviders": providers,
                            "currentAccountOnly": current_account_only,
                        }),
                    )
                    .await?;
                let page: ThreadPage = serde_json::from_value(page)
                    .map_err(|err| format!("Codex thread/list: {err}"))?;
                threads.extend(
                    page.data
                        .into_iter()
                        .filter(|thread| ids.insert(thread.id.clone()))
                        .map(|thread| LocalThread { archived, ..thread }),
                );
                let Some(next) = page.next_cursor else { break };
                if !cursors.insert(next.clone()) {
                    return Err("Codex thread/list returned a repeated cursor".into());
                }
                cursor = Some(next);
            }
        }
        Ok(threads)
    }

    async fn latest_turn(
        &mut self,
        id: &str,
        cache: &mut HashMap<String, Option<String>>,
    ) -> Option<String> {
        if let Some(turn) = cache.get(id) {
            return turn.clone();
        }
        let turn = self
            .request(
                "thread/turns/list",
                json!({"threadId": id, "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded"}),
            )
            .await
            .ok()
            .and_then(|page| page.pointer("/data/0/id")?.as_str().map(str::to_owned));
        cache.insert(id.to_owned(), turn.clone());
        turn
    }

    async fn fork(&mut self, source: &LocalThread, provider: &str) -> Result<(), String> {
        let source_params = json!({"threadId": source.id});
        if source.archived {
            self.request("thread/unarchive", source_params.clone())
                .await?;
        }
        let fork = self
            .request(
                "thread/fork",
                json!({
                    "threadId": source.id,
                    "modelProvider": provider,
                    "excludeTurns": true,
                }),
            )
            .await;
        // Fork requires an unarchived source. Restore its archive state even on an RPC error.
        let restore = if source.archived {
            self.request("thread/archive", source_params)
                .await
                .map(|_| ())
                .map_err(|err| format!("{err} ({})", source.id))
        } else {
            Ok(())
        };
        let copy = match fork {
            Ok(fork) => {
                let id = fork["thread"]["id"]
                    .as_str()
                    .ok_or("Codex fork did not return a thread ID")?;
                let params = json!({"threadId": id});
                if source.archived {
                    self.request("thread/archive", params).await.map(|_| ())
                } else {
                    let _ = self.request("thread/unsubscribe", params).await;
                    Ok(())
                }
            }
            Err(err) => Err(err),
        };
        restore.and(copy)
    }

    async fn close(self) {
        let Self {
            mut child, input, ..
        } = self;
        drop(input);
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn history_copy_includes_other_accounts_and_keeps_diverged_forks() {
        let home = tempfile::tempdir().unwrap();
        let job = HistoryCopy {
            home: home.path().to_owned(),
            target: "relay".into(),
            target_revision: None,
        };
        let result = with_runtime(async {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cli::codex_switch::tests::history_copy_app_server_fixture",
                    "--ignored",
                    "--nocapture",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let input = child.stdin.take().unwrap();
            let output = BufReader::new(child.stdout.take().unwrap()).lines();
            let mut server = CodexServer {
                child,
                input,
                output,
                request_id: 0,
            };
            let result = job.copy_missing(&mut server, &[None, None]).await;
            server.close().await;
            result
        })
        .unwrap();
        assert_eq!((result.copied, result.skipped, result.failed), (3, 4, 0));
    }

    #[test]
    #[ignore = "spawned by the history copy test as a stdio server"]
    fn history_copy_app_server_fixture() {
        let mut output = io::stdout().lock();
        for line in io::stdin().lock().lines() {
            let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let params = &request["params"];
            let scoped = params["currentAccountOnly"].as_bool();
            let archived = params["archived"].as_bool() == Some(true);
            let thread = params["threadId"].as_str().unwrap_or_default();
            let result = match request["method"].as_str().unwrap() {
                "config/read" => json!({"config": {"model_provider": "custom"}}),
                "thread/list" => {
                    let data = if scoped == Some(false) && params["modelProviders"] == json!([]) {
                        if archived {
                            json!([{"id": "archived-from-another-account", "createdAt": 5}])
                        } else {
                            json!([
                                {"id": "older-account", "createdAt": 1},
                                {"id": "visible", "createdAt": 0},
                                {"id": "existing-copy", "forkedFromId": "already-copied", "createdAt": 2},
                                {"id": "already-copied", "createdAt": 1},
                                {"id": "duplicate", "forkedFromId": "older-account", "createdAt": 3},
                                {"id": "diverged", "forkedFromId": "visible", "createdAt": 4}
                            ])
                        }
                    } else {
                        assert_eq!(scoped, Some(true));
                        assert_eq!(params["modelProviders"], json!(["custom"]));
                        if archived {
                            json!([])
                        } else {
                            json!([
                                {"id": "visible"},
                                {"id": "existing-copy", "forkedFromId": "already-copied"}
                            ])
                        }
                    };
                    json!({"data": data})
                }
                "thread/turns/list" => {
                    let turn = match thread {
                        "older-account" | "duplicate" => "shared-turn",
                        "visible" => "original-turn",
                        "diverged" => "new-turn",
                        _ => panic!("unexpected turn lookup for {thread}"),
                    };
                    json!({"data": [{"id": turn}]})
                }
                "thread/fork" => {
                    assert_eq!(params["modelProvider"], "custom");
                    assert!(matches!(
                        thread,
                        "older-account" | "diverged" | "archived-from-another-account"
                    ));
                    json!({"thread": {"id": format!("copy-of-{thread}")}})
                }
                "thread/unarchive" | "thread/archive" | "thread/unsubscribe" => json!({}),
                method => panic!("unexpected RPC method {method}"),
            };
            writeln!(output, "{}", json!({"id": request["id"], "result": result})).unwrap();
            output.flush().unwrap();
        }
    }
}
