//! Argv-only process spawning for the sway and X11 backends. Never a shell:
//! window titles and workspace names cannot inject commands.

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;

#[async_trait]
pub trait Runner: Send + Sync {
    /// Run `bin args…`, return stdout on exit status 0, otherwise an error
    /// carrying stderr (or the spawn failure).
    async fn run(&self, bin: &str, args: &[String]) -> Result<String, String>;
}

pub struct RealRunner {
    pub timeout: Duration,
}

#[async_trait]
impl Runner for RealRunner {
    async fn run(&self, bin: &str, args: &[String]) -> Result<String, String> {
        let child = Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot run {bin}: {e}"))?;
        let out = tokio::time::timeout(self.timeout, child.wait_with_output())
            .await
            .map_err(|_| format!("{bin} timed out after {} ms", self.timeout.as_millis()))?
            .map_err(|e| format!("{bin} failed: {e}"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let detail = if stderr.trim().is_empty() {
                stdout
            } else {
                stderr
            };
            Err(format!(
                "{bin} exited with {}: {}",
                out.status,
                detail.trim()
            ))
        }
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Mutex;

    /// Scripted runner: answers by `bin` + first arg prefix, records calls.
    #[derive(Default)]
    pub struct FakeRunner {
        pub calls: Mutex<Vec<Vec<String>>>,
        pub answers: Mutex<Vec<(String, Result<String, String>)>>,
    }

    impl FakeRunner {
        /// Register an answer for calls whose joined argv starts with `prefix`.
        pub fn answer(&self, prefix: &str, out: Result<&str, &str>) {
            self.answers.lock().unwrap().push((
                prefix.to_string(),
                out.map(str::to_string).map_err(str::to_string),
            ));
        }

        pub fn calls(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|c| c.join(" "))
                .collect()
        }
    }

    #[async_trait]
    impl Runner for FakeRunner {
        async fn run(&self, bin: &str, args: &[String]) -> Result<String, String> {
            let mut argv = vec![bin.to_string()];
            argv.extend(args.iter().cloned());
            let joined = argv.join(" ");
            self.calls.lock().unwrap().push(argv);
            self.answers
                .lock()
                .unwrap()
                .iter()
                .find(|(p, _)| joined.starts_with(p.as_str()))
                .map(|(_, r)| r.clone())
                .unwrap_or_else(|| Ok(String::new()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn real_runner_passes_argv_verbatim_and_reports_failure() {
        let r = RealRunner {
            timeout: Duration::from_secs(5),
        };
        let out = r
            .run("printf", &["%s".into(), "a;b $(x)".into()])
            .await
            .unwrap();
        assert_eq!(out, "a;b $(x)");
        let err = r.run("false", &[]).await.unwrap_err();
        assert!(err.contains("false exited"), "{err}");
        let missing = r.run("definitely-not-a-binary-xyz", &[]).await.unwrap_err();
        assert!(missing.contains("cannot run"), "{missing}");
    }
}
