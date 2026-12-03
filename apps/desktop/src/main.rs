#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Context;
use integration_runtime::jobs::{JobState, JobView};
use integration_runtime::{auth::AuthClient, config::RuntimeConfig, jobs::ToolRegistry, server};
use slint::{ComponentHandle, ModelRc, VecModel, Weak};
use std::time::Instant;
use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};
use tokio::sync::watch;
use tokio::{task::JoinHandle, time::sleep};

slint::include_modules!();

const AUTH_RETRY: Duration = Duration::from_secs(10);

fn main() -> anyhow::Result<()> {
    let tokio = tokio::runtime::Runtime::new()?;
    let _guard = tokio.enter(); // lets UI callbacks call tokio::spawn

    let window = AppWindow::new()?;
    window.set_version(env!("CARGO_PKG_VERSION").into());

    let mut show_now = !std::env::args().any(|arg| arg == "--background");
    match tokio.block_on(start(&window)) {
        Ok(true) => {}
        Ok(false) => return Ok(()), // the running instance was asked to show itself
        Err(error) => {
            window.set_message(format!("{error:#}").into());
            show_now = true;
        }
    }

    let tray = AppTray::new()?;
    let ui = window.as_weak();
    tray.on_open(move || show(&ui));
    tray.on_quit(|| {
        let _ = slint::quit_event_loop();
    });

    if show_now {
        window.show()?;
    }
    // Closing the window only hides it; the runtime keeps serving from the tray.
    slint::run_event_loop_until_quit()?;
    Ok(())
}

/// Starts the runtime and wires it to the window. `Ok(false)`: another instance is running.
async fn start(window: &AppWindow) -> anyhow::Result<bool> {
    let config = RuntimeConfig::from_env()?;
    let port = config.port;

    // Bind before loading tools: loading clears the job directory of any other instance.
    let listener = match server::bind(port).await {
        Ok(listener) => listener,
        Err(_) if server::show_running_instance(port).await => return Ok(false),
        Err(error) => return Err(error).context(format!("port {port} is unavailable")),
    };
    let auth = Arc::new(AuthClient::new(&config.auth_url)?);
    let tools = ToolRegistry::load(&config.tools_file)?;

    let names = tools.capabilities().join(", ").replace("tool:", "");
    window.set_tools(if names.is_empty() {
        "none".into()
    } else {
        names.into()
    });
    window.set_endpoint(format!("listening on 127.0.0.1:{port}").into());

    watch_account(&auth, window.as_weak());
    watch_jobs(tools.jobs(), window.as_weak());
    connect_sign_in(&auth, window);

    let ui = window.as_weak();
    let server_ui = window.as_weak();
    let server_auth = auth.clone();
    tokio::spawn(async move {
        let show_window = Arc::new(move || show(&ui));
        if let Err(error) = server::run(listener, config, server_auth, tools, show_window).await {
            update(&server_ui, move |window| {
                window.set_endpoint(format!("stopped: {error:#}").into());
            });
        }
    });

    Ok(true)
}

fn watch_account(auth: &AuthClient, ui: Weak<AppWindow>) {
    let mut account = auth.account();
    tokio::spawn(async move {
        while account.changed().await.is_ok() {
            let email = account.borrow_and_update().clone();
            update(&ui, move |window| {
                window.set_message("".into());
                match email {
                    Some(email) => {
                        window.set_account(email.into());
                        window.set_auth_state(AuthState::SignedIn);
                    }
                    None => window.set_auth_state(AuthState::SignedOut),
                }
            });
        }
    });
}

fn watch_jobs(mut jobs: watch::Receiver<Vec<JobView>>, ui: Weak<AppWindow>) {
    tokio::spawn(async move {
        loop {
            let (rows, active) = {
                let jobs = jobs.borrow_and_update();
                let rows: Vec<JobRow> = jobs.iter().rev().map(job_row).collect();
                (rows, jobs.iter().any(JobView::is_active))
            };
            update(&ui, move |window| {
                window.set_jobs(ModelRc::new(VecModel::from(rows)));
            });

            if active {
                tokio::select! {
                    _ = sleep(Duration::from_secs(1)) => {}
                    changed = jobs.changed() => if changed.is_err() { break },
                }
            } else if jobs.changed().await.is_err() {
                break;
            }
        }
    });
}

