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

//! Native, scoped access to service logs. Each reader owns its cursor.

use crate::types::Scope;
use anyhow::Result;
use nix::unistd::{Uid, User};
use std::{
    collections::HashSet,
    time::{Duration, SystemTime},
};
use systemd::journal::{Journal as Native, OpenOptions};

/// One journal record, including multiline messages.
#[derive(Debug)]
pub struct LogEntry {
    /// Time the journal received the entry.
    pub timestamp: SystemTime,
    /// Text of the MESSAGE field.
    pub message: String,
}

/// A reverse reader for previews and history.
pub struct Journal {
    inner: Native,
    scope: Scope,
    uid: String,
    dump_uid: Option<String>,
}

fn open(scope: Scope) -> Result<Native> {
    Ok(OpenOptions::default()
        .local_only(true)
        .system(matches!(scope, Scope::System))
        .current_user(matches!(scope, Scope::User))
        .open()?)
}

const SYSTEM_FIELDS: [&str; 4] = [
    "_SYSTEMD_UNIT",
    "UNIT",
    "OBJECT_SYSTEMD_UNIT",
    "COREDUMP_UNIT",
];
const USER_FIELDS: [&str; 4] = [
    "_SYSTEMD_USER_UNIT",
    "USER_UNIT",
    "OBJECT_SYSTEMD_USER_UNIT",
    "COREDUMP_USER_UNIT",
];

impl Journal {
    /// Open a journal for the given manager.
    pub fn open(scope: Scope) -> Result<Self> {
        let dump_uid = match scope {
            Scope::System => User::from_name("systemd-coredump")?.map(|u| u.uid.to_string()),
            Scope::User => None,
        };
        Ok(Self {
            inner: open(scope)?,
            scope,
            uid: Uid::current().to_string(),
            dump_uid,
        })
    }

    fn select(&mut self, unit: &str) -> Result<()> {
        let j = &mut self.inner;
        j.process()?;
        j.match_flush()?;
        // Match journalctl -u, including trusted records about another unit.
        match self.scope {
            Scope::System => {
                let [direct, manager, object, dump] = SYSTEM_FIELDS;
                j.match_add(direct, unit)?
                    .match_or()?
                    .match_add(manager, unit)?
                    .match_add("_SYSTEMD_CGROUP", "/init.scope")?
                    .match_or()?
                    .match_add(object, unit)?
                    .match_add("_UID", "0")?
                    .match_or()?
                    .match_add(dump, unit)?
                    .match_add("MESSAGE_ID", "fc2e22bc6ee647b6b90729ab34a250b1")?
                    .match_add("_UID", "0")?;
                if let Some(uid) = &self.dump_uid {
                    j.match_add("_UID", uid.as_str())?;
                }
            }
            Scope::User => {
                for (i, field) in USER_FIELDS.iter().enumerate() {
                    if i > 0 {
                        j.match_or()?;
                    }
                    j.match_add(field, unit)?
                        .match_add("_UID", self.uid.as_str())?;
                    if i >= 2 {
                        j.match_add("_UID", "0")?;
                    }
                }
            }
        }
        j.seek_tail()?;
        Ok(())
    }

    fn previous(&mut self) -> Result<Option<LogEntry>> {
        while self.inner.previous()? != 0 {
            if let Some(field) = self.inner.get_data("MESSAGE")?
                && let Some(bytes) = field.value()
                && !bytes.is_empty()
            {
                let message = String::from_utf8_lossy(bytes).into_owned();
                return Ok(Some(LogEntry {
                    message,
                    timestamp: self.inner.timestamp()?,
                }));
            }
        }
        Ok(None)
    }

    /// Read the newest message for one unit.
    pub fn latest(&mut self, unit: &str) -> Result<Option<LogEntry>> {
        self.select(unit)?;
        self.previous()
    }

    /// Read up to limit messages, newest first.
    pub fn history(&mut self, unit: &str, limit: usize) -> Result<Vec<LogEntry>> {
        self.select(unit)?;
        std::iter::from_fn(|| self.previous().transpose())
            .take(limit)
            .collect()
    }
}

