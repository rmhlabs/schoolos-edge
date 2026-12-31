//! Service management: a systemd unit on Linux, a Windows service through
//! `windows-service` under `cfg(windows)`. macOS is a dev platform — `run`
//! in a terminal is the service story there.

use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

#[cfg(windows)]
impl From<windows_service::Error> for ServiceError {
    fn from(e: windows_service::Error) -> Self {
        ServiceError::Other(e.to_string())
    }
}

/// The unit file written by `service install` on Linux.
pub const UNIT_PATH: &str = "/etc/systemd/system/schoolos-edge.service";

/// systemd unit text for the current executable.
pub fn unit_file() -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("schoolos-edge"));
    format!(
        "[Unit]\n\
         Description=SchoolOS Edge\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={} run\n\
         Restart=always\n\
         RestartSec=5\n\
         Environment=SCHOOLOS_EDGE_HOME=/var/lib/schoolos-edge\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        exe.display()
    )
}

/// `service install` — write the unit (Linux) or register with the SCM
/// (Windows).
#[cfg(target_os = "linux")]
pub fn install() -> Result<(), ServiceError> {
    match std::fs::write(UNIT_PATH, unit_file()) {
        Ok(()) => {
            let _ = std::process::Command::new("systemctl").args(["daemon-reload"]).status();
            tracing::info!(path = UNIT_PATH, "systemd unit written");
            println!("Installed. Start with: systemctl enable --now schoolos-edge");
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!(
                "Need root to write {UNIT_PATH}. Save this unit yourself:\n\n{}",
                unit_file()
            );
            Err(ServiceError::Other("permission denied".into()))
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(windows)]
pub fn install() -> Result<(), ServiceError> {
    windows::install()
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn install() -> Result<(), ServiceError> {
    Err(ServiceError::Other(
        "service install is only supported on Linux (systemd) and Windows".into(),
    ))
}

#[cfg(target_os = "linux")]
pub fn uninstall() -> Result<(), ServiceError> {
    let _ = std::process::Command::new("systemctl")
        .args(["stop", "schoolos-edge"])
        .status();
    let _ = std::process::Command::new("systemctl")
        .args(["disable", "schoolos-edge"])
        .status();
    match std::fs::remove_file(UNIT_PATH) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let _ = std::process::Command::new("systemctl").args(["daemon-reload"]).status();
    println!("Uninstalled.");
    Ok(())
}

#[cfg(windows)]
pub fn uninstall() -> Result<(), ServiceError> {
    windows::uninstall()
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn uninstall() -> Result<(), ServiceError> {
    Err(ServiceError::Other(
        "service uninstall is only supported on Linux and Windows".into(),
    ))
}

#[cfg(not(windows))]
fn systemctl(verb: &str) -> Result<(), ServiceError> {
    let status = std::process::Command::new("systemctl")
        .args([verb, "schoolos-edge"])
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(ServiceError::Other(format!("systemctl {verb} exited {status}")))
    }
}

#[cfg(windows)]
pub fn start() -> Result<(), ServiceError> {
    windows::start()
}

#[cfg(not(windows))]
pub fn start() -> Result<(), ServiceError> {
    systemctl("start")
}

#[cfg(windows)]
pub fn stop() -> Result<(), ServiceError> {
    windows::stop()
}

#[cfg(not(windows))]
pub fn stop() -> Result<(), ServiceError> {
    systemctl("stop")
}

/// Entry point when the Windows SCM launches us (`service run`).
#[cfg(windows)]
pub fn dispatch() -> Result<(), ServiceError> {
    windows::run_as_service()
}

#[cfg(windows)]
mod windows {
    //! Windows service wiring: registration, start/stop, and the SCM entry.

    use std::ffi::OsString;
    use std::sync::mpsc;
    use std::time::Duration;

    use windows_service::service::{
        ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept, ServiceErrorControl,
        ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState,
        ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::service_dispatcher;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    use super::ServiceError;

    const SERVICE_NAME: &str = "SchoolOSEdge";
    const SERVICE_DISPLAY: &str = "SchoolOS Edge";

    fn manager(access: ServiceManagerAccess) -> Result<ServiceManager, ServiceError> {
        Ok(ServiceManager::local_computer(None::<&str>, access)?)
    }

    pub fn install() -> Result<(), ServiceError> {
        let exe = std::env::current_exe()?;
        let manager = manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
        let info = ServiceInfo {
            name: OsString::from(SERVICE_NAME),
            display_name: OsString::from(SERVICE_DISPLAY),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: exe,
            launch_arguments: vec![OsString::from("service"), OsString::from("run")],
            dependencies: vec![],
            account_name: None,
            account_password: None,
        };
        restrict_state_dir()?;
        // Recovery actions need the start right as well as the change right.
        let service = manager.create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::START)?;
        // Edge restarts by exiting, after an update or a rollback.
        let restart = ServiceAction {
            action_type: ServiceActionType::Restart,
            delay: Duration::from_secs(5),
        };
        service.update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86_400)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart; 3]),
        })?;
        service.set_failure_actions_on_non_crash_failures(true)?;
        println!("Installed. Start with: sc start {SERVICE_NAME}");
        Ok(())
    }

    /// The state directory holds the pairing token and terminal passwords,
    /// and `%ProgramData%` is readable by every user of the PC.
    fn restrict_state_dir() -> Result<(), ServiceError> {
        let state = crate::state::StateDir::open().map_err(|e| ServiceError::Other(e.to_string()))?;
        let icacls = |args: &[&str]| {
            std::process::Command::new("icacls")
                .arg(state.root())
                .args(args)
                .stdout(std::process::Stdio::null())
                .status()
        };
        // Well-known SIDs for SYSTEM and Administrators, whatever Windows calls them.
        let granted = icacls(&[
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-32-544:(OI)(CI)F",
        ])?;
        let children = std::process::Command::new("icacls")
            .arg(state.root().join("*"))
            .args(["/reset", "/t", "/q"])
            .stdout(std::process::Stdio::null())
            .status()?;
        if !granted.success() || !children.success() {
            return Err(ServiceError::Other("could not restrict the state directory".into()));
        }
        Ok(())
    }

    pub fn uninstall() -> Result<(), ServiceError> {
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        let service = manager.open_service(
            SERVICE_NAME,
            ServiceAccess::STOP | ServiceAccess::DELETE | ServiceAccess::QUERY_STATUS,
        )?;
        let _ = service.stop();
        service.delete()?;
        println!("Uninstalled.");
        Ok(())
    }

    pub fn start() -> Result<(), ServiceError> {
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        let service = manager.open_service(SERVICE_NAME, ServiceAccess::START)?;
        service.start::<&str>(&[])?;
        Ok(())
    }

    pub fn stop() -> Result<(), ServiceError> {
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        let service = manager.open_service(SERVICE_NAME, ServiceAccess::STOP)?;
        service.stop()?;
        Ok(())
    }

    /// The SCM entry point — called by `service_dispatcher::start`.
    pub fn run_as_service() -> Result<(), ServiceError> {
        service_dispatcher::start(SERVICE_NAME, ffi_service_main)?;
        Ok(())
    }

    windows_service::define_windows_service!(ffi_service_main, service_main);

    fn service_main(_args: Vec<OsString>) {
        if let Err(e) = run_inner() {
            eprintln!("service failed: {e}");
        }
    }

    fn run_inner() -> windows_service::Result<()> {
        let (stop_tx, stop_rx) = mpsc::channel::<u32>();
        let ended = stop_tx.clone();
        let status_handle = service_control_handler::register(SERVICE_NAME, move |event| match event {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = stop_tx.send(0);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        })?;
        status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Running,
            controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::from_secs(10),
            process_id: None,
        })?;

        let worker = std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("tokio runtime: {e}"))
                .and_then(|runtime| runtime.block_on(crate::daemon_entry()));
            if let Err(e) = &result {
                tracing::error!(error = %e, "daemon stopped");
            }
            // A daemon that ends on its own must not leave the service "running".
            let _ = ended.send(u32::from(result.is_err()));
        });

        // A Stop control ends the service the plain way for now: report
        // stopped and exit (workers die with the process).
        let code = stop_rx.recv().unwrap_or(1);
        let _ = status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(code),
            checkpoint: 0,
            wait_hint: Duration::from_secs(0),
            process_id: None,
        });
        drop(worker);
        std::process::exit(code as i32);
    }
}