fn job_row(job: &JobView) -> JobRow {
    let elapsed = job
        .finished
        .unwrap_or_else(Instant::now)
        .saturating_duration_since(job.started)
        .as_secs_f32();
    let size = format!("{:.1} MB input", job.input_bytes as f64 / 1_048_576.0);

    let (status, detail) = match job.state {
        JobState::Queued => ("Queued", size),
        JobState::Running => ("Running", format!("{elapsed:.0}s elapsed, {size}")),
        JobState::Done => ("Done", format!("finished in {elapsed:.1}s, {size}")),
        JobState::Failed => (
            "Failed",
            job.error
                .as_deref()
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect(),
        ),
        JobState::Cancelled => ("Cancelled", "Artemis disconnected".to_owned()),
    };

    JobRow {
        tool: job.tool.clone().into(),
        status: status.into(),
        detail: detail.into(),
        running: job.state == JobState::Running,
        failed: job.state == JobState::Failed,
    }
}

/// Restores the stored session, then drives sign in, cancel and sign out from the window.
fn connect_sign_in(auth: &Arc<AuthClient>, window: &AppWindow) {
    tokio::spawn(restore(auth.clone(), window.as_weak()));

    let login: Rc<RefCell<Option<JoinHandle<()>>>> = Rc::default();

    let (client, ui, task) = (auth.clone(), window.as_weak(), login.clone());
    window.on_sign_in(move || {
        let Some(window) = ui.upgrade() else { return };
        window.set_message("".into());
        window.set_sign_in_url("".into());
        window.set_auth_state(AuthState::Waiting);
        *task.borrow_mut() = Some(tokio::spawn(sign_in(client.clone(), ui.clone())));
    });

    let ui = window.as_weak();
    window.on_cancel_sign_in(move || {
        if let Some(task) = login.borrow_mut().take() {
            task.abort(); // also frees the callback port
        }
        if let Some(window) = ui.upgrade() {
            window.set_auth_state(AuthState::SignedOut);
        }
    });

    let client = auth.clone();
    window.on_sign_out(move || {
        let client = client.clone();
        tokio::spawn(async move { client.sign_out().await });
    });
}

async fn restore(auth: Arc<AuthClient>, ui: Weak<AppWindow>) {
    loop {
        match auth.restore().await {
            Ok(true) => return,
            Ok(false) => {
                update(&ui, |window| window.set_auth_state(AuthState::SignedOut));
                return;
            }
            Err(error) => {
                update(&ui, move |window| {
                    window.set_message(format!("{error:#}. Retrying...").into());
                });
                sleep(AUTH_RETRY).await;
            }
        }
    }
}

async fn sign_in(auth: Arc<AuthClient>, ui: Weak<AppWindow>) {
    let url_ui = ui.clone();
    let result = auth
        .login(move |url| {
            let url = url.to_owned();
            update(&url_ui, move |window| window.set_sign_in_url(url.into()));
        })
        .await;

    // Success reaches the window through `watch_account`.
    if let Err(error) = result {
        update(&ui, move |window| {
            window.set_message(format!("{error:#}").into());
            window.set_auth_state(AuthState::SignedOut);
        });
    }
}

fn update(ui: &Weak<AppWindow>, change: impl FnOnce(AppWindow) + Send + 'static) {
    let _ = ui.upgrade_in_event_loop(change);
}

fn show(ui: &Weak<AppWindow>) {
    update(ui, |window| {
        let _ = window.hide(); // re-showing raises a window that is behind others
        window.window().set_minimized(false);
        let _ = window.show();
    });
}
