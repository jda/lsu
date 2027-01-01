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

//! Background worker spawning for list and detail data loading.

use std::{
    collections::{HashSet, VecDeque},
    sync::mpsc::{self, Receiver},
    thread,
};

#[cfg(feature = "debug_tui")]
use super::debug::{
    spawn_debug_action_resolution_worker, spawn_debug_detail_worker, spawn_debug_refresh_worker,
};
#[cfg(test)]
use crate::types::SortMode;
use crate::{
    cli::Config,
    journal::{Follower, Journal, LogEntry},
    rows::{build_rows, sort_rows},
    services::{list, select_enable_disable_action, select_start_stop_action},
    types::{
        ActionResolutionRequest, ConfirmationState, DetailLogEntry, Scope, UnitAction, UnitRow,
        WorkerMsg,
    },
};

#[cfg(not(test))]
pub(super) fn spawn_monitor(scope: Scope) -> Receiver<anyhow::Result<crate::services::Change>> {
    use crate::services::{Change, monitor};
    let (tx, rx) = mpsc::sync_channel(32);
    thread::spawn(move || {
        let result = monitor(scope, |event| match event {
            Change::Refresh => !matches!(
                tx.try_send(Ok(event)),
                Err(mpsc::TrySendError::Disconnected(_))
            ),
            Change::Job { .. } => tx.send(Ok(event)).is_ok(),
        });
        if let Err(e) = result {
            let _ = tx.send(Err(e));
        }
    });
    rx
}

/// Spawn a background worker that fetches units independently of journal access.
pub fn spawn_refresh_worker(config: Config) -> Receiver<WorkerMsg> {
    #[cfg(feature = "debug_tui")]
    if config.debug_tui {
        return spawn_debug_refresh_worker();
    }

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let units = match list(&config) {
            Ok(units) => units,
            Err(e) => {
                let _ = tx.send(WorkerMsg::Error(e.to_string()));
                return;
            }
        };

        let mut rows = build_rows(units);
        sort_rows(&mut rows, config.sort_mode);
        let _ = tx.send(WorkerMsg::UnitsLoaded(rows));
        let _ = tx.send(WorkerMsg::Finished);
    });
    rx
}

/// Prioritize the visible rows, skipping previews already present in the cache.
fn pending_units(units: &[String], offset: usize, loaded: &HashSet<String>) -> VecDeque<String> {
    let (before, visible) = units.split_at(offset.min(units.len()));
    visible
        .iter()
        .chain(before)
        .filter(|unit| !loaded.contains(*unit))
        .cloned()
        .collect()
}

enum Request {
    Watch(Vec<String>, usize),
    Scroll(usize),
}

pub(super) struct Previews {
    requests: mpsc::Sender<Request>,
    pub updates: Receiver<anyhow::Result<(String, String)>>,
}

impl Previews {
    pub fn spawn(scope: Scope) -> Self {
        let (requests, rx) = mpsc::channel();
        let (tx, updates) = mpsc::sync_channel(128);
        thread::spawn(move || {
            if let Err(e) = follow(scope, rx, &tx) {
                let _ = tx.send(Err(e));
            }
        });
        Self { requests, updates }
    }

    pub fn watch(&self, rows: &[UnitRow], offset: usize) {
        let _ = self.requests.send(Request::Watch(
            rows.iter().map(|r| r.unit.clone()).collect(),
            offset,
        ));
    }

    pub fn scroll(&self, offset: usize) {
        let _ = self.requests.send(Request::Scroll(offset));
    }
}

