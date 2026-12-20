//! Read origin as data, never as a Git remote with its own executable helpers.

use super::{Refs, command, text, view};
use anyhow::{Context, Result, bail, ensure};
use std::path::Path;

pub(super) fn url(dir: &Path) -> Result<String> {
    let config = dir.join("config");
    ensure!(
        config
            .symlink_metadata()
            .context("missing Git config")?
            .is_file(),
        "invalid Git config"
    );
    let config = config.canonicalize()?;
    let data = text(
        &mut command(),
        &[
            "config",
            "--null",
            "--no-includes",
            "--file",
            config.to_str().context("non-UTF-8 Git path")?,
            "--list",
        ],
    )?;
    let mut origin = None;
    for entry in data.split_terminator('\0') {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        match key {
            "remote.origin.url" => ensure!(origin.replace(value).is_none(), "multiple origin URLs"),
            "core.bare" if value != "false" => bail!("bare repository"),
            "core.worktree" | "remote.origin.pushurl" | "remote.origin.vcs" => {
                bail!("ambiguous worktree or origin")
            }
            _ if [
                "include.",
                "includeif.",
                "url.",
                "extensions.",
                "submodule.",
            ]
            .iter()
            .any(|prefix| key.starts_with(prefix)) =>
            {
                bail!("unsupported Git config: include, URL rewrite, extension or submodule")
            }
            _ => (),
        }
    }
    let url = origin.context("missing origin URL")?;
    protocol(url)?;
    Ok(url.to_owned())
}

fn protocol(url: &str) -> Result<&'static str> {
    ensure!(!url.chars().any(char::is_control), "invalid origin URL");
    if Path::new(url).is_absolute() {
        return Ok("file");
    }
    let (scheme, address, separator) = if let Some(address) = url.strip_prefix("https://") {
        ("https", address, '/')
    } else if let Some(address) = url.strip_prefix("ssh://git@") {
        ("ssh", address, '/')
    } else if let Some(address) = url.strip_prefix("git@") {
        ("ssh", address, ':')
    } else {
        bail!("unsupported origin transport or credentials");
    };
    let (host, path) = address
        .split_once(separator)
        .context("invalid origin address")?;
    ensure!(
        host.starts_with(|c: char| c.is_ascii_alphanumeric())
            && host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
            && !path.is_empty()
            && path
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c)),
        "invalid origin address or embedded credentials"
    );
    Ok(scheme)
}

pub(super) fn advertised(url: &str, worktree: &Path) -> Result<Refs> {
    let scheme = protocol(url)?;
    let mut cmd = command();
    cmd.env("GIT_ALLOW_PROTOCOL", scheme);
    let local;
    let address = match scheme {
        "file" => {
            let root = Path::new(url)
                .canonicalize()
                .context("local origin unavailable")?;
            let dir = if root.join(".git").try_exists()? {
                root.join(".git").canonicalize()?
            } else {
                root
            };
            ensure!(!dir.starts_with(worktree), "origin is inside the candidate");
            local = view(&dir).context("cannot inspect local origin")?;
            local
                .path()
                .to_str()
                .context("invalid temporary directory")?
        }
        "ssh" => {
            cmd.env("GIT_SSH_COMMAND", "ssh -F /dev/null -oBatchMode=yes -oStrictHostKeyChecking=yes -oUpdateHostKeys=no -oConnectTimeout=15 -oServerAliveInterval=15 -oServerAliveCountMax=2 -oForwardAgent=no")
                .env("GIT_SSH_VARIANT", "ssh");
            if let Some(socket) = std::env::var_os("SSH_AUTH_SOCK") {
                cmd.env("SSH_AUTH_SOCK", socket);
            }
            url
        }
        _ => {
            cmd.args([
                "-c",
                "http.followRedirects=false",
                "-c",
                "http.lowSpeedLimit=1",
                "-c",
                "http.lowSpeedTime=15",
            ]);
            url
        }
    };
    let data =
        text(&mut cmd, &["ls-remote", "--refs", "--", address]).context("cannot verify origin")?;
    let mut refs = Refs::new();
    for line in data.lines() {
        let (oid, name) = line.split_once('\t').context("invalid origin response")?;
        ensure!(
            refs.insert(name.to_owned(), oid.to_owned()).is_none(),
            "duplicate origin ref"
        );
    }
    Ok(refs)
}
