use command_group::AsyncCommandGroup;
use std::path::PathBuf;
use uuid::Uuid;

pub(crate) struct Uppificator {
    pub spin_bin: PathBuf,
    pub up_args: Vec<String>,
    pub manifest: PathBuf,
    pub profile: Option<String>,
    pub clear_screen: bool,
    pub watched_changes: tokio::sync::watch::Receiver<Uuid>,
    pub pause_feed: tokio::sync::mpsc::Receiver<Pause>,
    pub stopper: tokio::sync::watch::Receiver<Uuid>,
}

#[derive(Debug)]
pub(crate) enum Pause {
    Pause,
    Unpause,
}

enum UppificatorAction {
    Restart,
    Resume,
    Stop,
}

impl Uppificator {
    pub(crate) async fn run(&mut self) {
        // Wait for first build to complete. (If skip_build is set, spin watch
        // sends a synthetic unpause.)
        loop {
            let p = self.pause_feed.recv().await;
            if matches!(p, Some(Pause::Unpause)) {
                break;
            }
        }

        'run: loop {
            let mut cmd = tokio::process::Command::new(&self.spin_bin);
            cmd.arg("up")
                .arg("-f")
                .arg(&self.manifest)
                .args(&self.up_args);
            if let Some(profile) = &self.profile {
                cmd.arg("--profile").arg(profile);
            }
            let mut child = match cmd.group_spawn() {
                Ok(ch) => ch,
                Err(e) => {
                    tracing::error!("Can't launch `spin up`: {e:#}");
                    break 'run;
                }
            };

            let mut resuming_after_build = false;

            loop {
                match self.next_event(&mut child).await {
                    UppificatorAction::Restart => break,
                    UppificatorAction::Resume => {
                        resuming_after_build = true;
                        continue;
                    }
                    UppificatorAction::Stop => break 'run,
                }
            }

            if self.clear_screen && !resuming_after_build {
                _ = clearscreen::clear();
            }
        }
    }

    async fn next_event(
        &mut self,
        child: &mut command_group::AsyncGroupChild,
    ) -> UppificatorAction {
        tokio::select! {
            never = reap(child) => match never {},
            _ = self.watched_changes.changed() => {
                stop(child).await;
                UppificatorAction::Restart
            },
            p = self.pause_feed.recv() => {
                if matches!(p, Some(Pause::Pause)) {
                    loop {
                        match self.pause_feed.recv().await {
                            Some(Pause::Unpause) => return UppificatorAction::Resume,
                            _ => continue,
                        }
                    }
                } else {
                    UppificatorAction::Resume
                }
            }
            _ = self.stopper.changed() => {
                stop(child).await;
                UppificatorAction::Stop
            }
        }
    }
}

/// Reaps the child process if it exits of its own accord, e.g. because the
/// application failed to load. This never completes: an exited `spin up` stays
/// down until there is a change or a stop request. (Once the child has exited,
/// `child.wait()` is always immediately ready, so selecting on it directly in
/// the event loop would turn the loop into a busy loop.)
async fn reap(child: &mut command_group::AsyncGroupChild) -> std::convert::Infallible {
    _ = child.wait().await;
    std::future::pending().await
}

#[cfg(unix)]
async fn stop(child: &mut command_group::AsyncGroupChild) {
    if let Some(child_id) = child.id() {
        let pid = nix::unistd::Pid::from_raw(child_id as i32);
        if let Err(e) = nix::sys::signal::kill(pid, Some(nix::sys::signal::Signal::SIGINT)) {
            tracing::warn!("Could not send interrupt signal to child process: {e:#}");
            _ = child.kill();
        }
    } else if let Err(e) = child.kill().await {
        tracing::warn!("Could not terminate child process: {e:#}");
    }
    _ = child.wait().await;
}

#[cfg(not(unix))]
async fn stop(child: &mut command_group::AsyncGroupChild) {
    if let Err(e) = child.kill().await {
        tracing::warn!("Could not terminate child process: {e:#}");
    }
    _ = child.wait().await;
}

#[cfg(test)]
mod test {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn idles_after_spin_up_exits_until_something_changes() {
        let (changes_tx, watched_changes) = tokio::sync::watch::channel(Uuid::new_v4());
        let (_pause_tx, pause_feed) = tokio::sync::mpsc::channel(1);
        let (_stop_tx, stopper) = tokio::sync::watch::channel(Uuid::new_v4());

        let mut uppificator = Uppificator {
            spin_bin: PathBuf::new(),
            up_args: vec![],
            manifest: PathBuf::new(),
            profile: None,
            clear_screen: false,
            watched_changes,
            pause_feed,
            stopper,
        };

        // Any process that exits by itself will do as a stand-in for a failed `spin up`.
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .arg("--help")
            .stdout(std::process::Stdio::null())
            .group_spawn()
            .unwrap();
        child.wait().await.unwrap();

        let idle = tokio::time::timeout(
            Duration::from_millis(200),
            uppificator.next_event(&mut child),
        )
        .await;
        assert!(idle.is_err(), "should wait for a change, not return");

        changes_tx.send(Uuid::new_v4()).unwrap();
        let action =
            tokio::time::timeout(Duration::from_secs(10), uppificator.next_event(&mut child))
                .await
                .expect("should react to a change after `spin up` has exited");
        assert!(matches!(action, UppificatorAction::Restart));
    }
}
