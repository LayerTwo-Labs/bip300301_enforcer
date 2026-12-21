use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    future::Future,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};

use thiserror::Error;
use tokio::task::JoinHandle;

/// Credentials embedded in the esplora URL the harness hands the enforcer.
/// The mempool-electrs server ignores them; they are there so a leak of the
/// URL has something to leak.
pub const ESPLORA_USER: &str = "alice";
pub const ESPLORA_PASSWORD: &str = "hunter2";

/// Information about a failed test
#[derive(Clone, Debug)]
pub struct TestFailure {
    pub test_name: String,
    pub error_message: String,
    pub output_files: Vec<FileWithConfig>,
}

/// Global collector for test failures
#[derive(Clone, Debug, Default)]
pub struct TestFailureCollector {
    failures: Arc<parking_lot::Mutex<Vec<TestFailure>>>,
}

impl TestFailureCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a test failure to the collection
    pub fn add_failure(&self, failure: TestFailure) {
        let mut failures = self.failures.lock();
        failures.push(failure);
    }

    /// Get all collected failures
    pub fn get_failures(&self) -> Vec<TestFailure> {
        let failures = self.failures.lock();
        failures.clone()
    }

    /// Format and display all collected failures
    #[expect(clippy::print_stderr)]
    pub fn display_all_failures(&self) {
        let failures = self.get_failures();
        if failures.is_empty() {
            return;
        }

        eprintln!("\n{}", "=".repeat(80));
        eprintln!("TEST FAILURE SUMMARY ({} failed tests)", failures.len());
        eprintln!("{}", "=".repeat(80));

        for (i, failure) in failures.iter().enumerate() {
            eprintln!("\n[{}] Test: {}", i + 1, failure.test_name);
            eprintln!("Error: {}", failure.error_message);

            if !failure.output_files.is_empty() {
                let output = format_test_output_files(&failure.test_name, &failure.output_files);
                if !output.is_empty() {
                    eprintln!("{output}");
                }
            }

            if i < failures.len() - 1 {
                eprintln!("{}", "-".repeat(40));
            }
        }

        eprintln!("\n{}", "=".repeat(80));
        eprintln!("END OF FAILURE SUMMARY");
        eprintln!("{}", "=".repeat(80));
    }
}

/// Recorded as each test finishes.
#[derive(Clone, Debug)]
struct TestTiming {
    name: String,
    wall: Duration,
    /// CPU used by the harness and every process it spawned while the test
    /// ran. Only measured when tests run one at a time: concurrent tests
    /// share both, so it can't be split between them.
    cpu: Option<Duration>,
    passed: bool,
}

static TEST_TIMINGS: std::sync::LazyLock<parking_lot::Mutex<Vec<TestTiming>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(Vec::new()));

