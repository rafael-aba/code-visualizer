mod diff;
mod graph;
mod ir;
mod lang;
mod project;
mod source;
mod sql;
#[cfg(test)]
mod testing;

use anyhow::{Result, anyhow};
use axum::{
    Json, Router,
    extract::Query,
    http::{HeaderName, HeaderValue, header},
    response::sse::{Event, KeepAlive, Sse},
    routing::get,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    convert::Infallible,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::AsyncWriteExt,
    signal::unix::{SignalKind, signal},
    sync::mpsc,
};
use tower_http::{
    services::{ServeDir, ServeFile},
    set_header::SetResponseHeaderLayer,
};

#[derive(Serialize)]
struct Report {
    repo: source::Checkout,
    graph: Box<serde_json::value::RawValue>,
}

/// One analysis, as handed to the process that does it.
#[derive(Serialize, Deserialize)]
struct Job {
    dir: PathBuf,
    name: String,
    /// For a pull request: the code before it, and the files it moved.
    before: Option<(PathBuf, HashMap<String, String>)>,
}

/// Parses a checkout. Runs on a thread with a deep stack: the analyzers recurse
/// over syntax trees, and those can be very deep.
fn analyze(job: &Job) -> Result<graph::Graph> {
    let read = |dir: &Path| {
        let project = project::Project::load(dir, &job.name);
        let mut program = ir::Program::default();
        lang::analyze(&project, &mut program);
        (project, program)
    };
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(512 * 1024 * 1024)
            .spawn_scoped(s, || {
                let (project, after) = read(&job.dir);
                match &job.before {
                    None => graph::build(&after),
                    Some((dir, renames)) => {
                        let (_, mut before) = read(dir);
                        before.move_files(renames, |f| project.service_of(f));
                        diff::chart(&before, &after)
                    }
                }
            })?
            .join()
            .map_err(|_| anyhow!("crashed"))
    })
}

/// Analyzes in a process of its own. The code being read is anybody's, and
/// whatever it trips over should not take the server down with it.
async fn analyze_apart(job: &Job) -> Result<Box<serde_json::value::RawValue>> {
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .arg("job")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    // Not as an argument: a pull request can move thousands of files.
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(serde_json::to_string(job)?.as_bytes()).await?;
    }
    let out = child.wait_with_output().await?;
    if out.status.signal() == Some(9) {
        return Err(anyhow!("This repository needs more memory than the app is allowed to use."));
    }
    if !out.status.success() {
        eprintln!("analysis failed: {}", String::from_utf8_lossy(&out.stderr));
        return Err(anyhow!("The analysis crashed on this repository."));
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[derive(Deserialize)]
struct Params {
    url: String,
}

async fn run(url: String, tx: &mpsc::Sender<Event>) -> Result<String> {
    let stage = async |s: &str| {
        let _ = tx.send(Event::default().event("stage").data(s)).await;
    };
    let link = source::parse(&url)?;
    let dir = tempfile::tempdir()?;
    stage("download").await;
    let got = source::fetch(&link, dir.path()).await?;
    stage("analyze").await;
    let name = link.repo.clone();
    let job = Job {
        dir: got.dir,
        name,
        before: got.before.map(|b| (b.dir, b.renames)),
    };
    let graph = analyze_apart(&job).await?;
    Ok(serde_json::to_string(&Report { repo: got.checkout, graph })?)
}

async fn analyze_route(
    Query(p): Query<Params>,
) -> Sse<impl futures_core::Stream<Item = Result<Event, Infallible>>> {
    let (tx, mut rx) = mpsc::channel(8);
    let closed = tx.clone();
    tokio::spawn(async move {
        let work = run(p.url, &tx);
        let last = tokio::select! {
            // The browser went away: stop, which also kills any git process.
            _ = closed.closed() => return,
            r = work => match r {
                Ok(json) => Event::default().event("done").data(json),
                Err(e) => Event::default().event("failed").data(format!("{e}")),
            },
        };
        let _ = tx.send(last).await;
    });
    let stream = async_stream::stream! {
        while let Some(e) = rx.recv().await {
            yield Ok(e);
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::default())
}

fn port() -> u16 {
    std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(33333)
}

#[tokio::main]
async fn main() -> Result<()> {
    let argv: Vec<String> = std::env::args().collect();
    match argv.get(1).map(String::as_str) {
        // How the server runs an analysis; see `analyze_apart`.
        Some("job") => {
            // Out of memory: Linux should stop this process, not the server.
            let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
            let job: Job = serde_json::from_reader(std::io::stdin())?;
            println!("{}", serde_json::to_string(&analyze(&job)?)?);
            return Ok(());
        }
        // `code-visualizer analyze <dir> [<dir before>]`, for trying things out.
        Some("analyze") => {
            let usage = "usage: code-visualizer analyze <dir> [<dir before>]";
            let dir = PathBuf::from(argv.get(2).ok_or_else(|| anyhow!(usage))?);
            let name = dir.file_name().map(|n| n.to_string_lossy().into_owned());
            let before = argv.get(3).map(|b| (PathBuf::from(b), HashMap::new()));
            let job = Job { dir, name: name.unwrap_or_default(), before };
            println!("{}", serde_json::to_string_pretty(&analyze(&job)?)?);
            return Ok(());
        }
        // `code-visualizer health`, for the image's health check.
        Some("health") => {
            let url = format!("http://127.0.0.1:{}/api/health", port());
            reqwest::Client::builder().no_proxy().build()?.get(url).send().await?.error_for_status()?;
            return Ok(());
        }
        _ => {}
    }

    let port = port();
    let dir = std::env::var("STATIC_DIR").unwrap_or_else(|_| "static".into());
    let files = ServeDir::new(&dir).fallback(ServeFile::new(format!("{dir}/index.html")));
    let app = Router::new()
        .route("/api/health", get(|| async { Json("ok") }))
        .route("/api/analyze", get(analyze_route))
        .fallback_service(files)
        // After an update, browsers must not run the old page.
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        ))
        // nginx would hold back the progress messages.
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        ));
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    println!("Code Visualizer listening on port {port}");
    let (mut term, mut int) =
        (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    // Returning, rather than being killed, deletes any half-done downloads.
    tokio::select! {
        r = axum::serve(listener, app).into_future() => r?,
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    Ok(())
}
