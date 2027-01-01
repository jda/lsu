/*
   Copyright (C) 2026 l5yth

   Licensed under the Apache License, Version 2.0 (the "License");
   you may not use this file except in compliance with the License.
   You may obtain a copy of the License at

       http://www.apache.org/licenses/LICENSE-2.0

   Unless required by applicable law or agreed to in writing, software
   distributed under the License is distributed on an "AS IS" BASIS,
   WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
   See the License for the specific language governing permissions and
   limitations under the License.
*/

//! Optional terminal authentication for confirmed system-manager calls.

use crate::types::Scope;
use anyhow::{Result, bail};
use nix::{
    poll::{PollFd, PollFlags, poll},
    unistd::Uid,
};
use std::{
    io::{self, IsTerminal},
    os::fd::AsFd,
    process::{Child, Command, Stdio},
};

pub(crate) struct Agent(Child);

// tmux panes may have no logind session even when the server was started over SSH.
fn prefer_terminal(has: impl Fn(&str) -> bool) -> bool {
    ["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT", "TMUX", "STY"]
        .iter()
        .any(|key| has(key))
        || !(has("WAYLAND_DISPLAY") || has("DISPLAY"))
}

fn needs_authorization(scope: Scope, is_root: bool) -> bool {
    matches!(scope, Scope::System) && !is_root
}

pub(crate) fn terminal_required(scope: Scope) -> bool {
    needs_authorization(scope, Uid::effective().is_root())
        && prefer_terminal(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
}

impl Agent {
    pub(crate) fn start(scope: Scope) -> Result<Option<Self>> {
        if !needs_authorization(scope, Uid::effective().is_root()) || !io::stdin().is_terminal() {
            return Ok(None);
        }
        // A graphical agent or an existing authorization may suffice without pkttyagent.
        let Some(path) = [
            option_env!("LSU_PKTTYAGENT").unwrap_or("/usr/bin/pkttyagent"),
            "/bin/pkttyagent",
            "/run/current-system/sw/bin/pkttyagent",
        ]
        .into_iter()
        .find(|path| std::path::Path::new(path).is_file()) else {
            return Ok(None);
        };
        let mut command = Command::new(path);
        if !terminal_required(scope) {
            command.arg("--fallback");
        }
        Self::register(command)
    }

    fn register(mut command: Command) -> Result<Option<Self>> {
        // pkttyagent closes this descriptor once registration is complete.
        let mut agent = Self(
            command
                .args(["--notify-fd", "1"])
                .stdout(Stdio::piped())
                .spawn()?,
        );
        let pipe = agent.0.stdout.take().expect("piped stdout");
        let mut fds = [PollFd::new(pipe.as_fd(), PollFlags::POLLHUP)];
        if poll(&mut fds, 5000u16)? == 0 {
            bail!("timed out registering terminal authentication agent")
        }
        if agent.0.try_wait()?.is_some() {
            return Ok(None);
        }
        Ok(Some(agent))
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_only_takes_priority_in_direct_graphical_terminals() {
        let terminal = |vars: &[&str]| prefer_terminal(|key| vars.contains(&key));
        assert!(!terminal(&["WAYLAND_DISPLAY"]));
        assert!(!terminal(&["DISPLAY"]));
        assert!(terminal(&["SSH_CONNECTION", "DISPLAY"]));
        assert!(terminal(&["SSH_TTY", "TMUX", "WAYLAND_DISPLAY"]));
        assert!(terminal(&["TMUX", "WAYLAND_DISPLAY"]));
        assert!(terminal(&[]));
    }

    #[test]
    fn only_non_root_system_actions_need_authorization() {
        assert!(needs_authorization(Scope::System, false));
        assert!(!needs_authorization(Scope::User, false));
        assert!(!needs_authorization(Scope::System, true));
        assert!(!needs_authorization(Scope::User, true));
    }

    #[test]
    fn terminal_agent_takes_priority_and_is_reaped_on_drop() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            r#"test "$*" = "--notify-fd 1" || exit 1; exec 1>&-; exec sleep 10"#,
            "agent",
        ]);
        let agent = Agent::register(command).unwrap().unwrap();
        let pid = agent.0.id();
        drop(agent);
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }
}