static MEASURE_TEST_CPU: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Measure per-test CPU. Only meaningful with a single test thread.
pub fn measure_test_cpu() {
    MEASURE_TEST_CPU.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// User + system CPU of this process and every child it has reaped.
#[cfg(unix)]
fn cpu_time_with_children() -> Duration {
    fn rusage(who: libc::c_int) -> Duration {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: `getrusage` only writes to the pointed-to struct, which is
        // zero-initialized and so valid even if the call fails.
        let usage = unsafe {
            libc::getrusage(who, usage.as_mut_ptr());
            usage.assume_init()
        };
        let timeval = |tv: libc::timeval| {
            Duration::from_secs(u64::try_from(tv.tv_sec).unwrap_or(0))
                + Duration::from_micros(u64::try_from(tv.tv_usec).unwrap_or(0))
        };
        timeval(usage.ru_utime) + timeval(usage.ru_stime)
    }
    rusage(libc::RUSAGE_SELF) + rusage(libc::RUSAGE_CHILDREN)
}

#[cfg(not(unix))]
fn cpu_time_with_children() -> Duration {
    Duration::ZERO
}

/// Wait for every harness child to be killed and reaped, so its CPU shows up
/// in [`cpu_time_with_children`]. Children are torn down by aborted tasks,
/// which the runtime gets to after the test itself has returned.
fn wait_for_children_reaped() {
    const TIMEOUT: Duration = Duration::from_secs(30);
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !live_children().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[expect(clippy::print_stderr)]
pub fn display_timing_summary(wall: Duration) {
    const SHOW_SLOWEST: usize = 3;
    let mut timings = TEST_TIMINGS.lock().clone();
    if timings.is_empty() {
        return;
    }
    wait_for_children_reaped();
    let cpu = cpu_time_with_children();

    timings.sort_by_key(|timing| std::cmp::Reverse(timing.wall));
    let total: Duration = timings.iter().map(|timing| timing.wall).sum();
    let wall_secs = wall.as_secs_f64();
    let parallelism = if wall_secs > 0.0 {
        total.as_secs_f64() / wall_secs
    } else {
        0.0
    };
    let n = timings.len();
    eprintln!(
        "\n{n} test{} in {wall_secs:.1}s wall · {:.1}s total test-time · {parallelism:.1}× parallel · {:.1}s cpu",
        if n == 1 { "" } else { "s" },
        total.as_secs_f64(),
        cpu.as_secs_f64(),
    );
    if n > 1 {
        eprintln!("slowest:");
        for timing in timings.iter().take(SHOW_SLOWEST) {
            eprintln!("  {:>6.1}s  {}", timing.wall.as_secs_f64(), timing.name);
        }
        if timings.iter().all(|timing| timing.cpu.is_some()) {
            timings.sort_by_key(|timing| std::cmp::Reverse(timing.cpu));
            eprintln!("most cpu:");
            for timing in timings.iter().take(SHOW_SLOWEST) {
                let cpu = timing.cpu.unwrap_or_default();
                eprintln!("  {:>6.1}s  {}", cpu.as_secs_f64(), timing.name);
            }
        }
    }
}

/// Write every test's timing as TSV: name, passed, wall seconds, and CPU
/// seconds (empty unless measured).
pub fn write_timings(path: &std::path::Path) -> std::io::Result<()> {
    use std::fmt::Write as _;
    let mut timings = TEST_TIMINGS.lock().clone();
    timings.sort_by(|a, b| a.name.cmp(&b.name));
    let mut tsv = String::from("name\tpassed\twall_s\tcpu_s\n");
    for timing in timings {
        let cpu = timing
            .cpu
            .map(|cpu| format!("{:.3}", cpu.as_secs_f64()))
            .unwrap_or_default();
        let _: std::fmt::Result = writeln!(
            tsv,
            "{}\t{}\t{:.3}\t{cpu}",
            timing.name,
            timing.passed,
            timing.wall.as_secs_f64(),
        );
    }
    std::fs::write(path, tsv)
}

#[derive(Debug, Error)]
#[error("Error resolving environment variable (`{key}`): {err:#}")]
pub struct VarError {
    key: String,
    err: dotenvy::Error,
}

impl VarError {
    pub fn new(key: impl std::fmt::Display, err: dotenvy::Error) -> Self {
        Self {
            key: key.to_string(),
            err,
        }
    }
}

/// Fetches the environment variable key from the current process
pub fn get_env_var<K, T>(key: K) -> Result<T, VarError>
where
    K: AsRef<OsStr>,
    T: From<String>,
{
    match dotenvy::var(&key) {
        Ok(var) => Ok(T::from(var)),
        Err(err) => Err(VarError::new(key.as_ref().to_string_lossy(), err)),
    }
}

pub fn get_env_var_or<K, T, D>(key: K, default: D) -> Result<T, VarError>
where
    K: AsRef<OsStr>,
    T: From<D> + From<String>,
{
    match get_env_var(&key) {
        Ok(val) => Ok(val),
        Err(VarError {
            err: dotenvy::Error::EnvVar(std::env::VarError::NotPresent),
            ..
        }) => Ok(T::from(default)),
        Err(err) => Err(err),
    }
}

mod private {
    pub trait Sealed {}
}

pub trait OnceLockExt: private::Sealed {
    type Value;

    fn get_or_try_init<E, F>(&self, f: F) -> Result<&Self::Value, E>
    where
        F: FnOnce() -> Result<Self::Value, E>;

    fn get_or_try_init_from_env<K>(&self, key: K) -> Result<&Self::Value, VarError>
    where
        K: AsRef<OsStr>,
        Self::Value: From<String>,
    {
        self.get_or_try_init(|| get_env_var(key))
    }

    fn get_or_try_init_from_env_or<K, D>(
        &self,
        key: K,
        default: D,
    ) -> Result<&Self::Value, VarError>
    where
        K: AsRef<OsStr>,
        Self::Value: From<D> + From<String>,
    {
        self.get_or_try_init(|| get_env_var_or(key, default))
    }
}

impl<T> private::Sealed for OnceLock<T> {}

impl<T> OnceLockExt for OnceLock<T> {
    type Value = T;

    fn get_or_try_init<E, F>(&self, f: F) -> Result<&Self::Value, E>
    where
        F: FnOnce() -> Result<Self::Value, E>,
    {
        // TODO: use [`OnceLock::get_or_try_init`] once stabilized
        // see https://github.com/rust-lang/rust/issues/109737
        if let Some(res) = self.get() {
            Ok(res)
        } else {
            let value = f()?;
            let res = self.get_or_init(|| value);
            Ok(res)
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct BinPaths {
    bitcoind: OnceLock<PathBuf>,
    bitcoind_unpatched: OnceLock<PathBuf>,
    bip300301_enforcer: OnceLock<PathBuf>,
    electrs: OnceLock<PathBuf>,
}

impl BinPaths {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bitcoind(&self) -> Result<&PathBuf, VarError> {
        self.bitcoind.get_or_try_init_from_env("BITCOIND")
    }

    pub fn bitcoind_unpatched(&self) -> Result<&PathBuf, VarError> {
        self.bitcoind_unpatched
            .get_or_try_init_from_env("BITCOIND_UNPATCHED")
    }

    pub fn bip300301_enforcer(&self) -> Result<&PathBuf, VarError> {
        self.bip300301_enforcer
            .get_or_try_init_from_env_or("BIP300301_ENFORCER", "./target/debug/bip300301_enforcer")
    }

    pub fn electrs(&self) -> Result<&PathBuf, VarError> {
        self.electrs.get_or_try_init_from_env("ELECTRS")
    }
}

/// Configuration for individual file dumping behavior
#[derive(Clone, Debug)]
pub struct FileDumpConfig {
    /// Number of lines to show from the end of large files (default: 100)
    pub lines: usize,
    /// Whether to show this file on test failure (default: true)
    pub show_on_failure: bool,
    /// Optional label for the file
    pub label: Option<String>,
}

impl Default for FileDumpConfig {
    fn default() -> Self {
        Self {
            lines: 10,
            show_on_failure: true,
            label: None,
        }
    }
}

impl FileDumpConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_lines(mut self, lines: usize) -> Self {
        self.lines = lines;
        self
    }

    pub fn with_label<S: Into<String>>(mut self, label: S) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn hide_on_failure(mut self) -> Self {
        self.show_on_failure = false;
        self
    }
}

/// A file with its associated dump configuration
#[derive(Clone, Debug)]
pub struct FileWithConfig {
    pub path: PathBuf,
    pub config: FileDumpConfig,
}

/// Registry to track stdout/stderr files for active tests
#[derive(Clone, Debug, Default)]
pub struct TestFileRegistry {
    inner: Arc<parking_lot::Mutex<HashMap<String, Vec<FileWithConfig>>>>,
}

impl TestFileRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a single file with its configuration for a test
    pub fn register_file<P: Into<PathBuf>>(
        &self,
        test_name: &str,
        path: P,
        config: FileDumpConfig,
    ) {
        let mut registry = self.inner.lock();
        let file_with_config = FileWithConfig {
            path: path.into(),
            config,
        };
        registry
            .entry(test_name.to_string())
            .or_default()
            .push(file_with_config);
    }

    /// Get all registered files with their configurations for a test
    fn get_files(&self, test_name: &str) -> Vec<FileWithConfig> {
        let registry = self.inner.lock();
        registry.get(test_name).cloned().unwrap_or_default()
    }
}

pub struct AsyncTrial<Fut> {
    name: String,
    /// `None` for tests that run on more than one network, or pick their own.
    network: Option<crate::setup::Network>,
    test: Fut,
    file_registry: TestFileRegistry,
    failure_collector: TestFailureCollector,
}

impl<Fut> AsyncTrial<Fut> {
    pub fn new<Name>(
        name: Name,
        test: Fut,
        file_registry: TestFileRegistry,
        failure_collector: TestFailureCollector,
    ) -> Self
    where
        Name: AsRef<str>,
    {
        Self {
            name: name.as_ref().to_owned(),
            network: None,
            test,
            file_registry,
            failure_collector,
        }
    }

    pub fn with_network(self, network: crate::setup::Network) -> Self {
        Self {
            network: Some(network),
            ..self
        }
    }

    pub fn network(&self) -> Option<crate::setup::Network> {
        self.network
    }

    // Run the trial on the provided runtime
    pub fn run_blocking<Err>(self, rt_handle: tokio::runtime::Handle) -> libtest_mimic::Trial
    where
        libtest_mimic::Failed: From<Err>,
        Fut: Future<Output = Result<(), Err>> + Send + 'static,
        Err: std::fmt::Display,
    {
        /// Global per-test cap
        const TEST_TIMEOUT: Duration = Duration::from_secs(20 * 60);

        let test_name = self.name.clone();
        let report_name = self.name.clone();
        let file_registry = self.file_registry;
        let failure_collector = self.failure_collector;

        libtest_mimic::Trial::test(self.name, move || {
            let measure_cpu = MEASURE_TEST_CPU.load(std::sync::atomic::Ordering::Relaxed);
            let cpu_before = measure_cpu.then(cpu_time_with_children);
            let started = std::time::Instant::now();
            // Use a dedicated thread to avoid nested runtime issues
            let result = std::thread::spawn(move || {
                rt_handle.block_on(async {
                    let record_failure = |error_message: String| {
                        failure_collector.add_failure(TestFailure {
                            test_name: test_name.clone(),
                            error_message,
                            output_files: file_registry.get_files(&test_name),
                        });
                    };
                    match tokio::time::timeout(TEST_TIMEOUT, self.test).await {
                        Ok(result) => {
                            if let Err(err) = &result {
                                // Alternate Display gives anyhow's chained
                                // "top: cause: root" form without a backtrace.
                                record_failure(format!("{err:#}"));
                            }
                            result.map_err(libtest_mimic::Failed::from)
                        }
                        Err(_elapsed) => {
                            let error_message =
                                format!("test `{test_name}` timed out after {TEST_TIMEOUT:?}");
                            record_failure(error_message.clone());
                            Err(error_message.into())
                        }
                    }
                })
            })
            .join()
            .unwrap();
            let wall = started.elapsed();
            let cpu = cpu_before.map(|cpu_before| {
                wait_for_children_reaped();
                cpu_time_with_children().saturating_sub(cpu_before)
            });
            TEST_TIMINGS.lock().push(TestTiming {
                name: report_name,
                wall,
                cpu,
                passed: result.is_ok(),
            });
            result
        })
    }
}

/// Read file contents with optional tail functionality for large files
pub fn read_file_with_tail(
    path: &std::path::Path,
    config: &FileDumpConfig,
) -> Result<String, std::io::Error> {
    // Read last N lines
    let content = std::fs::read_to_string(path)?;
    let lines: Vec<&str> = content.lines().collect();

    if lines.len() <= config.lines {
        Ok(content)
    } else {
        let tail_start = lines.len() - config.lines;
        let tail_content = lines[tail_start..].join("\n");
        Ok(format!(
            "... [showing last {} lines of {} total lines] ...\n{}",
            config.lines,
            lines.len(),
            tail_content
        ))
    }
}

/// Format and display stdout/stderr files for a test
pub fn format_test_output_files(test_name: &str, files: &[FileWithConfig]) -> String {
    if files.is_empty() {
        return String::new();
    }

    let mut output = format!("\n=== Test '{test_name}' Output Files ===");

    for file in files {
        // Skip files that are configured to be hidden
        if !file.config.show_on_failure {
            continue;
        }

        let mut file_with_config_label = file.path.display().to_string();

        if let Some(label) = &file.config.label {
            file_with_config_label = format!("{label} ({file_with_config_label})");
        }

        match read_file_with_tail(&file.path, &file.config) {
            Ok(content) if !content.trim().is_empty() => {
                // Only show the label if the content is not empty
                output.push_str(&format!("\n--- {file_with_config_label} ---\n"));

                output.push_str(&content);
                if !content.ends_with('\n') {
                    output.push('\n');
                }

                // Include the label in the end marker as well!
                output.push_str(&format!("--- End {file_with_config_label} ---\n"));
            }
            Ok(_) => {}
            Err(err) => {
                output.push_str(&format!(
                    "Error reading file `{path}`: {err}\n",
                    path = file.path.display()
                ));
            }
        }
    }

    output
}

/// PIDs of harness-spawned processes that are still running.
///
/// [`ChildPidGuard`] handles every path where a destructor runs, but Rust runs no
/// destructors on SIGINT or SIGTERM — so a Ctrl-C'd or `timeout`-killed run
/// leaves bitcoind, electrs and the enforcer reparented and alive. They hold
/// the harness's fixed port range indefinitely, and the next run's tests then
/// stall at startup until they hit the per-test timeout, which looks like a
/// mystery flake rather than a port conflict. Orphans surviving nine days were
/// observed before this registry existed.
///
/// Best-effort by nature: a PID can already be gone by the time we signal it,
/// which is harmless, and the guard removes entries as children exit so the
/// window for PID reuse stays small.
pub static LIVE_CHILDREN: std::sync::Mutex<std::collections::BTreeSet<u32>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn live_children() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<u32>> {
    // A panicking test must not disable cleanup for the rest of the run.
    LIVE_CHILDREN.lock().unwrap_or_else(|err| err.into_inner())
}

/// Kills and reaps its child however the spawning future ends — returned,
/// cancelled, or unwound — and removes it from [`LIVE_CHILDREN`].
///
/// Reaping here rather than leaving it to tokio's orphan queue, which only
/// gets to it on a later `SIGCHLD`, is what lets a test's CPU time be read as
/// soon as its children are gone.
struct ChildPidGuard {
    pid: u32,
    reaped: bool,
}

impl Drop for ChildPidGuard {
    fn drop(&mut self) {
        if !self.reaped {
            kill_and_reap(self.pid);
        }
        live_children().remove(&self.pid);
    }
}

#[cfg(unix)]
fn kill_and_reap(pid: u32) {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return;
    };
    let mut status = 0;
    // SAFETY: plain syscalls on a child we own and have not reaped,
    // so the PID cannot have been reused.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, &mut status, 0);
    }
}

#[cfg(not(unix))]
fn kill_and_reap(_pid: u32) {}

/// SIGKILL every child the harness still has running.
///
/// Called from the signal handler, where there is no runtime left to await on,
/// so this is deliberately synchronous and ignores every error.
pub fn kill_live_children() -> usize {
    let pids: Vec<u32> = live_children().iter().copied().collect();
    for pid in &pids {
        drop(
            std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status(),
        );
    }
    pids.len()
}

/// Wrapper around `JoinHandle` that aborts the task on drop
#[derive(Debug)]
#[repr(transparent)]
pub struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> AbortOnDrop<T> {
    // TODO: is this OK? Claude dreamed it up!
    pub fn into_inner(self) -> JoinHandle<T> {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: We wrapped self in ManuallyDrop, so Drop won't run
        unsafe { std::ptr::read(&this.0) }
    }
}

impl<T> std::ops::Deref for AbortOnDrop<T> {
    type Target = JoinHandle<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort()
    }
}

