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

#[cfg(not(test))]
pub(crate) use crate::bus::{Change, monitor, submit};
use crate::{cli::Config, systemd, types::SystemctlUnit};
#[cfg(feature = "debug_tui")]
pub(crate) use systemd::{action_for_start_stop_states, action_for_unit_file_state};
pub use systemd::{run_unit_action, select_enable_disable_action, select_start_stop_action};

/// List matching services, including uninstantiated unit files in the all-services view.
pub fn list(config: &Config) -> anyhow::Result<Vec<SystemctlUnit>> {
    let mut units = systemd::fetch_services(config.scope, systemd::should_fetch_all(config))?;
    if config.load_filter == "all" && config.active_filter == "all" && config.sub_filter == "all" {
        let files = systemd::fetch_unit_files(config.scope)?;
        units = systemd::merge_unit_file_entries(units, files);
    }
    Ok(systemd::filter_services(units, config))
}
