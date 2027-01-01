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
    systemd::{action_for_start_stop_states, action_for_unit_file_state},
    types::{Scope, SystemctlUnit, UnitAction, UnitFileEntry},
};
use anyhow::{Context, Result};
use std::{collections::HashMap, path::Path, time::Duration};
use zbus::{
    blocking::{Proxy, connection::Builder},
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
    action_for_unit_file_state(&state)
}

#[cfg(test)]
mod tests;