impl<T> From<JoinHandle<T>> for AbortOnDrop<T> {
    fn from(task: JoinHandle<T>) -> Self {
        Self(task)
    }
}

/// A writable handle to `path`, appending to what is already there. Reopened
/// whenever a process is respawned into the same directory, where this
/// previously opened read-only and silently dropped the new process's output.
fn open_file_or_create_new(path: &std::path::Path) -> Result<std::fs::File, std::io::Error> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// Run command with args, dumping stderr/stdout to `dir` on exit
pub fn await_command_with_args<Cmd, Env, Arg, Envs, Args>(
    dir: &std::path::Path,
    command: Cmd,
    envs: Envs,
    args: Args,
) -> impl Future<Output = anyhow::Error> + 'static
where
    Cmd: AsRef<OsStr>,
    Arg: AsRef<OsStr>,
    Env: AsRef<OsStr>,
    Envs: IntoIterator<Item = (Env, Env)>,
    Args: IntoIterator<Item = Arg>,
{
    let mut cmd = tokio::process::Command::new(command.as_ref());
    cmd.envs(envs);
    cmd.args(args);
    let command: String = command.as_ref().to_string_lossy().to_string();
    let stderr_fp = dir.join("stderr.txt");
    let stdout_fp = dir.join("stdout.txt");
    async move {
        let stderr_file = match open_file_or_create_new(&stderr_fp) {
            Ok(stderr_file) => stderr_file,
            Err(err) => {
                let err = anyhow::Error::from(err);
                return anyhow::anyhow!(
                    "error creating stderr file for command `{command}`: `{err:#}`"
                );
            }
        };
        cmd.stderr(std::process::Stdio::from(stderr_file));
        let stdout_file = match open_file_or_create_new(&stdout_fp) {
            Ok(stdout_file) => stdout_file,
            Err(err) => {
                let err = anyhow::Error::from(err);
                return anyhow::anyhow!(
                    "error creating stdout file for command `{command}`: `{err:#}`"
                );
            }
        };
        cmd.stdout(std::process::Stdio::from(stdout_file));
        tracing::debug!(
            stdout_file = stdout_fp.to_string_lossy().to_string(),
            stderr_file = stderr_fp.to_string_lossy().to_string(),
            "Running command: {cmd:?}",
        );
        let mut cmd = match cmd.spawn() {
            Ok(cmd) => cmd,
            Err(err) => {
                let err = anyhow::Error::from(err);
                return anyhow::anyhow!("Spawning command {command} failed: `{err:#}`");
            }
        };
        // Held for as long as this future owns the child, so a signal handler
        // can reach it. Dropped with the future on every path where a
        // destructor runs: normal exit, task abort, and the per-test timeout.
        let mut pid_guard = cmd.id().map(|pid| {
            live_children().insert(pid);
            ChildPidGuard { pid, reaped: false }
        });

        tracing::debug!("Waiting for `{command}` to finish");
        let exit_status = match cmd.wait().await {
            Ok(exit_status) => {
                if let Some(pid_guard) = pid_guard.as_mut() {
                    pid_guard.reaped = true;
                }
                exit_status
            }
            Err(err) => {
                let err = anyhow::Error::from(err);
                return anyhow::anyhow!("Command {command} failed: `{err:#}`",);
            }
        };
        tracing::error!(
            message = format!(
                "Command `{command}` exited with status `{}`!",
                exit_status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or("unknown".to_owned())
            ),
            stdout_file = stdout_fp.to_string_lossy().to_string(),
            stderr_file = stderr_fp.to_string_lossy().to_string(),
        );

        let mut msg = format!("Command `{command}` finished: `{exit_status}`");

        if let Ok(stderr) = std::fs::read_to_string(stderr_fp).map(|s| s.trim().to_owned())
            && !stderr.is_empty()
        {
            msg.push_str(&format!("\nStderr:\n{stderr}"));
        }
        anyhow::anyhow!(msg)
    }
}