/// Track changes independently of reverse lookups.
pub(crate) struct Follower {
    inner: Native,
    fields: [&'static str; 4],
}

impl Follower {
    pub(crate) fn open(scope: Scope) -> Result<Self> {
        Self::from_tail(open(scope)?, scope)
    }

    fn from_tail(mut inner: Native, scope: Scope) -> Result<Self> {
        inner.seek_tail()?;
        inner.previous()?;
        let fields = match scope {
            Scope::System => SYSTEM_FIELDS,
            Scope::User => USER_FIELDS,
        };
        Ok(Self { inner, fields })
    }

    // Field values are hints only. Re-read each affected unit using the trusted filters.
    pub(crate) fn changed(&mut self, watched: &HashSet<String>) -> Result<HashSet<String>> {
        let mut changed = HashSet::new();
        for _ in 0..512 {
            if self.inner.next()? == 0 {
                if changed.is_empty() {
                    self.inner.wait(Some(Duration::from_millis(100)))?;
                }
                break;
            }
            for key in self.fields {
                if let Some(field) = self.inner.get_data(key)?
                    && let Some(bytes) = field.value()
                    && let Ok(unit) = std::str::from_utf8(bytes)
                    && watched.contains(unit)
                {
                    changed.insert(unit.to_owned());
                }
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires SYSTEMD_JOURNAL_REMOTE pointing to systemd-journal-remote"]
    fn follow_and_history_use_independent_cursors() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        use systemd::journal::OpenDirectoryOptions;
        let dir = std::env::temp_dir().join(format!("lsu-journal-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let append = |seq, fields: &str| {
            let mut child = Command::new(std::env::var_os("SYSTEMD_JOURNAL_REMOTE").unwrap())
                .arg("--output")
                .arg(dir.join("test.journal"))
                .arg("-")
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            writeln!(input, "__REALTIME_TIMESTAMP=175000000000000{seq}").unwrap();
            writeln!(input, "__MONOTONIC_TIMESTAMP=1111111{seq}").unwrap();
            writeln!(input, "_BOOT_ID=11111111111111111111111111111111").unwrap();
            writeln!(input, "{fields}\n").unwrap();
            drop(input);
            assert!(child.wait().unwrap().success());
        };
        let name = "demo.service";
        append(
            1,
            "_UID=1000\n_SYSTEMD_USER_UNIT=user.service\nMESSAGE=user",
        );
        append(2, "_SYSTEMD_UNIT=old.service\nMESSAGE=historical");
        let open = || {
            OpenDirectoryOptions::default()
                .open_directory(dir.to_str().unwrap())
                .unwrap()
        };
        let mut follower = Follower::from_tail(open(), Scope::System).unwrap();
        let open_reader = |scope| Journal {
            inner: open(),
            scope,
            uid: "1000".into(),
            dump_uid: None,
        };
        let mut user = open_reader(Scope::User);
        assert_eq!(
            user.latest("user.service").unwrap().unwrap().message,
            "user"
        );
        assert!(user.latest("old.service").unwrap().is_none());
        assert!(user.history("old.service", 3).unwrap().is_empty());

        let mut reader = open_reader(Scope::System);
        assert!(reader.latest(name).unwrap().is_none());
        assert!(reader.history(name, 3).unwrap().is_empty());
        append(3, "_SYSTEMD_UNIT=demo.service\nMESSAGE=first");
        assert_eq!(reader.latest(name).unwrap().unwrap().message, "first");
        append(
            4,
            "_SYSTEMD_CGROUP=/init.scope\nUNIT=demo.service\nMESSAGE=second",
        );
        append(5, "_UID=1000\nUNIT=demo.service\nMESSAGE=untrusted");
        let watched = HashSet::from(["old.service".to_string(), name.to_string()]);
        let changed = (0..10)
            .map(|_| follower.changed(&watched).unwrap())
            .find(|units| !units.is_empty());
        assert_eq!(changed, Some(HashSet::from([name.to_string()])));
        let history = reader.history(name, 3).unwrap();
        assert_eq!(
            history
                .iter()
                .map(|e| e.message.as_str())
                .collect::<Vec<_>>(),
            ["second", "first"]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
