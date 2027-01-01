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

impl Agent {
    pub(crate) fn start(scope: Scope) -> Result<Option<Self>> {
        if matches!(scope, Scope::User) || Uid::effective().is_root() || !io::stdin().is_terminal()
        {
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
        Self::register(Command::new(path))
    }

    fn register(mut command: Command) -> Result<Option<Self>> {
        // pkttyagent closes this descriptor once registration is complete.
        let mut agent = Self(
            command
                .args(["--fallback", "--notify-fd", "1"])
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
    fn user_actions_never_spawn_an_agent() {
        assert!(Agent::start(Scope::User).unwrap().is_none());
    }

    #[test]
    fn agent_is_reaped_on_drop() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            r#"test "$*" = "--fallback --notify-fd 1" || exit 1; exec 1>&-; exec sleep 10"#,
            "agent",
        ]);
        let agent = Agent::register(command).unwrap().unwrap();
        let pid = agent.0.id();
        drop(agent);
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }
}
