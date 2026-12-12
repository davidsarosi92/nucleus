// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! nucleus as a Windows service (PLAN.md §M14.35 SV3): the server run under
//! the Service Control Manager's dispatcher, its status reported, and
//! services installed, queried, started, stopped and removed.
//!
//! The SCM's calls need `unsafe`, which nucleus's modules forbid: they go
//! through the `windows-service` crate (Mullvad's, MIT or Apache-2.0),
//! whose unsafe code is its own.  On other systems every call answers that
//! there is no Service Control Manager (systemd and launchd need no calls:
//! `nucleus service` writes their files).

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How a service starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// When the system starts.
    Auto,
    /// When someone starts it.
    Manual,
    /// Not at all.
    Disabled,
}

impl Start {
    /// `auto`, `manual` or `disabled`.
    pub fn parse(s: &str) -> Option<Start> {
        match s {
            "auto" => Some(Start::Auto),
            "manual" => Some(Start::Manual),
            "disabled" => Some(Start::Disabled),
            _ => None,
        }
    }

    /// The name [`Start::parse`] reads.
    pub fn name(self) -> &'static str {
        match self {
            Start::Auto => "auto",
            Start::Manual => "manual",
            Start::Disabled => "disabled",
        }
    }
}

/// A service to install.
#[derive(Clone, Debug)]
pub struct Definition {
    /// The service's name (`nucleus`, `nucleus-<instance>`).
    pub name: String,
    /// The name the system's tools show.
    pub display_name: String,
    /// What it is, as the system's tools show it.
    pub description: String,
    /// The program.
    pub executable: PathBuf,
    /// Its arguments.
    pub arguments: Vec<OsString>,
    /// The account it runs as; `None`: the virtual account
    /// `NT SERVICE\<name>` (no password, the least rights, a SID of its
    /// own for the data's ACL).
    pub account: Option<String>,
    /// How it starts.
    pub start: Start,
}

/// Where a service is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Not running.
    Stopped,
    /// Starting.
    Starting,
    /// Running.
    Running,
    /// Stopping.
    Stopping,
    /// Paused, or pausing or continuing (nucleus does not pause).
    Paused,
}

/// A service installed, as the SCM has it.
#[derive(Clone, Debug)]
pub struct Installed {
    /// The command line it runs.
    pub command_line: String,
    /// The account it runs as.
    pub account: Option<String>,
    /// How it starts (`None`: a driver's start type).
    pub start: Option<Start>,
    /// Where it is.
    pub state: State,
    /// Its exit code when it last stopped with an error.
    pub exit_code: Option<u32>,
    /// Its process, while it runs.
    pub process_id: Option<u32>,
}

/// The service's status, told to the SCM.
#[derive(Clone)]
pub struct Status {
    #[cfg(windows)]
    handle: windows_service::service_control_handler::ServiceStatusHandle,
}

/// What a service's body returns when the server stops by returning: the
/// exit code the SCM is told (0: none).
pub type Body = Box<dyn FnOnce(Status) -> u32 + Send>;

/// Runs this process as the service `name`: the SCM's dispatcher on this
/// thread until the service stops, `body` on the service's own thread,
/// `stop` called when the SCM asks it to stop or the system shuts down.
/// `body` reports [`Status::running`] once it serves; when it returns, its
/// code is reported as the service's exit code.  An error if this process
/// was not started by the SCM.
pub fn run(name: &str, stop: Arc<dyn Fn() + Send + Sync>, body: Body) -> Result<(), String> {
    imp::run(name, stop, body)
}

/// Whether this process may install services (an administrator's): an
/// error saying so if not.
pub fn can_install() -> Result<(), String> {
    imp::can_install()
}

/// The service `name` as installed, or `None`.
pub fn query(name: &str) -> Result<Option<Installed>, String> {
    imp::query(name)
}

/// Creates the service or, installed already, changes it to `def`: its
/// command line, account, start type and description; restarted after a
/// crash (5 s, 10 s, 30 s, the count reset after a day) but not after it
/// reported an error itself.
pub fn install(def: &Definition) -> Result<(), String> {
    imp::install(def)
}

/// Starts the service `name` (running already: nothing).
pub fn start(name: &str) -> Result<(), String> {
    imp::start(name)
}

/// Stops the service `name` and waits up to `wait` until it has stopped
/// (stopped already: nothing).
pub fn stop(name: &str, wait: Duration) -> Result<(), String> {
    imp::stop(name, wait)
}

/// Stops the service `name` (up to `wait`) and removes it.
pub fn uninstall(name: &str, wait: Duration) -> Result<(), String> {
    imp::uninstall(name, wait)
}

