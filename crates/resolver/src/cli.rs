//! Runs an agent CLI that prints one JSON event per line, and keeps every line as its transcript.

use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};

/// Sends `cmd`'s calls to `url` around the job's egress proxy. Claude Code sends plain HTTP
/// through `HTTPS_PROXY` too, and the proxy only lets out the hosts on its allowlist.
pub(crate) fn bypass_proxy(cmd: &mut Command, url: &str) {
    let Some(host) = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
    else {
        return;
    };
    let hosts = match std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")) {
        Ok(hosts) if !hosts.is_empty() => format!("{hosts},{host}"),
        _ => host,
    };
    cmd.env("NO_PROXY", &hosts).env("no_proxy", hosts);
}

/// How a CLI run ended, once it started.
pub(crate) enum Ended {
    /// The CLI exited by itself, with its stderr.
    Exited(ExitStatus, String),
    /// It was killed because `on_event` stopped it, as it does once the run went over its
    /// turns. Why.
    OverTurns(String),
    /// It was killed for running out of time. Says so.
    TimedOut(String),
}

/// How long the output of a CLI that exited is still read: what it left running may hold it
/// open.
const DRAIN: Duration = Duration::from_secs(2);

/// Runs `cmd`, handing each event to `on_event`, which stops the run with an error. `spawned`
/// gets the CLI's pid as it starts. An error when the CLI could not start or be read.
pub(crate) async fn stream(
    mut cmd: Command,
    name: &str,
    timeout: Duration,
    transcript_path: &Path,
    mut on_event: impl FnMut(&Value) -> Result<()>,
    spawned: impl FnOnce(u32),
) -> Result<Ended> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawn {name}"))?;
    if let Some(pid) = child.id() {
        spawned(pid);
    }
    let stdout = child.stdout.take().context("stdout")?;
    // Drain stderr as it comes, so a full pipe never blocks the CLI.
    let mut stderr = child.stderr.take().context("stderr")?;
    let stderr = tokio::spawn(async move {
        let mut err = String::new();
        let _ = stderr.read_to_string(&mut err).await;
        err
    });
    if let Some(dir) = transcript_path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut transcript = tokio::fs::File::create(transcript_path).await?;
    let mut exited = None;
    let read = read(
        stdout,
        &mut child,
        &mut exited,
        &mut transcript,
        &mut on_event,
    );
    match tokio::time::timeout(timeout, read).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => return Ok(Ended::OverTurns(format!("{e:#}"))),
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            return Ok(Ended::TimedOut(format!(
                "{name} did not finish in {timeout:?}"
            )));
        }
    }
    let status = match exited {
        Some(status) => status,
        None => child.wait().await?,
    };
    Ok(Ended::Exited(status, drained(stderr).await?))
}

/// Reads the CLI's events into `transcript` and `on_event`, until its output ends, or `DRAIN`
/// after it exited (noted in `exited`). The outer error is reading the CLI, the inner one
/// `on_event` stopping it.
async fn read(
    stdout: ChildStdout,
    child: &mut Child,
    exited: &mut Option<ExitStatus>,
    transcript: &mut tokio::fs::File,
    on_event: &mut impl FnMut(&Value) -> Result<()>,
) -> Result<Result<()>> {
    let mut lines = BufReader::new(stdout).lines();
    let mut drain = None;
    loop {
        let line = match drain {
            None => tokio::select! {
                line = lines.next_line() => line?,
                status = child.wait() => {
                    *exited = Some(status?);
                    drain = Some(tokio::time::Instant::now() + DRAIN);
                    continue;
                }
            },
            Some(until) => tokio::time::timeout_at(until, lines.next_line())
                .await
                .unwrap_or(Ok(None))?,
        };
        let Some(line) = line else {
            return Ok(Ok(()));
        };
        transcript.write_all(line.as_bytes()).await?;
        transcript.write_all(b"\n").await?;
        if let Ok(event) = serde_json::from_str::<Value>(&line)
            && let Err(e) = on_event(&event)
        {
            return Ok(Err(e));
        }
    }
}

/// What the CLI wrote to stderr, or nothing when what it left running holds it open.
async fn drained(mut stderr: tokio::task::JoinHandle<String>) -> Result<String> {
    match tokio::time::timeout(DRAIN, &mut stderr).await {
        Ok(err) => Ok(err?),
        Err(_) => {
            stderr.abort();
            Ok(String::new())
        }
    }
}
