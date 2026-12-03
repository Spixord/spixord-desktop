use anyhow::Context;
use integration_protocol::ProtocolError;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use tokio::{fs, process::Command, sync::Semaphore, time::timeout};
use uuid::Uuid;

const MAX_CONCURRENT_JOBS: usize = 2;
const STDERR_TAIL_CHARS: usize = 2000;
const JOB_HISTORY: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Done,
    Failed,
    /// The request was dropped: Artemis disconnected or the user signed out.
    Cancelled,
}

/// What the UI shows for one job. Tools report no progress, so state and time are all there is.
#[derive(Debug, Clone)]
pub struct JobView {
    pub tool: String,
    pub input_bytes: usize,
    pub state: JobState,
    /// When it was queued; reset to when it started running.
    pub started: Instant,
    pub finished: Option<Instant>,
    pub error: Option<String>,
    id: u64,
}

impl JobView {
    pub fn is_active(&self) -> bool {
        matches!(self.state, JobState::Queued | JobState::Running)
    }
}

/// One externally executable tool. Declared in tools.json, never supplied by clients.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolSpec {
    pub id: String,
    pub program: PathBuf,
    /// argv template. `{in}` and `{out}` expand to files inside the job directory.
    pub args: Vec<String>,
    pub input_name: String,
    pub output_name: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_timeout_secs() -> u64 {
    300
}

#[derive(Deserialize)]
struct ToolsFile {
    tools: Vec<ToolSpec>,
}

pub struct JobOutput {
    pub info: Value,
    pub body: Vec<u8>,
}

pub struct ToolRegistry {
    tools: HashMap<String, ToolSpec>,
    work_dir: PathBuf,
    permits: Semaphore,
    jobs: watch::Sender<Vec<JobView>>,
    next_job: AtomicU64,
}

/// Marks the job cancelled if its request future is dropped before finishing.
struct JobGuard<'a> {
    registry: &'a ToolRegistry,
    id: u64,
    finished: bool,
}

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.registry.update(self.id, |job| {
                job.state = JobState::Cancelled;
                job.finished = Some(Instant::now());
            });
        }
    }
}

fn fail(code: &str, message: impl ToString) -> ProtocolError {
    ProtocolError {
        code: code.to_owned(),
        message: message.to_string(),
    }
}

fn tail(bytes: &[u8], max_chars: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let skip = text.chars().count().saturating_sub(max_chars);
    text.chars().skip(skip).collect()
}

impl ToolRegistry {
    /// A missing file or missing program is not fatal: the tool is simply not advertised.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let work_dir = std::env::temp_dir().join("spixord-jobs");
        let _ = std::fs::remove_dir_all(&work_dir); // stale jobs from a crashed run
        std::fs::create_dir_all(&work_dir).context("creating job work dir")?;

        let mut tools = HashMap::new();

        if path.is_file() {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            let file: ToolsFile = serde_json::from_str(&text).context("invalid tools file")?;
            let base = path.parent().unwrap_or(Path::new("."));

            for mut tool in file.tools {
                let program = if tool.program.is_relative() {
                    base.join(&tool.program)
                } else {
                    tool.program.clone()
                };

                match program.canonicalize() {
                    Ok(resolved) if resolved.is_file() => {
                        tool.program = resolved;
                        tools.insert(tool.id.clone(), tool);
                    }
                    _ => eprintln!(
                        "Tool '{}' skipped: {} not found",
                        tool.id,
                        program.display()
                    ),
                }
            }
        } else {
            eprintln!("No tools file at {}; job.run has no tools", path.display());
        }

