use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

async fn read(pipe: impl AsyncRead + Unpin) -> Result<String, String> {
    const LIMIT: u64 = 512 * 1024;
    let mut bytes = Vec::new();
    pipe.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "ERR_DOCKER_IO: retry the command")?;
    if bytes.len() as u64 > LIMIT {
        return Err("ERR_DOCKER_LIMIT: request fewer lines or reduce CLI output".into());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub async fn run(bin: &str, args: &[&str]) -> Result<String, String> {
    let seconds = match args.first() {
        Some(&"version") => 2,
        Some(&"stop") | Some(&"restart") => 30,
        _ => 10,
    };
    timeout(Duration::from_secs(seconds), async {
        let mut child = Command::new(bin)
            .args(args)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_remove("VYN_JWT_SECRET")
            .env_remove("VYN_JWT_TOKEN")
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    format!("ERR_DOCKER_MISSING: install {bin} on PATH")
                } else {
                    format!("ERR_DOCKER_SPAWN: check execute permissions for {bin}")
                }
            })?;
        let io_error = "ERR_DOCKER_IO: check CLI installation";
        let stdout = child.stdout.take().ok_or(io_error)?;
        let stderr = child.stderr.take().ok_or(io_error)?;
        let (mut out, err, status) = tokio::try_join!(read(stdout), read(stderr), async {
            child.wait().await.map_err(|_| io_error.to_owned())
        })?;
        if !status.success() {
            return Err(format!(
                "ERR_DOCKER_CLI: check {bin} access, engine and container state"
            ));
        }
        // Docker forwards the container's stderr on its own stderr.
        if args.first() == Some(&"logs") && !err.is_empty() {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n')
            }
            out.push_str(&err);
        }
        Ok(out)
    })
    .await
    .map_err(|_| {
        format!("ERR_DOCKER_TIMEOUT: check {bin} and refresh container state before retrying")
    })?
}

pub fn binary(setting: &str) -> Result<&str, String> {
    match setting {
        "docker" | "podman" => Ok(setting),
        "auto" => {
            use std::os::unix::fs::PermissionsExt;
            for bin in ["docker", "podman"] {
                if std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(
                    |path| {
                        path.join(bin)
                            .metadata()
                            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                    },
                ) {
                    return Ok(bin);
                }
            }
            Err("ERR_DOCKER_MISSING: install docker or podman on PATH".into())
        }
        _ => Err("ERR_DOCKER_CONFIG: set DOCKER_PLUGIN_BINARY to auto, docker or podman".into()),
    }
}