#[cfg(windows)]
mod imp {
    use super::{Body, Definition, Installed, Start, State, Status};
    use std::ffi::OsString;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use windows_service::service::{
        ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
        ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
        ServiceInfo, ServiceSidType, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    use windows_service::{define_windows_service, service_dispatcher};

    /// `ERROR_SERVICE_DOES_NOT_EXIST`.
    const NO_SERVICE: i32 = 1060;
    /// `ERROR_SERVICE_ALREADY_RUNNING`.
    const RUNNING_ALREADY: i32 = 1056;
    /// `ERROR_SERVICE_NOT_ACTIVE`.
    const NOT_ACTIVE: i32 = 1062;

    type Pending = (String, Arc<dyn Fn() + Send + Sync>, Body);

    /// What `run` hands the service's thread (the dispatcher calls a
    /// plain function).
    static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

    define_windows_service!(ffi_service_main, service_main);

    fn service_main(arguments: Vec<OsString>) {
        let Some((name, stop, body)) = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take()
        else {
            return;
        };
        // The SCM names the service it starts first: an instance's
        // (`nucleus-<name>`) is not the name `run` was given.
        let name = arguments
            .first()
            .map(|a| a.to_string_lossy().into_owned())
            .filter(|a| !a.is_empty())
            .unwrap_or(name);
        let handler = move |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                stop();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        };
        let Ok(handle) = service_control_handler::register(&name, handler) else {
            return;
        };
        let status = Status { handle };
        // Recovery may replay a log: a minute before the SCM gives up.
        status.set(ServiceState::StartPending, 0, Duration::from_secs(60));
        let code = body(status.clone());
        status.stopped(code);
    }

    pub fn run(name: &str, stop: Arc<dyn Fn() + Send + Sync>, body: Body) -> Result<(), String> {
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((name.to_string(), stop, body));
        service_dispatcher::start(name, ffi_service_main)
            .map_err(|e| format!("the Service Control Manager: {e} (started as a service?)"))
    }