        Ok(Self {
            tools,
            work_dir,
            permits: Semaphore::new(MAX_CONCURRENT_JOBS),
            jobs: watch::Sender::new(Vec::new()),
            next_job: AtomicU64::new(1),
        })
    }

    /// Recent jobs, oldest first. Notifies on every state change.
    pub fn jobs(&self) -> watch::Receiver<Vec<JobView>> {
        self.jobs.subscribe()
    }

    fn update(&self, id: u64, change: impl FnOnce(&mut JobView)) {
        self.jobs.send_modify(|jobs| {
            if let Some(job) = jobs.iter_mut().find(|job| job.id == id) {
                change(job);
            }
        });
    }

    pub fn capabilities(&self) -> Vec<String> {
        let mut caps: Vec<String> = self.tools.keys().map(|id| format!("tool:{id}")).collect();
        caps.sort();
        caps
    }

    pub async fn run(&self, tool_id: &str, input: &[u8]) -> Result<JobOutput, ProtocolError> {
        let tool = self
            .tools
            .get(tool_id)
            .ok_or_else(|| fail("unknown_tool", format!("Unknown tool: {tool_id}")))?;

        let id = self.next_job.fetch_add(1, Ordering::Relaxed);
        self.jobs.send_modify(|jobs| {
            jobs.push(JobView {
                tool: tool_id.to_owned(),
                input_bytes: input.len(),
                state: JobState::Queued,
                started: Instant::now(),
                finished: None,
                error: None,
                id,
            });
            while jobs.len() > JOB_HISTORY {
                match jobs.iter().position(|job| !job.is_active()) {
                    Some(oldest) => jobs.remove(oldest),
                    None => break,
                };
            }
        });
        let mut guard = JobGuard {
            registry: self,
            id,
            finished: false,
        };

        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| fail("internal", e))?;

        self.update(id, |job| {
            job.state = JobState::Running;
            job.started = Instant::now();
        });

        let dir = self.work_dir.join(Uuid::new_v4().simple().to_string());
        let result = match fs::create_dir_all(&dir).await {
            Ok(()) => Self::execute(tool, &dir, input).await,
            Err(e) => Err(fail("io_error", e)),
        };
        let _ = fs::remove_dir_all(&dir).await;

        guard.finished = true;
        self.update(id, |job| {
            job.finished = Some(Instant::now());
            match &result {
                Ok(_) => job.state = JobState::Done,
                Err(error) => {
                    job.state = JobState::Failed;
                    job.error = Some(error.message.clone());
                }
            }
        });
        result
    }

    async fn execute(
        tool: &ToolSpec,
        dir: &Path,
        input: &[u8],
    ) -> Result<JobOutput, ProtocolError> {
        let in_path = dir.join(&tool.input_name);
        let out_path = dir.join(&tool.output_name);

        fs::write(&in_path, input)
            .await
            .map_err(|e| fail("io_error", e))?;

        let args = tool.args.iter().map(|arg| {
            arg.replace("{in}", &in_path.to_string_lossy())
                .replace("{out}", &out_path.to_string_lossy())
        });

        let started = Instant::now();

        // No shell: argv only. Dropping the future (timeout, disconnect) kills the child.
        let mut command = Command::new(&tool.program);
        command
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // CREATE_NO_WINDOW: a GUI app would otherwise flash a console per job.
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);

        let child = command.spawn().map_err(|e| fail("spawn_failed", e))?;

        let output = timeout(
            Duration::from_secs(tool.timeout_secs),
            child.wait_with_output(),
        )
        .await
        .map_err(|_| fail("tool_timeout", format!("{} timed out", tool.id)))?
        .map_err(|e| fail("io_error", e))?;

        let stderr = tail(&output.stderr, STDERR_TAIL_CHARS);

        if !output.status.success() {
            return Err(fail(
                "tool_failed",
                format!("{} exited with {}: {}", tool.id, output.status, stderr),
            ));
        }

        let body = fs::read(&out_path)
            .await
            .map_err(|e| fail("missing_output", e))?;

        Ok(JobOutput {
            info: json!({
                "duration_ms": started.elapsed().as_millis() as u64,
                "output_bytes": body.len(),
                "stderr": stderr,
            }),
            body,
        })
    }
}
