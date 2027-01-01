use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use service_manager::ServiceManager as _;

use crate::common::log;

#[derive(Debug)]
pub struct ServiceInstallOptions {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub work_directory: PathBuf,
    pub environment: Option<Vec<(String, String)>>,
    pub disable_autostart: bool,
    pub description: Option<String>,
    pub display_name: Option<String>,
    pub disable_restart_on_failure: bool,
}

pub type ServiceStatus = service_manager::ServiceStatus;

trait ServiceManager: service_manager::ServiceManager {
    fn update(&self, ctx: service_manager::ServiceInstallCtx) -> std::io::Result<()>;
}
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn wait_for_service_removal<F>(
    mut check_status: F,
    max_attempts: usize,
    poll_interval: Duration,
) -> std::io::Result<()>
where
    F: FnMut() -> std::io::Result<ServiceStatus>,
{
    let attempts = max_attempts.max(1);
    let mut last_status: Option<ServiceStatus> = None;
    let mut last_err: Option<std::io::Error> = None;

    for attempt in 0..attempts {
        match check_status() {
            Ok(ServiceStatus::NotInstalled) => return Ok(()),
            Ok(status) => {
                last_status = Some(status);
                last_err = None;
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
        if attempt + 1 < attempts && !poll_interval.is_zero() {
            std::thread::sleep(poll_interval);
        }
    }

    if let Some(err) = last_err {
        return Err(err);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!(
            "timed out waiting for previous service instance to unload before reinstall (last status: {:?})",
            last_status
        ),
    ))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct LaunchdReplaceOptions<'a> {
    plist_path: &'a Path,
    initial_status: ServiceStatus,
    max_attempts: usize,
    poll_interval: Duration,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn read_existing_plist_backup(plist_path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(plist_path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn restore_plist_backup(
    plist_path: &Path,
    backup_bytes: &[u8],
    overwrite_existing: bool,
) -> std::io::Result<()> {
    if !overwrite_existing && plist_path.exists() {
        return Ok(());
    }
    std::fs::write(plist_path, backup_bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(plist_path, std::fs::Permissions::from_mode(0o644))?;
    }
    Ok(())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn attach_rollback_error(
    primary: std::io::Error,
    plist_path: &Path,
    rollback_err: std::io::Error,
) -> std::io::Error {
    let kind = primary.kind();
    log::warn!(
        "failed to restore previous launchd plist at {}: {}",
        plist_path.display(),
        rollback_err
    );
    std::io::Error::new(
        kind,
        format!(
            "{primary}; additionally failed to restore previous launchd plist at {}: {rollback_err}",
            plist_path.display()
        ),
    )
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn replace_launchd_service_with_backup<FStop, FUninstall, FStatus, FInstall>(
    opts: LaunchdReplaceOptions<'_>,
    stop: FStop,
    uninstall: FUninstall,
    check_status: FStatus,
    install: FInstall,
) -> std::io::Result<()>
where
    FStop: FnOnce() -> std::io::Result<()>,
    FUninstall: FnOnce() -> std::io::Result<()>,
    FStatus: FnMut() -> std::io::Result<ServiceStatus>,
    FInstall: FnOnce() -> std::io::Result<()>,
{
    let previous_plist = read_existing_plist_backup(opts.plist_path)?;

    if opts.initial_status == ServiceStatus::Running {
        stop()?;
    }
    if opts.initial_status != ServiceStatus::NotInstalled {
        uninstall()?;
        if let Err(err) =
            wait_for_service_removal(check_status, opts.max_attempts, opts.poll_interval)
        {
            if let Some(backup) = &previous_plist
                && let Err(rb_err) = restore_plist_backup(opts.plist_path, backup, false)
            {
                return Err(attach_rollback_error(err, opts.plist_path, rb_err));
            }
            return Err(err);
        }
    }

    if let Err(err) = install() {
        if let Some(backup) = &previous_plist {
            // If replacement failed (e.g. bootstrap error after writing or without writing),
            // restore the previous plist file on disk so the prior service definition is not lost.
            if let Err(rb_err) = restore_plist_backup(opts.plist_path, backup, true) {
                return Err(attach_rollback_error(err, opts.plist_path, rb_err));
            }
        }
        return Err(err);
    }
    Ok(())
}

impl ServiceManager for service_manager::TypedServiceManager {
    fn update(&self, ctx: service_manager::ServiceInstallCtx) -> std::io::Result<()> {
        let status = self.status(service_manager::ServiceStatusCtx {
            label: ctx.label.clone(),
        })?;
        #[cfg(target_os = "macos")]
        {
            let plist_path = PathBuf::from("/Library/LaunchDaemons")
                .join(format!("{}.plist", ctx.label.to_qualified_name()));
            let label = ctx.label.clone();
            return replace_launchd_service_with_backup(
                LaunchdReplaceOptions {
                    plist_path: &plist_path,
                    initial_status: status,
                    max_attempts: 30,
                    poll_interval: Duration::from_millis(100),
                },
                || {
                    self.stop(service_manager::ServiceStopCtx {
                        label: label.clone(),
                    })
                },
                || {
                    self.uninstall(service_manager::ServiceUninstallCtx {
                        label: label.clone(),
                    })
                },
                || {
                    self.status(service_manager::ServiceStatusCtx {
                        label: label.clone(),
                    })
                },
                || self.install(ctx),
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            if status == ServiceStatus::Running {
                self.stop(service_manager::ServiceStopCtx {
                    label: ctx.label.clone(),
                })?;
            }
            if status != ServiceStatus::NotInstalled {
                self.uninstall(service_manager::ServiceUninstallCtx {
                    label: ctx.label.clone(),
                })?;
            }
            self.install(ctx)
        }
    }
}

pub struct Service {
    label: service_manager::ServiceLabel,
    kind: service_manager::ServiceManagerKind,
    service_manager: Box<dyn ServiceManager>,
}

impl Service {
    pub fn new(name: String) -> Result<Self, anyhow::Error> {
        // OHOS reports target_os = "linux", but has neither systemd nor OpenRC.
        if cfg!(target_env = "ohos") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "System service management is not supported on HarmonyOS; run easytier-core in the foreground",
            )
            .into());
        }

        #[cfg(target_os = "windows")]
        let service_manager = Box::new(self::win_service_manager::WinServiceManager::new()?);
        #[cfg(all(target_os = "macos", not(feature = "macos-ne")))]
        let service_manager: Box<dyn ServiceManager> =
            Box::new(service_manager::TypedServiceManager::Launchd(
                service_manager::LaunchdServiceManager::system().with_config(
                    service_manager::LaunchdConfig {
                        install: service_manager::LaunchdInstallConfig {
                            keep_alive: service_manager::KeepAlive::conditions()
                                .crashed(true)
                                .successful_exit(false),
                        },
                    },
                ),
            ));

        #[cfg(not(any(
            target_os = "windows",
            all(target_os = "macos", not(feature = "macos-ne"))
        )))]
        let service_manager: Box<dyn ServiceManager> =
            Box::new(service_manager::TypedServiceManager::native()?);

        let kind = service_manager::ServiceManagerKind::native()?;

        log::info!("service manager kind: {:?}", kind);

        Ok(Self {
            label: name.parse()?,
            kind,
            service_manager,
        })
    }

    pub fn install(&self, options: &ServiceInstallOptions) -> Result<(), anyhow::Error> {
        let ctx = service_manager::ServiceInstallCtx {
            label: self.label.clone(),
            program: options.program.clone(),
            args: options.args.clone(),
            contents: self.make_install_content_option(options)?,
            autostart: !options.disable_autostart,
            username: None,
            working_directory: Some(options.work_directory.clone()),
            environment: options.environment.clone(),
            disable_restart_on_failure: options.disable_restart_on_failure,
        };

        if self.status()? != service_manager::ServiceStatus::NotInstalled
            || self.kind == service_manager::ServiceManagerKind::Launchd
        {
            self.service_manager
                .update(ctx)
                .map_err(|e| anyhow::anyhow!("failed to update service: {:?}", e))?;
            log::info!("Service updated successfully! Service Name: {}", self.label);
            return Ok(());
        }

        self.service_manager
            .install(ctx)
            .map_err(|e| anyhow::anyhow!("failed to install service: {:?}", e))?;

        log::info!(
            "Service installed successfully! Service Name: {}",
            self.label
        );

        Ok(())
    }

    pub fn uninstall(&self) -> Result<(), anyhow::Error> {
        let ctx = service_manager::ServiceUninstallCtx {
            label: self.label.clone(),
        };
        let status = self.status()?;

        if status == service_manager::ServiceStatus::NotInstalled {
            return Err(anyhow::anyhow!("Service is not installed"));
        }

        if status == service_manager::ServiceStatus::Running {
            self.service_manager.stop(service_manager::ServiceStopCtx {
                label: self.label.clone(),
            })?;
        }

        self.service_manager
            .uninstall(ctx)
            .map_err(|e| anyhow::anyhow!("failed to uninstall service: {}", e))
    }

    pub fn status(&self) -> Result<service_manager::ServiceStatus, anyhow::Error> {
        let ctx = service_manager::ServiceStatusCtx {
            label: self.label.clone(),
        };
        let status = self.service_manager.status(ctx)?;

        Ok(status)
    }

    pub fn start(&self) -> Result<(), anyhow::Error> {
        let ctx = service_manager::ServiceStartCtx {
            label: self.label.clone(),
        };
        let status = self.status()?;

        match status {
            service_manager::ServiceStatus::Running => {
                Err(anyhow::anyhow!("Service is already running"))?
            }
            service_manager::ServiceStatus::Stopped(_) => {
                self.service_manager
                    .start(ctx)
                    .map_err(|e| anyhow::anyhow!("failed to start service: {}", e))?;
                Ok(())
            }
            service_manager::ServiceStatus::NotInstalled => {
                Err(anyhow::anyhow!("Service is not installed"))?
            }
        }
    }

    pub fn stop(&self) -> Result<(), anyhow::Error> {
        let ctx = service_manager::ServiceStopCtx {
            label: self.label.clone(),
        };
        let status = self.status()?;

        match status {
            service_manager::ServiceStatus::Running => {
                self.service_manager
                    .stop(ctx)
                    .map_err(|e| anyhow::anyhow!("failed to stop service: {}", e))?;
                Ok(())
            }
            service_manager::ServiceStatus::Stopped(_) => {
                Err(anyhow::anyhow!("Service is already stopped"))?
            }
            service_manager::ServiceStatus::NotInstalled => {
                Err(anyhow::anyhow!("Service is not installed"))?
            }
        }
    }

    fn make_install_content_option(
        &self,
        options: &ServiceInstallOptions,
    ) -> anyhow::Result<Option<String>> {
        match self.kind {
            service_manager::ServiceManagerKind::Systemd => {
                Ok(Some(self.make_systemd_unit(options)?))
            }
            service_manager::ServiceManagerKind::Rcd => Ok(Some(self.make_rcd_script(options)?)),
            service_manager::ServiceManagerKind::OpenRc => {
                Ok(Some(self.make_open_rc_script(options)?))
            }
            service_manager::ServiceManagerKind::Launchd => {
                Ok(Some(self.make_launchd_plist(options)?))
            }
            _ => {
                #[cfg(target_os = "windows")]
                {
                    let win_options = self::win_service_manager::WinServiceInstallOptions {
                        description: options.description.clone(),
                        display_name: options.display_name.clone(),
                        dependencies: Some(vec!["rpcss".to_string(), "dnscache".to_string()]),
                    };

                    Ok(Some(serde_json::to_string(&win_options)?))
                }

                #[cfg(not(target_os = "windows"))]
                Ok(None)
            }
        }
    }

    fn make_systemd_unit(
        &self,
        options: &ServiceInstallOptions,
    ) -> Result<String, std::fmt::Error> {
        let args = options
            .args
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let target_app = options.program.display().to_string();
        let work_dir = options.work_directory.display().to_string();
        let mut unit_content = String::new();

        writeln!(unit_content, "[Unit]")?;
        writeln!(unit_content, "After=network.target syslog.target")?;
        if let Some(ref d) = options.description {
            writeln!(unit_content, "Description={d}")?;
        }
        writeln!(unit_content, "StartLimitIntervalSec=0")?;
        writeln!(unit_content)?;
        writeln!(unit_content, "[Service]")?;
        writeln!(unit_content, "Type=simple")?;
        writeln!(unit_content, "WorkingDirectory={work_dir}")?;
        writeln!(unit_content, "ExecStart={target_app} {args}")?;
        writeln!(unit_content, "Restart=always")?;
        writeln!(unit_content, "RestartSec=1")?;
        writeln!(unit_content, "LimitNOFILE=infinity")?;
        writeln!(unit_content)?;
        writeln!(unit_content, "[Install]")?;
        writeln!(unit_content, "WantedBy=multi-user.target")?;

        std::result::Result::Ok(unit_content)
    }

    fn make_rcd_script(&self, options: &ServiceInstallOptions) -> Result<String, std::fmt::Error> {
        let name = self.label.to_qualified_name();
        let args = options
            .args
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let target_app = options.program.display().to_string();
        let work_dir = options.work_directory.display().to_string();
        let mut script = String::new();

        writeln!(script, "#!/bin/sh")?;
        writeln!(script, "#")?;
        writeln!(script, "# PROVIDE: {name}")?;
        writeln!(script, "# REQUIRE: LOGIN FILESYSTEMS NETWORKING ")?;
        writeln!(script, "# KEYWORD: shutdown")?;
        writeln!(script)?;
        writeln!(script, ". /etc/rc.subr")?;
        writeln!(script)?;
        writeln!(script, "name=\"{name}\"")?;
        if let Some(ref d) = options.description {
            writeln!(script, "desc=\"{d}\"")?;
        }
        writeln!(script, "rcvar=\"{name}_enable\"")?;
        writeln!(script)?;
        writeln!(script, "load_rc_config ${{name}}")?;
        writeln!(script)?;
        writeln!(script, ": ${{{name}_options=\"{args}\"}}")?;
        writeln!(script)?;
        writeln!(script, "{name}_chdir=\"{work_dir}\"")?;
        writeln!(script, "pidfile=\"/var/run/${{name}}.pid\"")?;
        writeln!(script, "procname=\"{target_app}\"")?;
        writeln!(script, "command=\"/usr/sbin/daemon\"")?;
        writeln!(
            script,
            "command_args=\"-c -S -T ${{name}} -p ${{pidfile}} ${{procname}} ${{{name}_options}}\""
        )?;
        writeln!(script)?;
        writeln!(script, "run_rc_command \"$1\"")?;

        std::result::Result::Ok(script)
    }

    fn make_open_rc_script(
        &self,
        options: &ServiceInstallOptions,
    ) -> Result<String, std::fmt::Error> {
        let args = options
            .args
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let target_app = options.program.display().to_string();
        let work_dir = options.work_directory.display().to_string();
        let mut script = String::new();

        writeln!(script, "#!/sbin/openrc-run")?;
        writeln!(script)?;
        if let Some(ref d) = options.description {
            writeln!(script, "description=\"{d}\"")?;
        }
        writeln!(script, "command=\"{target_app}\"")?;
        writeln!(script, "command_args=\"{args}\"")?;
        writeln!(script, "pidfile=\"/run/${{RC_SVCNAME}}.pid\"")?;
        writeln!(script, "command_background=\"yes\"")?;
        writeln!(script, "directory=\"{work_dir}\"")?;
        writeln!(script)?;
        writeln!(script, "depend() {{")?;
        writeln!(script, "    need net")?;
        writeln!(script, "    use looger")?;
        writeln!(script, "}}")?;

        std::result::Result::Ok(script)
    }

    fn make_launchd_plist(&self, options: &ServiceInstallOptions) -> anyhow::Result<String> {
        const LAUNCHD_NOFILE_LIMIT: u64 = 65_536;
        let label = escape_xml(&self.label.to_qualified_name())?;
        let program = escape_xml(&options.program.to_string_lossy())?;
        let work_dir = escape_xml(&options.work_directory.to_string_lossy())?;
        let mut plist = String::new();

        writeln!(plist, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>")?;
        writeln!(
            plist,
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">"
        )?;
        writeln!(plist, "<plist version=\"1.0\">")?;
        writeln!(plist, "<dict>")?;
        writeln!(plist, "\t<key>Label</key>")?;
        writeln!(plist, "\t<string>{label}</string>")?;
        writeln!(plist, "\t<key>ProgramArguments</key>")?;
        writeln!(plist, "\t<array>")?;
        writeln!(plist, "\t\t<string>{program}</string>")?;
        for arg in &options.args {
            let escaped = escape_xml(&arg.to_string_lossy())?;
            writeln!(plist, "\t\t<string>{escaped}</string>")?;
        }
        writeln!(plist, "\t</array>")?;
        if !options.disable_restart_on_failure {
            writeln!(plist, "\t<key>KeepAlive</key>")?;
            #[cfg(all(target_os = "macos", feature = "macos-ne"))]
            writeln!(plist, "\t<true/>")?;
            #[cfg(not(all(target_os = "macos", feature = "macos-ne")))]
            {
                writeln!(plist, "\t<dict>")?;
                writeln!(plist, "\t\t<key>Crashed</key>")?;
                writeln!(plist, "\t\t<true/>")?;
                writeln!(plist, "\t\t<key>SuccessfulExit</key>")?;
                writeln!(plist, "\t\t<false/>")?;
                writeln!(plist, "\t</dict>")?;
            }
        }
        writeln!(plist, "\t<key>WorkingDirectory</key>")?;
        writeln!(plist, "\t<string>{work_dir}</string>")?;
        if let Some(env_vars) = &options.environment {
            let mut deduped = BTreeMap::new();
            for (key, value) in env_vars {
                deduped.insert(key.as_str(), value.as_str());
            }
            writeln!(plist, "\t<key>EnvironmentVariables</key>")?;
            writeln!(plist, "\t<dict>")?;
            for (key, value) in deduped {
                let k = escape_xml(key)?;
                let v = escape_xml(value)?;
                writeln!(plist, "\t\t<key>{k}</key>")?;
                writeln!(plist, "\t\t<string>{v}</string>")?;
            }
            writeln!(plist, "\t</dict>")?;
        }
        writeln!(plist, "\t<key>SoftResourceLimits</key>")?;
        writeln!(plist, "\t<dict>")?;
        writeln!(plist, "\t\t<key>NumberOfFiles</key>")?;
        writeln!(plist, "\t\t<integer>{LAUNCHD_NOFILE_LIMIT}</integer>")?;
        writeln!(plist, "\t</dict>")?;
        writeln!(plist, "\t<key>HardResourceLimits</key>")?;
        writeln!(plist, "\t<dict>")?;
        writeln!(plist, "\t\t<key>NumberOfFiles</key>")?;
        writeln!(plist, "\t\t<integer>{LAUNCHD_NOFILE_LIMIT}</integer>")?;
        writeln!(plist, "\t</dict>")?;
        writeln!(plist, "\t<key>RunAtLoad</key>")?;
        if !options.disable_autostart {
            writeln!(plist, "\t<true/>")?;
        } else {
            writeln!(plist, "\t<false/>")?;
        }
        writeln!(plist, "</dict>")?;
        writeln!(plist, "</plist>")?;

        Ok(plist)
    }
}

fn is_valid_xml_1_0_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF
    )
}

