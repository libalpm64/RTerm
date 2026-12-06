use std::time::Duration;

use russh::{ChannelMsg, client::Handle};

use super::{BackendResult, Reply, SshHandler};

const UNIX: &str = include_str!("host_stats/unix.sh");
const WINDOWS: &str = include_str!("host_stats/windows.ps1");

#[derive(Default, Debug)]
pub(crate) struct HostStats {
    pub(crate) os: String,
    pub(crate) cpu: Option<u8>,
    /// Used and total physical memory in KiB.
    pub(crate) ram: Option<(u64, u64)>,
    pub(crate) uptime: Option<u64>,
}

fn parse(output: &[u8]) -> Option<HostStats> {
    let mut stats = HostStats::default();
    for line in std::str::from_utf8(output).ok()?.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        match key {
            "os" if value.len() <= 32
                && value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-') =>
            {
                stats.os = value.to_owned();
            }
            "cpu" => stats.cpu = value.parse::<u8>().ok().filter(|&n| n <= 100),
            "ram" => {
                stats.ram = value.split_once(' ').and_then(|(used, total)| {
                    let (used, total) = (used.parse().ok()?, total.parse().ok()?);
                    (total > 0 && used <= total).then_some((used, total))
                })
            }
            "uptime" => stats.uptime = value.parse().ok(),
            _ => {}
        }
    }
    (!stats.os.is_empty()).then_some(stats)
}

async fn remote_probe(session: &Handle<SshHandler>, windows: bool) -> Option<HostStats> {
    let (command, script) = if windows {
        (
            "powershell.exe -NoLogo -NoProfile -NonInteractive -Command -",
            WINDOWS,
        )
    } else {
        ("sh -s", UNIX)
    };
    let mut channel = tokio::time::timeout(Duration::from_secs(4), session.channel_open_session())
        .await
        .ok()?
        .ok()?;
    let read = async {
        channel.exec(true, command).await.ok()?;
        channel.data(script.as_bytes()).await.ok()?;
        channel.eof().await.ok()?;
        let mut output = Vec::new();
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    if output.len() + data.len() > 4096 {
                        return None;
                    }
                    output.extend_from_slice(&data);
                }
                ChannelMsg::Failure | ChannelMsg::ExitSignal { .. } => return None,
                ChannelMsg::Close | ChannelMsg::Eof => break,
                _ => {}
            }
        }
        parse(&output)
    };
    let result = tokio::time::timeout(Duration::from_secs(8), read).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
    result.ok().flatten()
}

pub(super) async fn remote(session: &Handle<SshHandler>, windows: bool) -> BackendResult {
    let mut sample = remote_probe(session, windows).await;
    if sample.is_none() && !windows && !session.is_closed() {
        sample = remote_probe(session, true).await;
    }
    sample
        .map(Reply::HostStats)
        .ok_or_else(|| "Host stats unavailable".into())
}

#[cfg(test)]
#[path = "../../tests/unit/backend/host_stats.rs"]
mod tests;