/// Spawn a task that awaits command with args,
/// dumping stderr/stdout to `dir` on exit, and handling errors via the
/// provided function.
pub fn spawn_command_with_args<Cmd, Env, Arg, Envs, Args, F>(
    dir: &std::path::Path,
    command: Cmd,
    envs: Envs,
    args: Args,
    err_handler: F,
) -> AbortOnDrop<()>
where
    Cmd: AsRef<OsStr>,
    Arg: AsRef<OsStr>,
    Env: AsRef<OsStr>,
    Envs: IntoIterator<Item = (Env, Env)>,
    Args: IntoIterator<Item = Arg>,
    F: FnOnce(anyhow::Error) + Send + 'static,
{
    let fut = await_command_with_args(dir, command, envs, args);
    tokio::task::spawn(async {
        use tracing::Instrument as _;
        let err = fut.in_current_span().await;
        tracing::error!("Command failed with error: {err:#}");
        err_handler(err)
    })
    .into()
}

#[derive(Debug, Error)]
pub enum GrindError {
    #[error("exhausted the nonce space without meeting the target")]
    Exhausted,
    #[error(transparent)]
    Join(#[from] tokio::task::JoinError),
}

/// [`bip300301_enforcer_lib::mining::grind`], off the async runtime.
pub async fn grind(header: bitcoin::block::Header) -> Result<bitcoin::block::Header, GrindError> {
    tokio::task::spawn_blocking(move || bip300301_enforcer_lib::mining::grind(header))
        .await?
        .ok_or(GrindError::Exhausted)
}

/// JSON-RPC client for a harness bitcoind, from [`Bitcoind::rpc_client`].
pub type BitcoindClient = jsonrpsee::http_client::HttpClient;

#[derive(Clone, Debug)]
pub struct Bitcoind {
    pub path: PathBuf,
    pub data_dir: PathBuf,
    pub listen_port: u16,
    pub network: bitcoin::Network,
    // Ports to listen on tor network, and control tor.
    // If set to None, listening on tor is disabled
    pub onion_ports: Option<(u16, u16)>,
    pub rpc_user: String,
    pub rpc_pass: String,
    pub rpc_port: u16,
    pub rpc_host: String,
    pub signet_challenge: Option<bitcoin::ScriptBuf>,
    pub txindex: bool,
    pub zmq_sequence_port: u16,
}

impl Bitcoind {
    /// JSON-RPC client for this node. Wallet calls go to the node's endpoint
    /// rather than a `/wallet/<name>` one: harness nodes load at most one
    /// wallet, and Bitcoin Core routes to it.
    pub fn rpc_client(&self) -> anyhow::Result<BitcoindClient> {
        let conf = bip300301_enforcer_lib::cli::NodeRpcConfig {
            addr: std::net::SocketAddr::new(self.rpc_host.parse()?, self.rpc_port),
            cookie_path: None,
            user: Some(self.rpc_user.clone()),
            pass: Some(bip300301_enforcer_lib::cli::SecretString::new(
                self.rpc_pass.clone(),
            )),
        };
        Ok(bip300301_enforcer_lib::rpc_client::create_client(&conf)?)
    }