    impl Status {
        fn set(&self, state: ServiceState, code: u32, wait: Duration) {
            let accepted = if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            };
            let _ = self.handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: state,
                controls_accepted: accepted,
                exit_code: if code == 0 {
                    ServiceExitCode::Win32(0)
                } else {
                    ServiceExitCode::ServiceSpecific(code)
                },
                checkpoint: 0,
                wait_hint: wait,
                process_id: None,
            });
        }
    }

    pub fn running(s: &Status) {
        s.set(ServiceState::Running, 0, Duration::ZERO);
    }

    pub fn stopping(s: &Status) {
        // The sessions ended (2 s at most), then a checkpoint.
        s.set(ServiceState::StopPending, 0, Duration::from_secs(60));
    }

    pub fn stopped(s: &Status, code: u32) {
        s.set(ServiceState::Stopped, code, Duration::ZERO);
    }

    fn manager(access: ServiceManagerAccess) -> Result<ServiceManager, String> {
        ServiceManager::local_computer(None::<&str>, access)
            .map_err(|e| format!("the Service Control Manager: {}", describe(&e)))
    }

    fn describe(e: &windows_service::Error) -> String {
        match e {
            windows_service::Error::Winapi(io) if io.raw_os_error() == Some(5) => {
                "access denied (run it as an administrator)".to_string()
            }
            windows_service::Error::Winapi(io) => io.to_string(),
            other => other.to_string(),
        }
    }

    fn os_error(e: &windows_service::Error) -> Option<i32> {
        match e {
            windows_service::Error::Winapi(io) => io.raw_os_error(),
            _ => None,
        }
    }

    fn open(
        name: &str,
        access: ServiceAccess,
    ) -> Result<Option<windows_service::service::Service>, String> {
        let m = manager(ServiceManagerAccess::CONNECT)?;
        match m.open_service(name, access) {
            Ok(s) => Ok(Some(s)),
            Err(e) if os_error(&e) == Some(NO_SERVICE) => Ok(None),
            Err(e) => Err(format!("service {name}: {}", describe(&e))),
        }
    }

    fn state(s: ServiceState) -> State {
        match s {
            ServiceState::Stopped => State::Stopped,
            ServiceState::StartPending => State::Starting,
            ServiceState::Running => State::Running,
            ServiceState::StopPending => State::Stopping,
            _ => State::Paused,
        }
    }

    pub fn can_install() -> Result<(), String> {
        manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE).map(|_| ())
    }

    pub fn query(name: &str) -> Result<Option<Installed>, String> {
        let Some(s) = open(
            name,
            ServiceAccess::QUERY_CONFIG | ServiceAccess::QUERY_STATUS,
        )?
        else {
            return Ok(None);
        };
        let err = |e: windows_service::Error| format!("service {name}: {}", describe(&e));
        let config = s.query_config().map_err(err)?;
        let status = s.query_status().map_err(err)?;
        Ok(Some(Installed {
            command_line: config.executable_path.to_string_lossy().into_owned(),
            account: config
                .account_name
                .map(|a| a.to_string_lossy().into_owned()),
            start: match config.start_type {
                ServiceStartType::AutoStart => Some(Start::Auto),
                ServiceStartType::OnDemand => Some(Start::Manual),
                ServiceStartType::Disabled => Some(Start::Disabled),
                _ => None,
            },
            state: state(status.current_state),
            exit_code: match status.exit_code {
                ServiceExitCode::Win32(0) => None,
                ServiceExitCode::Win32(c) | ServiceExitCode::ServiceSpecific(c) => Some(c),
            },
            process_id: status.process_id,
        }))
    }

    pub fn install(def: &Definition) -> Result<(), String> {
        let name = &def.name;
        let err = |e: windows_service::Error| format!("service {name}: {}", describe(&e));
        let info = ServiceInfo {
            name: def.name.clone().into(),
            display_name: def.display_name.clone().into(),
            service_type: ServiceType::OWN_PROCESS,
            start_type: match def.start {
                Start::Auto => ServiceStartType::AutoStart,
                Start::Manual => ServiceStartType::OnDemand,
                Start::Disabled => ServiceStartType::Disabled,
            },
            error_control: ServiceErrorControl::Normal,
            executable_path: def.executable.clone(),
            launch_arguments: def.arguments.clone(),
            dependencies: Vec::new(),
            account_name: Some(
                def.account
                    .clone()
                    .unwrap_or_else(|| format!("NT SERVICE\\{name}"))
                    .into(),
            ),
            account_password: None,
        };
        let access = ServiceAccess::QUERY_CONFIG
            | ServiceAccess::CHANGE_CONFIG
            | ServiceAccess::QUERY_STATUS
            | ServiceAccess::START;
        let s = match open(name, access)? {
            Some(s) => {
                s.change_config(&info).map_err(err)?;
                s
            }
            None => manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?
                .create_service(&info, access)
                .map_err(err)?,
        };
        s.set_description(&def.description).map_err(err)?;
        s.set_config_service_sid_info(ServiceSidType::Unrestricted)
            .map_err(err)?;
        let restart = |secs| ServiceAction {
            action_type: ServiceActionType::Restart,
            delay: Duration::from_secs(secs),
        };
        s.update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86_400)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart(5), restart(10), restart(30)]),
        })
        .map_err(err)?;
        // A service that stops itself with an error (a port taken) is not
        // restarted: only a crash is.
        s.set_failure_actions_on_non_crash_failures(false)
            .map_err(err)
    }

    pub fn start(name: &str) -> Result<(), String> {
        let s = open(name, ServiceAccess::START | ServiceAccess::QUERY_STATUS)?
            .ok_or_else(|| format!("no service {name}"))?;
        match s.start::<&str>(&[]) {
            Ok(()) => Ok(()),
            Err(e) if os_error(&e) == Some(RUNNING_ALREADY) => Ok(()),
            Err(e) => Err(format!("service {name}: {}", describe(&e))),
        }
    }

    pub fn stop(name: &str, wait: Duration) -> Result<(), String> {
        let Some(s) = open(name, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS)? else {
            return Ok(());
        };
        let err = |e: windows_service::Error| format!("service {name}: {}", describe(&e));
        match s.stop() {
            Ok(_) => {}
            Err(e) if os_error(&e) == Some(NOT_ACTIVE) => return Ok(()),
            Err(e) => return Err(err(e)),
        }
        let started = Instant::now();
        loop {
            if s.query_status().map_err(err)?.current_state == ServiceState::Stopped {
                return Ok(());
            }
            if started.elapsed() > wait {
                return Err(format!(
                    "service {name}: not stopped after {} s",
                    wait.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn uninstall(name: &str, wait: Duration) -> Result<(), String> {
        stop(name, wait)?;
        let Some(s) = open(name, ServiceAccess::DELETE)? else {
            return Ok(());
        };
        s.delete()
            .map_err(|e| format!("service {name}: {}", describe(&e)))
    }
}

#[cfg(windows)]
impl Status {
    /// The service serves: the SCM shows it running, and lets it be
    /// stopped.
    pub fn running(&self) {
        imp::running(self)
    }

    /// The service is stopping (a checkpoint may take a while).
    pub fn stopping(&self) {
        imp::stopping(self)
    }

    /// The service has stopped, with `code` (0: no error).
    pub fn stopped(&self, code: u32) {
        imp::stopped(self, code)
    }
}

#[cfg(not(windows))]
impl Status {
    /// The service serves (no SCM here: nothing).
    pub fn running(&self) {}

    /// The service is stopping (no SCM here: nothing).
    pub fn stopping(&self) {}

    /// The service has stopped (no SCM here: nothing).
    pub fn stopped(&self, _code: u32) {}
}

#[cfg(not(windows))]
mod imp {
    use super::{Body, Definition, Installed};
    use std::sync::Arc;
    use std::time::Duration;

    const NONE: &str = "no Service Control Manager here (Windows only)";

    pub fn run(_: &str, _: Arc<dyn Fn() + Send + Sync>, _: Body) -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn can_install() -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn query(_: &str) -> Result<Option<Installed>, String> {
        Err(NONE.into())
    }
    pub fn install(_: &Definition) -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn start(_: &str) -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn stop(_: &str, _: Duration) -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn uninstall(_: &str, _: Duration) -> Result<(), String> {
        Err(NONE.into())
    }
}

#[cfg(test)]
mod tests {
    use super::Start;

    #[test]
    fn start_types_read_back() {
        for s in [Start::Auto, Start::Manual, Start::Disabled] {
            assert_eq!(Start::parse(s.name()), Some(s));
        }
        assert_eq!(Start::parse("boot"), None);
    }
}
