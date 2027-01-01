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

//! Native systemd manager calls and state notifications.

use crate::{
    agent::{Agent, terminal_required},
    systemd::{action_for_start_stop_states, action_for_unit_file_state},
    types::{Scope, SystemctlUnit, UnitAction, UnitFileEntry},
};
use anyhow::{Context, Result, bail};
use nix::{
    errno::Errno,
    sys::statvfs::{FsFlags, statvfs},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};
use zbus::{
    MatchRule, Message,
    blocking::{MessageIterator, Proxy, connection::Builder, fdo::DBusProxy},
    message::Type,
    proxy::MethodFlags,
    zvariant::{OwnedObjectPath, OwnedValue},
};

#[cfg(test)]
const NAME: &str = "org.example.lsu.TestManager";
#[cfg(not(test))]
const NAME: &str = "org.freedesktop.systemd1";
const ROOT: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const UNIT: &str = "org.freedesktop.systemd1.Unit";
type UnitInfo = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);
type FileChanges = Vec<(String, String, String)>;

const DEFAULT_CMD_TIMEOUT_SECS: u64 = 5;
fn read_timeout() -> Duration {
    let secs = std::env::var("LSU_CMD_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_CMD_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

fn manager(scope: Scope, timeout: Duration) -> Result<Proxy<'static>> {
    let builder = match scope {
        Scope::System => Builder::system()?,
        Scope::User => Builder::session()?,
    };
    let connection = builder.method_timeout(timeout).build()?;
    Ok(Proxy::new_owned(connection, NAME, ROOT, MANAGER)?)
}

/// List loaded services, optionally restricting the result to running services.
pub fn fetch_services(scope: Scope, show_all: bool) -> Result<Vec<SystemctlUnit>> {
    let states: &[&str] = if show_all { &[] } else { &["running"] };
    let rows: Vec<UnitInfo> = manager(scope, read_timeout())?
        .call("ListUnitsByPatterns", &(states, &["*.service"][..]))?;
    Ok(rows
        .into_iter()
        .map(|(unit, description, load, active, sub, ..)| SystemctlUnit {
            unit,
            description,
            load,
            active,
            sub,
        })
        .collect())
}

/// Read installed service files. The manager returns absolute file paths.
pub fn fetch_unit_files(scope: Scope) -> Result<Vec<UnitFileEntry>> {
    let states: &[&str] = &[];
    let rows: Vec<(String, String)> = manager(scope, read_timeout())?
        .call("ListUnitFilesByPatterns", &(states, &["*.service"][..]))?;
    rows.into_iter()
        .map(|(path, state)| {
            let unit_file = Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .context("invalid service file path")?
                .to_owned();
            Ok(UnitFileEntry {
                unit_file,
                state,
                preset: None,
            })
        })
        .collect()
}

/// Resolve the action using one property snapshot, including installed but unloaded units.
pub fn select_start_stop_action(scope: Scope, unit: &str) -> Result<UnitAction> {
    let manager = manager(scope, read_timeout())?;
    let path: OwnedObjectPath = manager.call("LoadUnit", &(unit,))?;
    let properties = Proxy::new(
        manager.connection(),
        NAME,
        path,
        "org.freedesktop.DBus.Properties",
    )?;
    let values: HashMap<String, OwnedValue> = properties.call("GetAll", &(UNIT,))?;
    let state = |key: &str| -> Result<&str> {
        values
            .get(key)
            .and_then(|v| <&str>::try_from(v).ok())
            .with_context(|| format!("missing or invalid {key}"))
    };
    action_for_start_stop_states(state("ActiveState")?, state("LoadState")?)
}

/// Resolve persistent and runtime enablement via the manager.
pub fn select_enable_disable_action(scope: Scope, unit: &str) -> Result<UnitAction> {
    let state: String = manager(scope, read_timeout())?.call("GetUnitFileState", &(unit,))?;
    let action = action_for_unit_file_state(&state)?;
    check_enablement_mount(scope, action)?;
    Ok(action)
}

fn enablement_dir(scope: Scope, action: UnitAction) -> Option<PathBuf> {
    let runtime = match action {
        UnitAction::Enable | UnitAction::Disable => false,
        UnitAction::DisableRuntime => true,
        UnitAction::Start | UnitAction::Stop | UnitAction::Restart => return None,
    };
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    match (scope, runtime) {
        (Scope::System, false) => Some("/etc/systemd/system".into()),
        (Scope::System, true) => Some("/run/systemd/system".into()),
        (Scope::User, false) => Some(
            absolute("XDG_CONFIG_HOME")
                .or_else(|| absolute("HOME").map(|home| home.join(".config")))?
                .join("systemd/user"),
        ),
        (Scope::User, true) => Some(absolute("XDG_RUNTIME_DIR")?.join("systemd/user")),
    }
}

// The manager can create missing directories. Only a confirmed read-only mount blocks the request.
fn read_only_mount(directory: &Path) -> bool {
    for path in directory.ancestors() {
        match statvfs(path) {
            Ok(fs) => return fs.flags().contains(FsFlags::ST_RDONLY),
            Err(Errno::ENOENT) => continue,
            Err(_) => return false,
        }
    }
    false
}

fn check_enablement_mount(scope: Scope, action: UnitAction) -> Result<()> {
    if let Some(dir) = enablement_dir(scope, action)
        && read_only_mount(&dir)
    {
        bail!("read-only filesystem at {}", dir.display())
    }
    Ok(())
}

/// Submit a confirmed service action.
pub fn run_unit_action(scope: Scope, unit: &str, action: UnitAction) -> Result<()> {
    submit(scope, unit, action).map(drop)
}

pub(crate) fn submit(scope: Scope, unit: &str, action: UnitAction) -> Result<Option<String>> {
    check_enablement_mount(scope, action)?;
    let manager = manager(scope, Duration::from_secs(120))?;
    let agent = Agent::start(scope)?;
    // Without a terminal agent, never ask a remote desktop to authorize the call.
    let interactive = agent.is_some() || !terminal_required(scope);
    let result = execute(&manager, unit, action, interactive);
    if interactive {
        result
    } else {
        result.context("pkttyagent unavailable, interactive authorization disabled")
    }
}

fn execute(
    manager: &Proxy<'_>,
    unit: &str,
    action: UnitAction,
    interactive: bool,
) -> Result<Option<String>> {
    let flags = if interactive {
        MethodFlags::AllowInteractiveAuth.into()
    } else {
        Default::default()
    };
    let files = &[unit][..];
    match action {
        UnitAction::Enable => {
            let _: Option<(bool, FileChanges)> =
                manager.call_with_flags("EnableUnitFiles", flags, &(files, false, false))?;
        }
        UnitAction::Disable | UnitAction::DisableRuntime => {
            let _: Option<FileChanges> = manager.call_with_flags(
                "DisableUnitFiles",
                flags,
                &(files, action.uses_runtime_flag()),
            )?;
        }
        UnitAction::Start | UnitAction::Stop | UnitAction::Restart => {
            let method = match action {
                UnitAction::Start => "StartUnit",
                UnitAction::Stop => "StopUnit",
                _ => "RestartUnit",
            };
            let job: OwnedObjectPath = manager
                .call_with_flags(method, flags, &(unit, "replace"))?
                .context("missing job path")?;
            return Ok(Some(job.to_string()));
        }
    }
    let _: Option<()> = manager
        .call_with_flags("Reload", flags, &())
        .context("unit file request accepted but manager reload failed")?;
    let state: String = manager
        .call("GetUnitFileState", &(unit,))
        .context("could not verify unit file state after reload")?;
    let verified = if action == UnitAction::Enable {
        state == "enabled"
    } else {
        matches!(
            state.as_str(),
            "disabled" | "static" | "indirect" | "masked" | "masked-runtime"
        )
    };
    if !verified {
        bail!("systemd reports unit file state '{state}' after reload")
    }
    Ok(None)
}

#[derive(Debug, PartialEq)]
pub(crate) enum Change {
    Refresh,
    Job { path: String, result: String },
}

fn change(msg: &Message) -> Result<Option<Change>> {
    let header = msg.header();
    let interface = header.interface().map(|v| v.as_str());
    let member = header.member().map(|v| v.as_str());
    let body = msg.body();
    match (interface, member) {
        (Some(MANAGER), Some("UnitNew" | "UnitRemoved")) => {
            let (unit, _): (&str, OwnedObjectPath) = body.deserialize()?;
            if !unit.ends_with(".service") {
                return Ok(None);
            }
        }
        (Some(MANAGER), Some("UnitFilesChanged" | "Reloading")) => {}
        (Some(MANAGER), Some("JobRemoved")) => {
            let (_, path, unit, result): (u32, OwnedObjectPath, &str, String) =
                body.deserialize()?;
            if unit.ends_with(".service") {
                return Ok(Some(Change::Job {
                    path: path.to_string(),
                    result,
                }));
            }
            return Ok(None);
        }
        (Some("org.freedesktop.DBus.Properties"), Some("PropertiesChanged")) => {
            if !header
                .path()
                .is_some_and(|p| p.as_str().ends_with("_2eservice"))
            {
                return Ok(None);
            }
            let (iface, changed, invalidated): (&str, HashMap<&str, OwnedValue>, Vec<&str>) =
                body.deserialize()?;
            if iface != UNIT
                || !["ActiveState", "SubState", "LoadState", "Description"]
                    .iter()
                    .any(|key| changed.contains_key(key) || invalidated.contains(key))
            {
                return Ok(None);
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(Change::Refresh))
}

pub(crate) fn monitor(scope: Scope, mut notify: impl FnMut(Change) -> bool) -> Result<()> {
    let manager = manager(scope, read_timeout())?;
    let conn = manager.connection();
    let bus = DBusProxy::new(conn)?;
    let owner_change = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .arg(0, NAME)?
        .build();
    bus.add_match_rule(owner_change.clone())?;
    let owner = bus.get_name_owner(NAME.try_into()?)?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(owner.as_str())?
        .path_namespace(ROOT)?
        .build();
    bus.add_match_rule(rule.clone())?;
    let signals = MessageIterator::from(conn);
    manager.call::<_, _, ()>("Subscribe", &())?;
    // Request the first snapshot only after subscriptions are active.
    if !notify(Change::Refresh) {
        return Ok(());
    }
    for signal in signals {
        let signal = signal?;
        if owner_change.matches(&signal)?
            && signal
                .header()
                .sender()
                .is_some_and(|sender| sender.as_str() == "org.freedesktop.DBus")
        {
            bail!("systemd manager changed")
        }
        if rule.matches(&signal)?
            && let Some(event) = change(&signal)?
            && !notify(event)
        {
            return Ok(());
        }
    }
    bail!("systemd signal stream disconnected")
}

#[cfg(test)]
mod tests;