    #[must_use]
    pub fn spawn_command_with_args<Env, Arg, Envs, Args, F>(
        &self,
        envs: Envs,
        args: Args,
        err_handler: F,
    ) -> AbortOnDrop<()>
    where
        Arg: AsRef<OsStr>,
        Env: AsRef<OsStr>,
        Envs: IntoIterator<Item = (Env, Env)>,
        Args: IntoIterator<Item = Arg>,
        F: FnOnce(anyhow::Error) + Send + 'static,
    {
        let mut default_args = vec![
            // Skip wallet sqlite fsyncs; they otherwise dominate wallet-heavy
            // test runtime. Only unsafe on OS crash/power loss, which never
            // matters for throwaway test datadirs.
            "-unsafesqlitesync=1".to_owned(),
            // `createwallet` otherwise pre-derives 1000 keys for each of its 8
            // descriptors, which is nearly all of its cost. Addresses are
            // still derived on demand.
            "-keypool=1".to_owned(),
            // Leave IBD regardless of how old the tip is. A restored signet
            // chain is as old as the cache it was mined into, so past the
            // 24h default bitcoind stays in IBD forever -- nothing mines into
            // it before startup -- and electrs refuses to serve until it's
            // out. Sync progress is never a question for a test chain anyway.
            "-maxtipage=2000000000".to_owned(),
            // Relay transactions between harness nodes immediately: `noban`
            // peers skip the random delay Core puts on tx announcements, which
            // otherwise costs seconds per hop. `in,out` because `-whitelist`
            // alone only covers inbound connections. `noban` also exempts
            // peers from misbehaviour disconnects, so a test of banning
            // between two harness nodes would need to opt out.
            "-whitelist=in,out,noban@127.0.0.1".to_owned(),
            format!("-chain={}", self.network.to_core_arg()),
            format!("-datadir={}", self.data_dir.display()),
            format!("-bind=127.0.0.1:{}", self.listen_port),
            format!("-rpcuser={}", self.rpc_user),
            format!("-rpcpassword={}", self.rpc_pass),
            format!("-rpcport={}", self.rpc_port),
            "-rest".to_owned(), // needed for batch requesting block headers
            "-server".to_owned(),
            format!("-zmqpubsequence=tcp://127.0.0.1:{}", self.zmq_sequence_port),
        ];
        match self.onion_ports {
            Some((listen_port, control_port)) => {
                default_args.push(format!("-bind=127.0.0.1:{listen_port}=onion"));
                default_args.push(format!("-torcontrol=127.0.0.1:{control_port}"));
            }
            None => {
                default_args.push("-listenonion=0".to_owned());
            }
        }
        if self.txindex {
            default_args.push("-txindex".to_owned());
        }
        if let (bitcoin::Network::Signet, Some(signet_challenge)) =
            (self.network, &self.signet_challenge)
        {
            let signet_challenge = hex::encode(signet_challenge.as_bytes());
            default_args.push(format!("-signetchallenge={signet_challenge}"))
        }
        let args = default_args
            .into_iter()
            .map(OsString::from)
            .chain(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        spawn_command_with_args(&self.data_dir, self.path.clone(), envs, args, err_handler)
    }
}

#[derive(Clone, Debug)]
pub struct Electrs {
    pub path: PathBuf,
    pub db_dir: PathBuf,
    pub daemon_dir: PathBuf,
    pub auth: (String, String), // username + password
    pub daemon_rpc_port: u16,
    pub electrum_rpc_port: u16,
    pub electrum_http_port: u16,
    pub monitoring_port: u16,
    pub network: bitcoin::Network,
    pub signet_magic: Option<bitcoin::p2p::Magic>,
}

impl Electrs {
    pub fn spawn_command_with_args<Env, Arg, Envs, Args, F>(
        &self,
        envs: Envs,
        args: Args,
        err_handler: F,
    ) -> AbortOnDrop<()>
    where
        Arg: AsRef<OsStr>,
        Env: AsRef<OsStr>,
        Envs: IntoIterator<Item = (Env, Env)>,
        Args: IntoIterator<Item = Arg>,
        F: FnOnce(anyhow::Error) + Send + 'static,
    {
        let mut default_args = vec![
            "-vv".to_owned(), // add more v's for even more verbosity
            format!("--db-dir={}", &self.db_dir.display()),
            format!("--daemon-dir={}", &self.daemon_dir.display()),
            format!("--daemon-rpc-addr=127.0.0.1:{}", self.daemon_rpc_port),
            format!("--electrum-rpc-addr=127.0.0.1:{}", self.electrum_rpc_port),
            format!("--http-addr=127.0.0.1:{}", self.electrum_http_port),
            format!("--monitoring-addr=127.0.0.1:{}", self.monitoring_port),
            format!("--network={}", self.network.to_core_arg()),
            format!("--cookie={}:{}", self.auth.0, self.auth.1),
            "--jsonrpc-import".to_owned(),
        ];
        if let Some(signet_magic) = self.signet_magic {
            default_args.push("--magic".to_owned());
            default_args.push(hex::encode(signet_magic));
        }
        let args = default_args
            .into_iter()
            .map(OsString::from)
            .chain(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        spawn_command_with_args(&self.db_dir, self.path.clone(), envs, args, err_handler)
    }
}

#[derive(Clone, Debug)]
pub struct Enforcer {
    pub path: PathBuf,
    pub data_dir: PathBuf,
    pub enable_mempool: bool,
    pub enable_wallet: bool,
    /// Serve `getblocktemplate` without a wallet. Requires `coinbase_recipient`.
    pub enable_block_template_server: bool,
    /// Recipient of the block reward in served block templates.
    pub coinbase_recipient: Option<String>,
    pub node_blocks_dir: Option<PathBuf>,
    /// Seed the initial mempool sync from the node's `mempool.dat`.
    pub node_mempool_dat: Option<PathBuf>,
    pub node_rpc_user: String,
    pub node_rpc_pass: String,
    pub node_rpc_port: u16,
    pub node_zmq_sequence_port: u16,
    pub serve_grpc_port: u16,
    pub serve_rpc_port: u16,
    pub wallet_electrum_rpc_port: u16,
    pub wallet_electrum_http_port: u16,
}

impl Enforcer {
    #[must_use]
    pub fn spawn_command_with_args<Env, Arg, Envs, Args, F>(
        &self,
        envs: Envs,
        args: Args,
        err_handler: F,
    ) -> AbortOnDrop<()>
    where
        Arg: AsRef<OsStr>,
        Env: AsRef<OsStr>,
        Envs: IntoIterator<Item = (Env, Env)>,
        Args: IntoIterator<Item = Arg>,
        F: FnOnce(anyhow::Error) + Send + 'static,
    {
        let args = self.command_args(args);
        spawn_command_with_args(&self.data_dir, self.path.clone(), envs, args, err_handler)
    }

