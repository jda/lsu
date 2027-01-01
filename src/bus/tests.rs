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

use super::*;
use std::{sync::mpsc, thread};
use zbus::{
    message::{Flags, Header},
    zvariant::{ObjectPath, Value},
};

const DEMO: &str = "demo.service";
const PATH: &str = "/org/freedesktop/systemd1/unit/demo_2eservice";
const JOB: &str = "/org/freedesktop/systemd1/job/7";

struct Unit;

#[zbus::interface(name = "org.freedesktop.systemd1.Unit")]
impl Unit {
    #[zbus(property)]
    fn active_state(&self) -> &str {
        "active"
    }
    #[zbus(property)]
    fn load_state(&self) -> &str {
        "loaded"
    }
}

struct Manager;

fn interactive(h: Header<'_>) -> bool {
    h.primary().flags().contains(Flags::AllowInteractiveAuth)
}

#[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
impl Manager {
    fn subscribe(&self) {}
    fn list_units_by_patterns(
        &self,
        states: Vec<String>,
        patterns: Vec<String>,
        #[zbus(header)] h: Header<'_>,
    ) -> Vec<UnitInfo> {
        assert!(!interactive(h));
        assert_eq!(states, ["running"]);
        assert_eq!(patterns, ["*.service"]);
        vec![(
            DEMO.into(),
            "demo".into(),
            "loaded".into(),
            "active".into(),
            "running".into(),
            String::new(),
            PATH.try_into().unwrap(),
            0,
            String::new(),
            "/".try_into().unwrap(),
        )]
    }
    fn list_unit_files_by_patterns(
        &self,
        states: Vec<String>,
        patterns: Vec<String>,
    ) -> Vec<(String, String)> {
        assert!(states.is_empty());
        assert_eq!(patterns, ["*.service"]);
        vec![(
            format!("/etc/systemd/user/{DEMO}"),
            "enabled-runtime".into(),
        )]
    }
    fn load_unit(&self, name: &str) -> OwnedObjectPath {
        assert_eq!(name, DEMO);
        PATH.try_into().unwrap()
    }
    fn get_unit_file_state(&self, name: &str) -> &str {
        assert_eq!(name, DEMO);
        "enabled-runtime"
    }
}

#[test]
#[ignore = "run under dbus-run-session with a private session bus"]
fn private_manager() -> Result<()> {
    // Test builds address a dedicated name even on a bus with a running manager.
    let server = Builder::session()?
        .serve_at(ROOT, Manager)?
        .serve_at(PATH, Unit)?
        .name(NAME)?
        .build()?;
    let scope = Scope::User;
    let (tx, rx) = mpsc::channel();
    let listener = thread::spawn(move || monitor(scope, |event| tx.send(event).is_ok()));
    let receive = || rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(receive(), Change::Refresh);
    assert_eq!(fetch_services(scope, false)?[0].unit, DEMO);
    assert_eq!(fetch_unit_files(scope)?[0].unit_file, DEMO);
    assert_eq!(select_start_stop_action(scope, DEMO)?, UnitAction::Stop);
    assert_eq!(
        select_enable_disable_action(scope, DEMO)?,
        UnitAction::DisableRuntime
    );
    let changes = HashMap::from([("ActiveState", Value::from("inactive"))]);
    let invalidated: Vec<&str> = vec![];
    server.emit_signal(
        None::<&str>,
        PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        &(UNIT, changes, invalidated),
    )?;
    assert_eq!(receive(), Change::Refresh);
    let path = JOB.to_string();
    server.emit_signal(
        None::<&str>,
        ROOT,
        MANAGER,
        "JobRemoved",
        &(7u32, ObjectPath::try_from(JOB)?, DEMO, "failed"),
    )?;
    assert_eq!(
        receive(),
        Change::Job {
            path,
            result: "failed".into()
        }
    );

    server.release_name(NAME)?;
    assert!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap_err()
            == mpsc::RecvTimeoutError::Disconnected
    );
    assert!(
        listener
            .join()
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("manager changed")
    );
    Ok(())
}