fn escape_xml(input: &str) -> anyhow::Result<String> {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if !is_valid_xml_1_0_char(ch) {
            return Err(anyhow::anyhow!(
                "invalid XML 1.0 character U+{:04X} in launchd plist field",
                ch as u32
            ));
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyServiceManager;

    impl service_manager::ServiceManager for DummyServiceManager {
        fn available(&self) -> std::io::Result<bool> {
            Ok(true)
        }
        fn install(&self, _ctx: service_manager::ServiceInstallCtx) -> std::io::Result<()> {
            Ok(())
        }
        fn uninstall(&self, _ctx: service_manager::ServiceUninstallCtx) -> std::io::Result<()> {
            Ok(())
        }
        fn start(&self, _ctx: service_manager::ServiceStartCtx) -> std::io::Result<()> {
            Ok(())
        }
        fn stop(&self, _ctx: service_manager::ServiceStopCtx) -> std::io::Result<()> {
            Ok(())
        }
        fn level(&self) -> service_manager::ServiceLevel {
            service_manager::ServiceLevel::System
        }
        fn set_level(&mut self, _level: service_manager::ServiceLevel) -> std::io::Result<()> {
            Ok(())
        }
        fn status(
            &self,
            _ctx: service_manager::ServiceStatusCtx,
        ) -> std::io::Result<service_manager::ServiceStatus> {
            Ok(service_manager::ServiceStatus::NotInstalled)
        }
    }

    impl ServiceManager for DummyServiceManager {
        fn update(&self, _ctx: service_manager::ServiceInstallCtx) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn launchd_plist_sets_65536_nofile_limits_and_escapes_xml_special_chars() {
        let svc = Service {
            label: "easytier-gui".parse().unwrap(),
            kind: service_manager::ServiceManagerKind::Launchd,
            service_manager: Box::new(DummyServiceManager),
        };
        let opts = ServiceInstallOptions {
            program: PathBuf::from("/Applications/easytier-gui.app/Contents/MacOS/easytier-gui"),
            args: vec![
                "--config-dir".into(),
                "/Users/test/A&B <cfg> \"1\" '2'".into(),
                "--daemon".into(),
            ],
            work_directory: PathBuf::from("/"),
            environment: Some(vec![
                ("HOME".to_owned(), "/tmp/stale".to_owned()),
                ("HOME".to_owned(), "/var/root".to_owned()),
            ]),
            disable_autostart: false,
            description: Some("EasyTier Gui Service".to_owned()),
            display_name: Some("EasyTier Gui Service".to_owned()),
            disable_restart_on_failure: false,
        };

        let plist = svc
            .make_install_content_option(&opts)
            .unwrap()
            .expect("Launchd install content must be generated");
        assert!(plist.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
        assert!(plist.ends_with("</dict>\n</plist>\n"));
        assert!(plist.contains("<key>Label</key>\n\t<string>easytier-gui</string>"));
        assert!(plist.contains("<key>SoftResourceLimits</key>\n\t<dict>\n\t\t<key>NumberOfFiles</key>\n\t\t<integer>65536</integer>\n\t</dict>"));
        assert!(plist.contains("<key>HardResourceLimits</key>\n\t<dict>\n\t\t<key>NumberOfFiles</key>\n\t\t<integer>65536</integer>\n\t</dict>"));
        #[cfg(all(target_os = "macos", feature = "macos-ne"))]
        assert!(plist.contains("<key>KeepAlive</key>\n\t<true/>"));
        #[cfg(not(all(target_os = "macos", feature = "macos-ne")))]
        assert!(plist.contains("<key>KeepAlive</key>\n\t<dict>\n\t\t<key>Crashed</key>\n\t\t<true/>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>"));
        assert_eq!(plist.matches("<key>HOME</key>").count(), 1);
        assert!(plist.contains("<key>HOME</key>\n\t\t<string>/var/root</string>"));
        assert!(plist.contains("/Users/test/A&amp;B &lt;cfg&gt; &quot;1&quot; &apos;2&apos;"));
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));

        #[cfg(feature = "upnp")]
        {
            let root = xmltree::Element::parse(plist.as_bytes())
                .expect("generated launchd plist must parse as valid XML");
            assert_eq!(root.name, "plist");
            let dict = root
                .get_child("dict")
                .expect("plist root must contain top-level dict");
            assert!(dict.children.len() >= 14);
        }

        let opts_disabled = ServiceInstallOptions {
            disable_autostart: true,
            disable_restart_on_failure: true,
            environment: None,
            ..opts
        };
        let plist_disabled = svc.make_launchd_plist(&opts_disabled).unwrap();
        assert!(!plist_disabled.contains("<key>KeepAlive</key>"));
        assert!(!plist_disabled.contains("<key>EnvironmentVariables</key>"));
        assert!(plist_disabled.contains("<key>RunAtLoad</key>\n\t<false/>"));

        // Reject XML-invalid NUL/control characters instead of writing malformed plist.
        let opts_invalid = ServiceInstallOptions {
            args: vec!["bad\x00arg".into()],
            ..opts_disabled
        };
        assert!(svc.make_launchd_plist(&opts_invalid).is_err());
    }

    #[test]
    fn wait_for_service_removal_handles_delayed_unload_timeout_and_errors() {
        // 1. Delayed removal succeeds once status transitions to NotInstalled.
        let mut seq = vec![
            Ok(ServiceStatus::Running),
            Ok(ServiceStatus::Stopped(None)),
            Ok(ServiceStatus::NotInstalled),
        ]
        .into_iter();
        wait_for_service_removal(|| seq.next().unwrap(), 5, Duration::ZERO).unwrap();

        // 2. Persistent Running status fails with TimedOut rather than reinstalling blindly.
        let err =
            wait_for_service_removal(|| Ok(ServiceStatus::Running), 3, Duration::ZERO).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

        // 3. Repeated status errors propagate the underlying error.
        let err = wait_for_service_removal(
            || {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "launchctl failed",
                ))
            },
            3,
            Duration::ZERO,
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn replace_launchd_service_restores_previous_plist_on_timeout_status_err_or_install_err() {
        let dir = tempfile::tempdir().unwrap();
        let plist_path = dir.path().join("easytier-gui.plist");
        let original = b"<plist>original-definition</plist>";

        // Case 1: Teardown timeout after uninstall deletes plist -> restores original plist.
        std::fs::write(&plist_path, original).unwrap();
        let err = replace_launchd_service_with_backup(
            LaunchdReplaceOptions {
                plist_path: &plist_path,
                initial_status: ServiceStatus::Running,
                max_attempts: 2,
                poll_interval: Duration::ZERO,
            },
            || Ok(()),
            || std::fs::remove_file(&plist_path),
            || Ok(ServiceStatus::Running),
            || panic!("install must not run after teardown timeout"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(std::fs::read(&plist_path).unwrap(), original);

        // Case 2: Repeated status errors after uninstall deletes plist -> restores original plist.
        let err = replace_launchd_service_with_backup(
            LaunchdReplaceOptions {
                plist_path: &plist_path,
                initial_status: ServiceStatus::Stopped(None),
                max_attempts: 2,
                poll_interval: Duration::ZERO,
            },
            || panic!("stop should not run when already stopped"),
            || std::fs::remove_file(&plist_path),
            || {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "status failed",
                ))
            },
            || panic!("install must not run after status error"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&plist_path).unwrap(), original);

        // Case 3: Replacement install/bootstrap fails after writing new plist -> restores original.
        let err = replace_launchd_service_with_backup(
            LaunchdReplaceOptions {
                plist_path: &plist_path,
                initial_status: ServiceStatus::Running,
                max_attempts: 2,
                poll_interval: Duration::ZERO,
            },
            || Ok(()),
            || std::fs::remove_file(&plist_path),
            || Ok(ServiceStatus::NotInstalled),
            || {
                std::fs::write(&plist_path, b"<plist>broken-new</plist>")?;
                Err(std::io::Error::other("Bootstrap failed: 5"))
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert_eq!(std::fs::read(&plist_path).unwrap(), original);

        // Case 4: Retry when service is NotInstalled yet an on-disk plist exists -> restores original on install failure.
        let err = replace_launchd_service_with_backup(
            LaunchdReplaceOptions {
                plist_path: &plist_path,
                initial_status: ServiceStatus::NotInstalled,
                max_attempts: 2,
                poll_interval: Duration::ZERO,
            },
            || panic!("stop should not run when NotInstalled"),
            || panic!("uninstall should not run when NotInstalled"),
            || panic!("status polling should not run when NotInstalled"),
            || {
                std::fs::write(&plist_path, b"<plist>broken-retry</plist>")?;
                Err(std::io::Error::other("Bootstrap failed on retry"))
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert_eq!(std::fs::read(&plist_path).unwrap(), original);

        // Case 5: Non-NotFound backup read failure (e.g. plist_path is a directory) aborts before destructive steps.
        let dir_as_plist = dir.path().join("bad-dir.plist");
        std::fs::create_dir(&dir_as_plist).unwrap();
        let err = replace_launchd_service_with_backup(
            LaunchdReplaceOptions {
                plist_path: &dir_as_plist,
                initial_status: ServiceStatus::Running,
                max_attempts: 2,
                poll_interval: Duration::ZERO,
            },
            || panic!("stop must not run when backup read fails"),
            || panic!("uninstall must not run when backup read fails"),
            || panic!("status must not run when backup read fails"),
            || panic!("install must not run when backup read fails"),
        )
        .unwrap_err();
        assert_ne!(err.kind(), std::io::ErrorKind::NotFound);

        // Case 6: Rollback restore failure is surfaced in the returned error.
        let err = replace_launchd_service_with_backup(
            LaunchdReplaceOptions {
                plist_path: &plist_path,
                initial_status: ServiceStatus::NotInstalled,
                max_attempts: 2,
                poll_interval: Duration::ZERO,
            },
            || Ok(()),
            || Ok(()),
            || Ok(ServiceStatus::NotInstalled),
            || {
                std::fs::remove_file(&plist_path)?;
                std::fs::create_dir(&plist_path)?;
                Err(std::io::Error::other("install failed"))
            },
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("additionally failed to restore previous launchd plist"),
            "unexpected error: {err}"
        );
    }
}

#[cfg(target_os = "windows")]
mod win_service_manager {
    use std::{ffi::OsStr, ffi::OsString, io, path::PathBuf, time::Duration};
    use windows_service::{
        service::{
            Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceDependency,
            ServiceErrorControl, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo,
            ServiceStartType, ServiceType,
        },
        service_manager::{ServiceManager, ServiceManagerAccess},
    };

    use service_manager::{
        ServiceInstallCtx, ServiceLevel, ServiceStartCtx, ServiceStatus, ServiceStatusCtx,
        ServiceStopCtx, ServiceUninstallCtx,
    };

    use winreg::{RegKey, enums::*};

    use crate::common::constants::WIN_SERVICE_WORK_DIR_REG_KEY;

    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize)]
    pub struct WinServiceInstallOptions {
        pub dependencies: Option<Vec<String>>,
        pub description: Option<String>,
        pub display_name: Option<String>,
    }

    pub struct WinServiceManager {
        service_manager: ServiceManager,
    }

    fn generate_service_info(ctx: &ServiceInstallCtx) -> (ServiceInfo, Option<OsString>) {
        let start_type = if ctx.autostart {
            ServiceStartType::AutoStart
        } else {
            ServiceStartType::OnDemand
        };
        let srv_name = OsString::from(ctx.label.to_qualified_name());
        let mut dis_name = srv_name.clone();
        let mut description: Option<OsString> = None;
        let mut dependencies = Vec::<ServiceDependency>::new();

        if let Some(s) = ctx.contents.as_ref() {
            let options: WinServiceInstallOptions = serde_json::from_str(s.as_str()).unwrap();
            if let Some(d) = options.dependencies {
                dependencies = d
                    .iter()
                    .map(|dep| ServiceDependency::Service(OsString::from(dep.clone())))
                    .collect::<Vec<_>>();
            }
            if let Some(d) = options.description {
                description = Some(OsString::from(d));
            }
            if let Some(d) = options.display_name {
                dis_name = OsString::from(d);
            }
        }

        let service_info = ServiceInfo {
            name: srv_name,
            display_name: dis_name,
            service_type: ServiceType::OWN_PROCESS,
            start_type,
            error_control: ServiceErrorControl::Normal,
            executable_path: ctx.program.clone(),
            launch_arguments: ctx.args.clone(),
            dependencies: dependencies.clone(),
            account_name: None,
            account_password: None,
        };

        (service_info, description)
    }

    impl WinServiceManager {
        pub fn new() -> Result<Self, anyhow::Error> {
            let service_manager =
                ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::ALL_ACCESS)?;
            Ok(Self { service_manager })
        }
    }
    impl service_manager::ServiceManager for WinServiceManager {
        fn available(&self) -> io::Result<bool> {
            Ok(true)
        }

        fn install(&self, ctx: ServiceInstallCtx) -> io::Result<()> {
            let (service_info, description) = generate_service_info(&ctx);

            let service = self
                .service_manager
                .create_service(&service_info, ServiceAccess::ALL_ACCESS)
                .map_err(io::Error::other)?;

            if let Some(s) = description {
                service
                    .set_description(s.clone())
                    .map_err(io::Error::other)?;
            }

            if let Some(work_dir) = ctx.working_directory {
                set_service_work_directory(&ctx.label.to_qualified_name(), work_dir)?;
            }

            configure_failure_actions(&service, ctx.disable_restart_on_failure)?;

            Ok(())
        }

        fn uninstall(&self, ctx: ServiceUninstallCtx) -> io::Result<()> {
            let service = self
                .service_manager
                .open_service(ctx.label.to_qualified_name(), ServiceAccess::ALL_ACCESS)
                .map_err(io::Error::other)?;

            service.delete().map_err(io::Error::other)
        }

        fn start(&self, ctx: ServiceStartCtx) -> io::Result<()> {
            let service = self
                .service_manager
                .open_service(ctx.label.to_qualified_name(), ServiceAccess::ALL_ACCESS)
                .map_err(io::Error::other)?;

            service.start(&[] as &[&OsStr]).map_err(io::Error::other)
        }

        fn stop(&self, ctx: ServiceStopCtx) -> io::Result<()> {
            let service = self
                .service_manager
                .open_service(ctx.label.to_qualified_name(), ServiceAccess::ALL_ACCESS)
                .map_err(io::Error::other)?;

            _ = service.stop().map_err(io::Error::other)?;

            Ok(())
        }

        fn level(&self) -> ServiceLevel {
            ServiceLevel::System
        }

        fn set_level(&mut self, level: ServiceLevel) -> io::Result<()> {
            match level {
                ServiceLevel::System => Ok(()),
                _ => Err(io::Error::other("Unsupported service level")),
            }
        }

        fn status(&self, ctx: ServiceStatusCtx) -> io::Result<ServiceStatus> {
            let service = match self
                .service_manager
                .open_service(ctx.label.to_qualified_name(), ServiceAccess::QUERY_STATUS)
            {
                Ok(s) => s,
                Err(e) => {
                    if let windows_service::Error::Winapi(ref win_err) = e
                        && win_err.raw_os_error() == Some(0x424)
                    {
                        return Ok(ServiceStatus::NotInstalled);
                    }
                    return Err(io::Error::other(e));
                }
            };

            let status = service.query_status().map_err(io::Error::other)?;

            match status.current_state {
                windows_service::service::ServiceState::Stopped => Ok(ServiceStatus::Stopped(None)),
                _ => Ok(ServiceStatus::Running),
            }
        }
    }

    impl super::ServiceManager for WinServiceManager {
        fn update(&self, ctx: service_manager::ServiceInstallCtx) -> io::Result<()> {
            let (service_info, description) = generate_service_info(&ctx);

            let service = self
                .service_manager
                .open_service(ctx.label.to_qualified_name(), ServiceAccess::ALL_ACCESS)
                .map_err(io::Error::other)?;

            service
                .change_config(&service_info)
                .map_err(io::Error::other)?;

            if let Some(s) = description {
                service
                    .set_description(s.clone())
                    .map_err(io::Error::other)?;
            }

            if let Some(work_dir) = ctx.working_directory {
                set_service_work_directory(&ctx.label.to_qualified_name(), work_dir)?;
            }

            configure_failure_actions(&service, ctx.disable_restart_on_failure)?;

            Ok(())
        }
    }

    fn set_service_work_directory(service_name: &str, work_directory: PathBuf) -> io::Result<()> {
        let (reg_key, _) =
            RegKey::predef(HKEY_LOCAL_MACHINE).create_subkey(WIN_SERVICE_WORK_DIR_REG_KEY)?;
        reg_key
            .set_value::<OsString, _>(service_name, &work_directory.as_os_str().to_os_string())?;
        Ok(())
    }

    fn configure_failure_actions(
        service: &Service,
        disable_restart_on_failure: bool,
    ) -> io::Result<()> {
        // the SCM repeats the last action once the failure count exceeds the
        // actions array, so Restart actions retry indefinitely.
        let actions = if disable_restart_on_failure {
            // empty actions clear previously configured ones
            Vec::new()
        } else {
            vec![
                ServiceAction {
                    action_type: ServiceActionType::Restart,
                    delay: Duration::from_secs(1),
                },
                ServiceAction {
                    action_type: ServiceActionType::Restart,
                    delay: Duration::from_secs(5),
                },
                ServiceAction {
                    action_type: ServiceActionType::Restart,
                    delay: Duration::from_secs(10),
                },
            ]
        };

        service
            .update_failure_actions(ServiceFailureActions {
                reset_period: ServiceFailureResetPeriod::Never,
                reboot_msg: None,
                command: None,
                actions: Some(actions),
            })
            .map_err(io::Error::other)?;

        // by default the SCM only performs failure actions on crashes; our
        // service reports SERVICE_STOPPED with a non-zero exit code on
        // failure, which requires this flag to be treated as a failure.
        service
            .set_failure_actions_on_non_crash_failures(!disable_restart_on_failure)
            .map_err(io::Error::other)?;

        Ok(())
    }
}
