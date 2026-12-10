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
    response::sse::{Event, KeepAlive, Sse},
    routing::get,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, convert::Infallible, path::Path};
use tokio::sync::mpsc;
use tower_http::services::{ServeDir, ServeFile};

#[derive(Serialize)]
struct Report {
    repo: source::Checkout,
    #[serde(flatten)]
    graph: graph::Graph,
}

/// The code before a pull request, and the files the pull request moved.
type Before<'a> = (&'a Path, &'a HashMap<String, String>);

/// Parses a checkout. Runs on its own thread with a deep stack: the analyzers
/// recurse over syntax trees, and those can be very deep.
fn analyze(dir: &Path, before: Option<Before>, name: &str) -> Result<graph::Graph> {
    let read = |dir: &Path| {
        let project = project::Project::load(dir, name);
        let mut program = ir::Program::default();
        lang::python::analyze(&project, &mut program);
        (project, program)
    };
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(512 * 1024 * 1024)
            .spawn_scoped(s, || {
                let (project, after) = read(dir);
                match before {
                    None => graph::build(&after),
                    Some((dir, renames)) => {
                        let (_, mut before) = read(dir);
                        before.move_files(renames, |f| project.service_of(f));
                        diff::chart(&before, &after)
                    }
                }
            })?
            .join()
            .map_err(|_| anyhow!("The analysis crashed on this repository."))
    })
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
    let repo = got.checkout;
    let graph = tokio::task::spawn_blocking(move || {
        // Moved in here to be deleted as soon as the analysis is done.
        let _dir = dir;
        let before = got.before.as_ref().map(|b| (b.dir.as_path(), &b.renames));
        analyze(&got.dir, before, &name)
    })
    .await??;
    Ok(serde_json::to_string(&Report { repo, graph })?)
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

#[tokio::main]
async fn main() -> Result<()> {
    // `code-visualizer analyze <dir> [<dir before>]` prints the chart of a local checkout.
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("analyze") {
        let usage = "usage: code-visualizer analyze <dir> [<dir before>]";
        let path = Path::new(argv.get(2).ok_or_else(|| anyhow!(usage))?);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let renames = HashMap::new();
        let before = argv.get(3).map(|b| (Path::new(b), &renames));
        println!("{}", serde_json::to_string_pretty(&analyze(path, before, &name)?)?);
        return Ok(());
    }

    let port: u16 = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(33333);
    let dir = std::env::var("STATIC_DIR").unwrap_or_else(|_| "static".into());
    let files = ServeDir::new(&dir).fallback(ServeFile::new(format!("{dir}/index.html")));
    let app = Router::new()
        .route("/api/health", get(|| async { Json("ok") }))
        .route("/api/analyze", get(analyze_route))
        .fallback_service(files);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    println!("Code Visualizer listening on port {port}");
    axum::serve(listener, app).await?;
    Ok(())
}
