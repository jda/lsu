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
    fdo,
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

struct Manager {
    reloads: usize,
}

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
        match self.reloads {
            0 => "enabled-runtime",
            2 => "disabled",
            _ => "enabled",
        }
    }
    fn start_unit(&self, name: &str, mode: &str, #[zbus(header)] h: Header<'_>) -> OwnedObjectPath {
        assert!(interactive(h));
        assert_eq!((name, mode), (DEMO, "replace"));
        JOB.try_into().unwrap()
    }
    fn stop_unit(&self, name: &str, mode: &str, #[zbus(header)] h: Header<'_>) -> OwnedObjectPath {
        self.start_unit(name, mode, h)
    }
    fn restart_unit(
        &self,
        _name: &str,
        _mode: &str,
        #[zbus(header)] h: Header<'_>,
    ) -> fdo::Result<OwnedObjectPath> {
        assert!(interactive(h));
        Err(fdo::Error::AccessDenied("test denial".into()))
    }
    fn enable_unit_files(
        &self,
        names: Vec<String>,
        runtime: bool,
        force: bool,
        #[zbus(header)] h: Header<'_>,
    ) -> (bool, FileChanges) {
        assert!(interactive(h));
        assert_eq!(names, [DEMO]);
        assert!(!runtime && !force);
        (true, vec![])
    }
    fn disable_unit_files(
        &self,
        names: Vec<String>,
        runtime: bool,
        #[zbus(header)] h: Header<'_>,
    ) -> FileChanges {
        assert!(interactive(h));
        assert_eq!(names, [DEMO]);
        assert_eq!(runtime, self.reloads == 1);
        vec![]
    }
    fn reload(&mut self, #[zbus(header)] h: Header<'_>) -> fdo::Result<()> {
        assert!(interactive(h));
        self.reloads += 1;
        if self.reloads == 3 {
            return Err(fdo::Error::AccessDenied("test reload denial".into()));
        }
        Ok(())
    }
}

#[test]
#[ignore = "run under dbus-run-session with a private session bus"]
fn private_manager() -> Result<()> {
    // Test builds address a dedicated name even on a bus with a running manager.
    let server = Builder::session()?
        .serve_at(ROOT, Manager { reloads: 0 })?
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
    let path = submit(scope, DEMO, UnitAction::Start)?.unwrap();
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

    run_unit_action(scope, DEMO, UnitAction::Stop)?;
    assert!(
        submit(scope, DEMO, UnitAction::Restart)
            .unwrap_err()
            .to_string()
            .contains("test denial")
    );
    assert!(submit(scope, DEMO, UnitAction::Enable)?.is_none());
    assert!(submit(scope, DEMO, UnitAction::DisableRuntime)?.is_none());
    let err = submit(scope, DEMO, UnitAction::Disable).unwrap_err();
    assert!(
        err.to_string()
            .contains("unit file request accepted but manager reload failed")
    );
    // A successful D-Bus reply alone does not prove the unit was disabled.
    let err = submit(scope, DEMO, UnitAction::Disable).unwrap_err();
    assert!(err.to_string().contains("unit file state 'enabled'"));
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

#[test]
fn only_file_actions_check_their_target_mount() {
    for action in [UnitAction::Start, UnitAction::Stop, UnitAction::Restart] {
        assert!(enablement_dir(Scope::System, action).is_none());
    }
    for action in [UnitAction::Enable, UnitAction::Disable] {
        assert_eq!(
            enablement_dir(Scope::System, action).unwrap(),
            Path::new("/etc/systemd/system")
        );
    }
    assert_eq!(
        enablement_dir(Scope::System, UnitAction::DisableRuntime).unwrap(),
        Path::new("/run/systemd/system")
    );
}

#[test]
fn mount_check_follows_symlinks_and_missing_subdirectories() {
    let dir = std::env::temp_dir().join(format!("lsu-mount-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let link = dir.join("units");
    let target = if Path::new("/sys").is_dir() {
        "/sys"
    } else {
        "/"
    };
    std::os::unix::fs::symlink(target, &link).unwrap();
    let expected = statvfs(target)
        .unwrap()
        .flags()
        .contains(FsFlags::ST_RDONLY);
    assert_eq!(read_only_mount(&link.join("missing/child")), expected);
    assert!(!read_only_mount(&dir.join("missing/child")));
    std::fs::remove_dir_all(dir).unwrap();
}