    /// The full argument list [`Self::spawn_command_with_args`] runs the
    /// enforcer with, for tests that need to own the child process.
    pub fn command_args<Arg, Args>(&self, args: Args) -> Vec<OsString>
    where
        Arg: AsRef<OsStr>,
        Args: IntoIterator<Item = Arg>,
    {
        let mut default_args = vec![
            format!("--data-dir={}", self.data_dir.display()),
            format!("--node-rpc-addr=127.0.0.1:{}", self.node_rpc_port),
            format!("--node-rpc-user={}", self.node_rpc_user),
            format!("--node-rpc-pass={}", self.node_rpc_pass),
            "--log-level=trace".to_owned(),
            format!("--serve-grpc-addr=127.0.0.1:{}", self.serve_grpc_port),
            format!("--serve-rpc-addr=127.0.0.1:{}", self.serve_rpc_port),
        ];

        if let Some(node_blocks_dir) = &self.node_blocks_dir {
            default_args.push(format!("--node-blocks-dir={}", node_blocks_dir.display()));
        }

        if let Some(node_mempool_dat) = &self.node_mempool_dat {
            default_args.push(format!("--node-mempool-dat={}", node_mempool_dat.display()));
        }

        if self.enable_wallet {
            default_args.extend(vec![
                "--enable-wallet".to_owned(),
                "--wallet-auto-create".to_owned(),
                "--wallet-electrum-host=127.0.0.1".to_owned(),
                format!("--wallet-electrum-port={}", self.wallet_electrum_rpc_port),
                format!(
                    "--wallet-esplora-url=http://{ESPLORA_USER}:{ESPLORA_PASSWORD}@127.0.0.1:{}",
                    self.wallet_electrum_http_port
                ),
                "--wallet-skip-periodic-sync".to_owned(),
            ]);
        }

        if self.enable_mempool {
            default_args.push("--enable-mempool".to_owned());
        }

        if self.enable_block_template_server {
            default_args.push("--enable-block-template-server".to_owned());
        }

        if let Some(coinbase_recipient) = &self.coinbase_recipient {
            default_args.push(format!("--coinbase-recipient={coinbase_recipient}"));
        }

        let args: Vec<OsString> = args
            .into_iter()
            .map(|arg| arg.as_ref().to_owned())
            .collect();
        let names_fork = args
            .iter()
            .any(|arg| arg.to_string_lossy().starts_with("--fork"));
        if !names_fork && let Some(fork) = crate::setup::bitcoind_fork() {
            default_args.push(format!("--fork={fork}"));
        }

        default_args
            .into_iter()
            .map(OsString::from)
            .chain(args)
            .collect()
    }
}

/// The block template from a template-mode `getblocktemplate` response.
///
/// BIP22/BIP23 overload the result by request mode, so the response is a
/// union. A proposal verdict here would mean the server dispatched on a mode
/// the caller did not ask for.
pub fn expect_block_template(
    response: cusf_enforcer_mempool::server::BlockTemplateResponse,
) -> anyhow::Result<bitcoin_jsonrpsee::client::BlockTemplate> {
    response
        .into_template()
        .map(|template| *template)
        .ok_or_else(|| anyhow::anyhow!("expected a block template, got a BIP23 proposal verdict"))
}

/// Everything the enforcer wrote: captured stdout/stderr and the rolling logs
/// under `enforcer_dir`.
pub fn enforcer_output(enforcer_dir: &std::path::Path) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let mut paths = vec![
        enforcer_dir.join("stdout.txt"),
        enforcer_dir.join("stderr.txt"),
    ];
    if enforcer_dir.is_dir() {
        let fallback_log_dir = crate::setup::enforcer_fallback_log_dir(enforcer_dir);
        let log_dirs = crate::setup::enforcer_log_dirs(enforcer_dir)?;
        for log_dir in log_dirs
            .into_iter()
            .chain(fallback_log_dir.is_dir().then_some(fallback_log_dir))
        {
            for entry in std::fs::read_dir(&log_dir)? {
                let path = entry?.path();
                if path.is_file() {
                    paths.push(path);
                }
            }
        }
    }

    let mut out = Vec::new();
    for path in paths {
        match std::fs::read_to_string(&path) {
            Ok(contents) => out.push((path, contents)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(anyhow::anyhow!("reading {}: {err}", path.display())),
        }
    }
    anyhow::ensure!(!out.is_empty(), "the enforcer wrote no output to scan");
    Ok(out)
}

/// Fail if `needle` appears in any of `files`, without printing the line: it
/// holds the secret.
pub fn assert_absent(files: &[(PathBuf, String)], needle: &str, what: &str) -> anyhow::Result<()> {
    for (path, contents) in files {
        if let Some(line) = contents.lines().find(|line| line.contains(needle)) {
            let position = line.find(needle).unwrap_or(0);
            anyhow::bail!(
                "{what} leaked into {} at character {position} of a {} line starting `{}`",
                path.display(),
                line.len(),
                line.chars().take(60).collect::<String>(),
            );
        }
    }
    Ok(())
}