fn follow(
    scope: Scope,
    rx: Receiver<Request>,
    tx: &mpsc::SyncSender<anyhow::Result<(String, String)>>,
) -> anyhow::Result<()> {
    let mut follower = Follower::open(scope)?;
    let mut reader = Journal::open(scope)?;
    let mut units = Vec::new();
    let mut watched = HashSet::new();
    let mut loaded = HashSet::new();
    let mut pending = VecDeque::new();
    loop {
        match rx.try_recv() {
            Ok(Request::Watch(names, offset)) => {
                units = names;
                watched = units.iter().cloned().collect();
                loaded.retain(|u| watched.contains(u));
                pending = pending_units(&units, offset, &loaded);
            }
            Ok(Request::Scroll(offset)) => {
                if !pending.is_empty() {
                    pending = pending_units(&units, offset, &loaded);
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if let Some(unit) = pending.pop_front() {
            let message = reader
                .latest(&unit)?
                .map(|entry| single_line(&entry.message))
                .unwrap_or_default();
            loaded.insert(unit.clone());
            if tx.send(Ok((unit, message))).is_err() {
                return Ok(());
            }
        } else {
            for unit in follower.changed(&watched)? {
                loaded.remove(&unit);
                pending.push_back(unit);
            }
        }
    }
}

fn single_line(message: &str) -> String {
    message.lines().map(str::trim).collect::<Vec<_>>().join(" ")
}

fn detail_row(entry: LogEntry) -> DetailLogEntry {
    let utc = time::OffsetDateTime::from(entry.timestamp);
    let offset = time::UtcOffset::local_offset_at(utc).unwrap_or(time::UtcOffset::UTC);
    let local = utc.to_offset(offset);
    DetailLogEntry {
        time: format!(
            "{}T{:02}:{:02}:{:02}{:+03}{:02}",
            local.date(),
            local.hour(),
            local.minute(),
            local.second(),
            offset.whole_hours(),
            offset.minutes_past_hour().unsigned_abs()
        ),
        log: single_line(&entry.message),
    }
}

/// Spawn a background worker that loads detailed logs for one unit.
pub fn spawn_detail_worker(config: &Config, unit: String, request_id: u64) -> Receiver<WorkerMsg> {
    #[cfg(feature = "debug_tui")]
    if config.debug_tui {
        return spawn_debug_detail_worker(unit, request_id);
    }

    let (tx, rx) = mpsc::channel();
    let scope = config.scope;
    thread::spawn(move || {
        match Journal::open(scope).and_then(|mut journal| journal.history(&unit, 300)) {
            Ok(logs) => {
                let _ = tx.send(WorkerMsg::DetailLogsLoaded {
                    unit,
                    request_id,
                    logs: logs.into_iter().map(detail_row).collect(),
                });
            }
            Err(e) => {
                let _ = tx.send(WorkerMsg::DetailLogsError {
                    unit,
                    request_id,
                    error: e.to_string(),
                });
            }
        }
    });
    rx
}

fn resolve_action_confirmation(
    scope: crate::types::Scope,
    request: ActionResolutionRequest,
) -> anyhow::Result<ConfirmationState> {
    match request {
        ActionResolutionRequest::StartStop { unit } => {
            let action = select_start_stop_action(scope, &unit)?;
            Ok(match action {
                UnitAction::Stop => ConfirmationState::restart_or_stop(unit),
                _ => ConfirmationState::confirm_action(action, unit),
            })
        }
        ActionResolutionRequest::EnableDisable { unit } => {
            let action = select_enable_disable_action(scope, &unit)?;
            Ok(ConfirmationState::confirm_action(action, unit))
        }
    }
}

/// Spawn a background worker that resolves which unit-action prompt should be shown.
pub fn spawn_action_resolution_worker(
    config: &Config,
    request: ActionResolutionRequest,
) -> Receiver<WorkerMsg> {
    #[cfg(feature = "debug_tui")]
    if config.debug_tui {
        return spawn_debug_action_resolution_worker(request);
    }

    let (tx, rx) = mpsc::channel();
    let scope = config.scope;
    thread::spawn(move || {
        let unit = request.unit().to_string();
        match resolve_action_confirmation(scope, request) {
            Ok(confirmation) => {
                let _ = tx.send(WorkerMsg::ActionConfirmationReady { unit, confirmation });
            }
            Err(e) => {
                let _ = tx.send(WorkerMsg::ActionResolutionError {
                    unit,
                    error: e.to_string(),
                });
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn refresh_worker_emits_units_then_finished_with_stubbed_backends() {
        let cfg = Config {
            load_filter: "loaded".to_string(),
            active_filter: "active".to_string(),
            sub_filter: "running".to_string(),
            show_help: false,
            show_version: false,
            debug_tui: false,
            scope: Scope::System,
            sort_mode: SortMode::Name,
        };
        let rx = spawn_refresh_worker(cfg);
        match rx
            .recv_timeout(Duration::from_millis(500))
            .expect("first msg")
        {
            WorkerMsg::UnitsLoaded(rows) => assert!(rows.is_empty()),
            other => panic!("expected UnitsLoaded, got {other:?}"),
        }
        match rx
            .recv_timeout(Duration::from_millis(500))
            .expect("second msg")
        {
            WorkerMsg::Finished => {}
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn scroll_prioritizes_visible_units_and_skips_cached_rows() {
        let units = ["a", "b", "c", "d"].map(String::from);
        let loaded = HashSet::from([String::from("b")]);
        assert_eq!(pending_units(&units, 2, &loaded), ["c", "d", "a"]);
    }

    #[test]
    fn multiline_message_is_one_detail_row() {
        let row = detail_row(LogEntry {
            timestamp: std::time::UNIX_EPOCH,
            message: "one\ntwo".into(),
        });
        assert_eq!(row.log, "one two");
        assert_eq!(row.time.len(), 24);
    }

    #[test]
    fn refresh_worker_emits_error_when_systemd_fetch_fails() {
        let cfg = Config {
            load_filter: "loaded".to_string(),
            active_filter: "active".to_string(),
            sub_filter: "running".to_string(),
            show_help: false,
            show_version: false,
            debug_tui: false,
            scope: Scope::User,
            sort_mode: SortMode::Name,
        };
        let rx = spawn_refresh_worker(cfg);
        match rx
            .recv_timeout(Duration::from_millis(500))
            .expect("error msg")
        {
            WorkerMsg::Error(msg) => assert!(msg.contains("systemd test error")),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn preview_worker_caches_empty_results_and_loads_new_units() {
        let previews = Previews::spawn(Scope::System);
        let mut units = vec!["lsu-test-missing.service".to_string()];
        for i in 0..2 {
            previews
                .requests
                .send(Request::Watch(units.clone(), 0))
                .unwrap();
            let (unit, text) = previews
                .updates
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            assert_eq!(unit, units[i]);
            assert!(text.is_empty());
            units.push("lsu-test-added.service".into());
        }
        previews.scroll(1);
        previews.watch(&[], 0);
    }

    #[test]
    fn history_preserves_request_id_on_empty_result() {
        let config = crate::cli::parse_args(["lsu".to_string()]).unwrap();
        let rx = spawn_detail_worker(&config, "lsu-test-missing.service".into(), 7);
        assert!(
            matches!(rx.recv_timeout(Duration::from_secs(3)),Ok(WorkerMsg::DetailLogsLoaded { request_id:7, logs,.. }) if logs.is_empty())
        );
    }

    #[test]
    fn action_resolution_worker_resolves_start_stop_from_active_state() {
        let rx = spawn_action_resolution_worker(
            &Config {
                load_filter: "loaded".to_string(),
                active_filter: "active".to_string(),
                sub_filter: "running".to_string(),
                show_help: false,
                show_version: false,
                debug_tui: false,
                scope: Scope::System,
                sort_mode: SortMode::Name,
            },
            ActionResolutionRequest::StartStop {
                unit: "running.service".to_string(),
            },
        );
        match rx
            .recv_timeout(Duration::from_millis(500))
            .expect("resolution msg")
        {
            WorkerMsg::ActionConfirmationReady { unit, confirmation } => {
                assert_eq!(unit, "running.service");
                assert_eq!(confirmation, ConfirmationState::restart_or_stop(unit));
            }
            other => panic!("expected ActionConfirmationReady, got {other:?}"),
        }
    }

    #[test]
    fn action_resolution_worker_treats_refreshing_units_as_running() {
        let rx = spawn_action_resolution_worker(
            &Config {
                load_filter: "loaded".to_string(),
                active_filter: "active".to_string(),
                sub_filter: "running".to_string(),
                show_help: false,
                show_version: false,
                debug_tui: false,
                scope: Scope::System,
                sort_mode: SortMode::Name,
            },
            ActionResolutionRequest::StartStop {
                unit: "refreshing.service".to_string(),
            },
        );
        match rx
            .recv_timeout(Duration::from_millis(500))
            .expect("resolution msg")
        {
            WorkerMsg::ActionConfirmationReady { unit, confirmation } => {
                assert_eq!(unit, "refreshing.service");
                assert_eq!(confirmation, ConfirmationState::restart_or_stop(unit));
            }
            other => panic!("expected ActionConfirmationReady, got {other:?}"),
        }
    }

    #[test]
    fn action_resolution_worker_uses_live_start_stop_lookup() {
        let rx = spawn_action_resolution_worker(
            &Config {
                load_filter: "loaded".to_string(),
                active_filter: "active".to_string(),
                sub_filter: "running".to_string(),
                show_help: false,
                show_version: false,
                debug_tui: false,
                scope: Scope::System,
                sort_mode: SortMode::Name,
            },
            ActionResolutionRequest::StartStop {
                unit: "stopped.service".to_string(),
            },
        );
        match rx
            .recv_timeout(Duration::from_millis(500))
            .expect("resolution msg")
        {
            WorkerMsg::ActionConfirmationReady { unit, confirmation } => {
                assert_eq!(unit, "stopped.service");
                assert_eq!(
                    confirmation,
                    ConfirmationState::confirm_action(UnitAction::Start, unit)
                );
            }
            other => panic!("expected ActionConfirmationReady, got {other:?}"),
        }
    }

    #[test]
    fn action_resolution_worker_rejects_non_loadable_start_targets() {
        let rx = spawn_action_resolution_worker(
            &Config {
                load_filter: "loaded".to_string(),
                active_filter: "active".to_string(),
                sub_filter: "running".to_string(),
                show_help: false,
                show_version: false,
                debug_tui: false,
                scope: Scope::System,
                sort_mode: SortMode::Name,
            },
            ActionResolutionRequest::StartStop {
                unit: "masked.service".to_string(),
            },
        );
        match rx
            .recv_timeout(Duration::from_millis(500))
            .expect("resolution msg")
        {
            WorkerMsg::ActionResolutionError { unit, error } => {
                assert_eq!(unit, "masked.service");
                assert_eq!(error, "load state 'masked' does not support start");
            }
            other => panic!("expected ActionResolutionError, got {other:?}"),
        }
    }

    #[test]
    fn action_resolution_worker_resolves_enable_disable_and_errors() {
        let cfg = Config {
            load_filter: "loaded".to_string(),
            active_filter: "active".to_string(),
            sub_filter: "running".to_string(),
            show_help: false,
            show_version: false,
            debug_tui: false,
            scope: Scope::System,
            sort_mode: SortMode::Name,
        };

        let rx = spawn_action_resolution_worker(
            &cfg,
            ActionResolutionRequest::EnableDisable {
                unit: "enabled.service".to_string(),
            },
        );
        match rx
            .recv_timeout(Duration::from_millis(500))
            .expect("enable/disable resolution msg")
        {
            WorkerMsg::ActionConfirmationReady { unit, confirmation } => {
                assert_eq!(unit, "enabled.service");
                assert_eq!(
                    confirmation,
                    ConfirmationState::confirm_action(UnitAction::Disable, unit)
                );
            }
            other => panic!("expected ActionConfirmationReady, got {other:?}"),
        }

        let runtime_rx = spawn_action_resolution_worker(
            &cfg,
            ActionResolutionRequest::EnableDisable {
                unit: "enabled-runtime.service".to_string(),
            },
        );
        match runtime_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("runtime enable/disable resolution msg")
        {
            WorkerMsg::ActionConfirmationReady { unit, confirmation } => {
                assert_eq!(unit, "enabled-runtime.service");
                assert_eq!(
                    confirmation,
                    ConfirmationState::confirm_action(UnitAction::DisableRuntime, unit)
                );
            }
            other => panic!("expected ActionConfirmationReady, got {other:?}"),
        }

        let err_rx = spawn_action_resolution_worker(
            &cfg,
            ActionResolutionRequest::EnableDisable {
                unit: "static.service".to_string(),
            },
        );
        match err_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("resolution error msg")
        {
            WorkerMsg::ActionResolutionError { unit, error } => {
                assert_eq!(unit, "static.service");
                assert!(error.contains("does not support enable/disable"));
            }
            other => panic!("expected ActionResolutionError, got {other:?}"),
        }
    }

    #[test]
    fn refresh_worker_includes_unit_file_entries_when_installed_flag_set() {
        let cfg = Config {
            load_filter: "all".to_string(),
            active_filter: "all".to_string(),
            sub_filter: "all".to_string(),
            show_help: false,
            show_version: false,
            debug_tui: false,
            scope: Scope::System,
            sort_mode: SortMode::Status,
        };
        let rx = spawn_refresh_worker(cfg);
        match rx
            .recv_timeout(Duration::from_millis(500))
            .expect("units msg")
        {
            WorkerMsg::UnitsLoaded(rows) => {
                assert!(
                    rows.iter().any(|r| r.unit == "unloaded.service"),
                    "unit-file-only entry should appear"
                );
                assert!(
                    rows.iter().any(|r| r.unit == "a.service"),
                    "existing entry should still appear"
                );
                let unloaded = rows.iter().find(|r| r.unit == "unloaded.service").unwrap();
                assert_eq!(unloaded.load, "stub");
                assert_eq!(unloaded.active, "inactive");
                assert_eq!(unloaded.sub, "dead");
            }
            other => panic!("expected UnitsLoaded, got {other:?}"),
        }
    }

    #[test]
    fn refresh_worker_emits_error_when_unit_file_fetch_fails() {
        let cfg = Config {
            load_filter: "all".to_string(),
            active_filter: "all".to_string(),
            sub_filter: "all".to_string(),
            show_help: false,
            show_version: false,
            debug_tui: false,
            scope: Scope::User,
            sort_mode: SortMode::Status,
        };
        let rx = spawn_refresh_worker(cfg);
        match rx
            .recv_timeout(Duration::from_millis(500))
            .expect("error msg")
        {
            WorkerMsg::Error(msg) => {
                assert!(
                    msg.contains("test error"),
                    "should propagate fetch error: {msg}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[cfg(feature = "debug_tui")]
    #[test]
    fn refresh_worker_uses_debug_source_when_enabled() {
        let cfg = Config {
            load_filter: "loaded".to_string(),
            active_filter: "active".to_string(),
            sub_filter: "running".to_string(),
            show_help: false,
            show_version: false,
            debug_tui: true,
            scope: Scope::User,
            sort_mode: SortMode::Name,
        };
        let rx = spawn_refresh_worker(cfg);
        match rx
            .recv_timeout(Duration::from_millis(500))
            .expect("first msg")
        {
            WorkerMsg::UnitsLoaded(rows) => {
                assert!(!rows.is_empty());
                assert!(rows.iter().all(|row| row.unit.starts_with("debug-")));
            }
            other => panic!("expected UnitsLoaded, got {other:?}"),
        }
    }

    #[cfg(feature = "debug_tui")]
    #[test]
    fn action_workers_use_debug_backend_when_enabled() {
        let cfg = Config {
            load_filter: "loaded".to_string(),
            active_filter: "active".to_string(),
            sub_filter: "running".to_string(),
            show_help: false,
            show_version: false,
            debug_tui: true,
            scope: Scope::User,
            sort_mode: SortMode::Name,
        };

        let resolution_rx = spawn_action_resolution_worker(
            &cfg,
            ActionResolutionRequest::StartStop {
                unit: "debug-api-gateway.service".to_string(),
            },
        );
        match resolution_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("resolution msg")
        {
            WorkerMsg::ActionConfirmationReady { unit, confirmation } => {
                assert_eq!(unit, "debug-api-gateway.service");
                assert_eq!(confirmation, ConfirmationState::restart_or_stop(unit));
            }
            other => panic!("expected ActionConfirmationReady, got {other:?}"),
        }
    }
}
