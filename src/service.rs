//! Installs farfold as a service. It then starts with the computer, or with the user.
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

fn command(program: &str, args: &[&str]) -> Result<()> {
    let r = Command::new(program).args(args).output().with_context(|| format!("cannot run {program}"))?;
    if !r.status.success() {
        bail!("{program} {}: {}", args.join(" "), String::from_utf8_lossy(&r.stderr).trim());
    }
    Ok(())
}

/// Copies this program to the place of the service. The old one can still run.
fn copy(to: &Path) -> Result<()> {
    let from = std::env::current_exe()?;
    if from == to {
        return Ok(());
    }
    let what = || format!("cannot write {}", to.display());
    std::fs::create_dir_all(to.parent().unwrap()).with_context(what)?;
    let new = to.with_extension("new");
    std::fs::copy(&from, &new).with_context(what)?;
    // On Windows, the program can still end after its service stopped, or a virus scan reads it.
    let start = std::time::Instant::now();
    loop {
        match std::fs::rename(&new, to) {
            Err(_) if cfg!(windows) && start.elapsed().as_secs() < 20 => std::thread::sleep(std::time::Duration::from_millis(250)),
            r => return r.with_context(what),
        }
    }
}

/// The next command must find the running service, not one that still starts.
fn wait_for(dir: Option<PathBuf>, what: &str) -> Result<()> {
    let dir = crate::state::Dir::new(dir)?;
    for _ in 0..100 {
        if dir.only_one(what).is_err() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    bail!("the service was installed, but it does not run")
}

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::state::is_root;

    const SYSTEM_DIR: &str = "/var/lib/farfold";

    fn home() -> Result<PathBuf> {
        Ok(std::env::var_os("HOME").context("no HOME")?.into())
    }

    /// root: shares folders, from the start of the computer. A user: opens drives, from the login.
    pub fn install(user: Option<String>) -> Result<()> {
        if !is_root() {
            if user.is_some() {
                bail!("--user is only for root");
            }
            let bin = home()?.join(".local/bin/farfold");
            copy(&bin)?;
            let unit = home()?.join(".config/systemd/user/farfold.service");
            std::fs::create_dir_all(unit.parent().unwrap())?;
            std::fs::write(&unit, "[Unit]\nDescription=farfold drives\nStartLimitIntervalSec=0\n\n[Service]\nExecStart=%h/.local/bin/farfold run\nRestart=always\nRestartSec=5\nTimeoutStopSec=20\nMemoryHigh=800M\nMemoryMax=1G\n\n[Install]\nWantedBy=default.target\n")?;
            command("systemctl", &["--user", "daemon-reload"])?;
            command("systemctl", &["--user", "enable", "farfold.service"])?;
            command("systemctl", &["--user", "restart", "farfold.service"])?;
            wait_for(None, "client")?;
            if let Err(e) = app(&bin) {
                println!("There is no icon for the page: {e:#}");
            }
            println!("The drives now open when you log in");
            return Ok(());
        }
        let user = user.unwrap_or_else(|| "root".into());
        if !user.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)) {
            bail!("{user:?} is not a user name");
        }
        copy(Path::new("/usr/local/bin/farfold"))?;
        command("install", &["-d", "-m", "700", "-o", &user, "-g", &format!("{}", group(&user)?), SYSTEM_DIR])?;
        // Not DynamicUser or RestrictSUIDSGID: they block `openat2`.
        std::fs::write("/etc/systemd/system/farfold.service", format!("[Unit]\nDescription=farfold shares\nWants=network-online.target\nAfter=network-online.target\nStartLimitIntervalSec=0\n\n[Service]\nUser={user}\nExecStart=/usr/local/bin/farfold --dir {SYSTEM_DIR} serve\nRestart=always\nRestartSec=5\nTimeoutStopSec=20\nMemoryHigh=800M\nMemoryMax=1G\nProtectSystem=full\nUMask=0007\nPrivateTmp=yes\nNoNewPrivileges=yes\nCapabilityBoundingSet=CAP_DAC_OVERRIDE CAP_DAC_READ_SEARCH CAP_FOWNER\nProtectKernelTunables=yes\nProtectKernelModules=yes\nProtectControlGroups=yes\nRestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK\nLockPersonality=yes\n\n[Install]\nWantedBy=multi-user.target\n"))?;
        command("systemctl", &["daemon-reload"])?;
        command("systemctl", &["enable", "farfold.service"])?;
        command("systemctl", &["restart", "farfold.service"])?;
        println!("The shares are now there when this computer is on. The service runs as {user}");
        Ok(())
    }

    fn app_files() -> Result<[PathBuf; 2]> {
        let share = home()?.join(".local/share");
        Ok([share.join("applications/farfold.desktop"), share.join("icons/hicolor/scalable/apps/farfold.svg")])
    }
    /// farfold in the list of programs. It opens the page.
    fn app(bin: &Path) -> Result<()> {
        let [entry, icon] = app_files()?;
        for f in [&entry, &icon] {
            std::fs::create_dir_all(f.parent().unwrap())?;
        }
        std::fs::write(&icon, include_str!("icon.svg"))?;
        let bin = bin.to_string_lossy().replace('\\', "\\\\\\\\").replace('"', "\\\\\"").replace('$', "\\\\$").replace('`', "\\\\`").replace('%', "%%");
        std::fs::write(&entry, format!("[Desktop Entry]\nType=Application\nName=farfold\nComment=Your drives, files and settings\nExec=\"{bin}\" ui\nIcon=farfold\nTerminal=false\nCategories=Utility;FileManager;\nKeywords=drive;share;files;\n"))?;
        Ok(())
    }

    fn group(user: &str) -> Result<String> {
        let r = Command::new("id").args(["-g", user]).output()?;
        if !r.status.success() {
            bail!("no user has the name {user}");
        }
        Ok(String::from_utf8(r.stdout)?.trim().into())
    }

    pub fn uninstall() -> Result<()> {
        if is_root() {
            command("systemctl", &["disable", "--now", "farfold.service"])?;
            std::fs::remove_file("/etc/systemd/system/farfold.service")?;
            command("systemctl", &["daemon-reload"])?;
            println!("The service is gone. The settings and the keys stay in {SYSTEM_DIR}");
        } else {
            command("systemctl", &["--user", "disable", "--now", "farfold.service"])?;
            std::fs::remove_file(home()?.join(".config/systemd/user/farfold.service"))?;
            command("systemctl", &["--user", "daemon-reload"])?;
            no_skill();
            for f in app_files()? {
                let _ = std::fs::remove_file(f);
            }
            println!("The service is gone. The settings and the keys stay");
        }
        Ok(())
    }
}

fn no_skill() {
    if let Some(home) = crate::skill::home() {
        crate::skill::set(&home, None);
    }
}

#[cfg(target_os = "macos")]
pub use mac::*;
#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    const NAME: &str = "dev.farfold.drives";

    fn plist() -> Result<PathBuf> {
        Ok(crate::act::home()?.join(format!("Library/LaunchAgents/{NAME}.plist")))
    }

    /// The programs of the person at the screen, for `launchctl`.
    fn who() -> Result<String> {
        Ok(format!("gui/{}", std::fs::metadata(crate::act::home()?)?.uid()))
    }

    /// Opens drives, from the login.
    pub fn install(user: Option<String>) -> Result<()> {
        if user.is_some() {
            bail!("--user is only for Linux");
        }
        let home = crate::act::home()?;
        let bin = home.join(".local/bin/farfold");
        copy(&bin)?;
        let file = plist()?;
        std::fs::create_dir_all(file.parent().unwrap())?;
        let text = |p: &Path| p.to_string_lossy().replace('&', "&amp;").replace('<', "&lt;");
        std::fs::write(&file, format!(r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{NAME}</string>
<key>ProgramArguments</key><array><string>{}</string><string>run</string></array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><true/>
<key>ThrottleInterval</key><integer>5</integer>
<key>ExitTimeOut</key><integer>20</integer>
<key>ProcessType</key><string>Interactive</string>
<key>StandardErrorPath</key><string>{}</string>
</dict></plist>
"#, text(&bin), text(&home.join("Library/Logs/farfold.log"))))?;
        let who = who()?;
        let _ = command("/bin/launchctl", &["bootout", &format!("{who}/{NAME}")]);
        // The old one can need a moment to end.
        let mut r = Ok(());
        for _ in 0..50 {
            r = command("/bin/launchctl", &["bootstrap", &who, &file.to_string_lossy()]);
            if r.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        r.context("the drives open when you log in at the screen of this Mac")?;
        wait_for(None, "client")?;
        if let Err(e) = app(&home, &bin) {
            println!("There is no icon for the page: {e:#}");
        }
        println!("The drives now open when you log in");
        Ok(())
    }

    /// farfold in the programs of this person. It opens the page.
    fn app(home: &Path, bin: &Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let at = home.join("Applications/farfold.app/Contents");
        std::fs::create_dir_all(at.join("MacOS"))?;
        std::fs::write(at.join("Info.plist"), r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>farfold</string>
<key>CFBundleIdentifier</key><string>farfold.page</string>
<key>CFBundleExecutable</key><string>farfold-page</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>1</string>
<key>LSUIElement</key><true/>
</dict></plist>
"#)?;
        let run = at.join("MacOS/farfold-page");
        std::fs::write(&run, format!("#!/bin/sh\nexec '{}' ui\n", bin.to_string_lossy().replace('\'', r"'\''")))?;
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        if let Ok(home) = crate::act::home() {
            let _ = std::fs::remove_dir_all(home.join("Applications/farfold.app"));
        }
        let _ = command("/bin/launchctl", &["bootout", &format!("{}/{NAME}", who()?)]);
        std::fs::remove_file(plist()?).context("the service is not installed")?;
        // It saves all that is open, and closes the drives.
        let dir = crate::state::Dir::new(None)?;
        for _ in 0..200 {
            if dir.only_one("client").is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        no_skill();
        println!("The service is gone. The settings and the keys stay");
        Ok(())
    }
}

#[cfg(windows)]
pub use windows::*;
#[cfg(windows)]
mod windows {
    use super::*;
    use crate::state::{Dir, windows_service_dir};
    use std::ffi::OsString;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use windows_service::service::*;
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    use windows_service::{define_windows_service, service_dispatcher};

    const NAME: &str = "farfold";

    fn program() -> PathBuf {
        PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or("C:\\Program Files".into())).join("farfold\\farfold.exe")
    }

    fn stop(s: &windows_service::service::Service) -> Result<()> {
        if s.query_status()?.current_state != ServiceState::Stopped {
            let _ = s.stop();
        }
        let start = Instant::now();
        while s.query_status()?.current_state != ServiceState::Stopped {
            if start.elapsed() > Duration::from_secs(30) {
                bail!("the service does not stop");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    pub fn install(user: Option<String>) -> Result<()> {
        if user.is_some() {
            bail!("--user is only for Linux");
        }
        let admin = "run this command as administrator";
        let all = ServiceAccess::ALL_ACCESS;
        let m = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
            .context(admin)?;
        let old = m.open_service(NAME, all).ok();
        if let Some(s) = &old {
            stop(s)?;
        }
        // The service has all rights. So only administrators can change its program and settings.
        if let Err(e) = copy(&program()) {
            // The version from before is better than none.
            if let Some(s) = &old {
                let _ = s.start::<&str>(&[]);
            }
            return Err(e);
        }
        let dir = windows_service_dir();
        std::fs::create_dir_all(&dir)?;
        let d = dir.to_string_lossy();
        // SYSTEM and the administrators, by number: the names have another language in some places.
        command("icacls", &[&d, "/setowner", "*S-1-5-32-544", "/T", "/Q"])?;
        command("icacls", &[&d, "/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F", "/Q"])?;
        // Commands of this person can ask the service, without administrator rights.
        // The administrator can be another account. So first the one that is at the screen.
        let script = "$n = (Get-CimInstance Win32_ComputerSystem).UserName; if ($n) { ([Security.Principal.NTAccount]$n).Translate([Security.Principal.SecurityIdentifier]).Value } else { [Security.Principal.WindowsIdentity]::GetCurrent().User.Value }";
        let me = std::process::Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", script]).output()?;
        let sid = String::from_utf8_lossy(&me.stdout).trim().to_string();
        // Azure accounts start with S-1-12-1.
        if sid.starts_with("S-1-5-21-") || sid.starts_with("S-1-12-1-") {
            std::fs::write(dir.join(USER), sid)?;
        }
        let info = ServiceInfo {
            name: NAME.into(),
            display_name: "farfold drives".into(),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: program(),
            launch_arguments: vec!["run".into(), "--service".into()],
            dependencies: vec![],
            account_name: None,
            account_password: None,
        };
        let s = match old {
            Some(s) => {
                s.change_config(&info)?;
                s
            }
            None => m.create_service(&info, all)?,
        };
        s.set_description("Opens the folders of other computers as drives.")?;
        let again = |s| ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(s) };
        s.update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86400)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![again(5), again(10), again(30)]),
        })?;
        s.set_failure_actions_on_non_crash_failures(true)?;
        s.start::<&str>(&[])?;
        wait_for(Some(dir), "client")?;
        if let Err(e) = command("powershell", &["-NoProfile", "-NonInteractive", "-Command", APP]) {
            println!("farfold is not in the Start menu or the PATH: {e:#}");
        }
        println!("The drives now open when this computer starts");
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        let m = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).context("run this command as administrator")?;
        let s = m.open_service(NAME, ServiceAccess::ALL_ACCESS).context("the service is not installed")?;
        stop(&s)?;
        s.delete()?;
        no_skill();
        let _ = command("powershell", &["-NoProfile", "-NonInteractive", "-Command", NO_APP]);
        println!("The service is gone. The settings and the keys stay in {}", windows_service_dir().display());
        Ok(())
    }

    /// farfold in the Start menu, and the command in the PATH. Other parts of the PATH stay as they
    /// are, also the ones with `%...%`. The last line tells the running programs about it.
    const APP: &str = r#"$ErrorActionPreference = 'Stop'; $d = "$env:ProgramFiles\farfold"
$k = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $true)
$p = [string]$k.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
if (-not $p) { throw 'cannot read the PATH' }
if (($p -split ';') -notcontains $d) { $k.SetValue('Path', $p.TrimEnd(';') + ';' + $d, $k.GetValueKind('Path')) }
$l = (New-Object -ComObject WScript.Shell).CreateShortcut([Environment]::GetFolderPath('CommonPrograms') + '\farfold.lnk')
$l.TargetPath = "$d\farfold.exe"; $l.Arguments = 'ui'; $l.WindowStyle = 7; $l.Description = 'Your drives, files and settings'; $l.Save()
[Environment]::SetEnvironmentVariable('FARFOLD_NEW', $null, 'Machine')"#;
    const NO_APP: &str = r#"$d = "$env:ProgramFiles\farfold"
$k = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $true)
$p = [string]$k.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
if (($p -split ';') -contains $d) { $k.SetValue('Path', (($p -split ';' | ? { $_ -ne $d }) -join ';'), $k.GetValueKind('Path')) }
Remove-Item ([Environment]::GetFolderPath('CommonPrograms') + '\farfold.lnk') -ErrorAction SilentlyContinue"#;

    const USER: &str = "user.txt";

    /// Lets the person who installed the service read one file of it.
    pub fn let_user_read(dir: &Dir, file: &str) {
        if let Ok(sid) = std::fs::read_to_string(dir.path(USER))
            && let Err(e) = command("icacls", &[&dir.path(file).to_string_lossy(), "/grant", &format!("*{sid}:R"), "/Q"])
        {
            log!("commands without administrator rights do not work: {e:#}");
        }
    }

    define_windows_service!(entry, service_main);

    /// Windows calls this program with `run --service`.
    pub fn dispatch() -> Result<()> {
        service_dispatcher::start(NAME, entry).context("only Windows can start this. Use `farfold run`")
    }

    fn service_main(_: Vec<OsString>) {
        let dir = match Dir::new(Some(windows_service_dir())) {
            Ok(d) => d,
            Err(_) => return,
        };
        let _ = crate::log::to_file(dir.path("farfold.log"));
        if let Err(e) = serve(&dir) {
            log!("the service stopped: {e:#}");
        }
    }

    fn serve(dir: &Dir) -> Result<()> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let handle = service_control_handler::register(NAME, move |c| match c {
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            ServiceControl::SessionChange(p) => {
                if p.reason == windows_service::service::SessionChangeReason::SessionLock {
                    crate::keys::SCREEN.store(true, Ordering::Relaxed);
                }
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Stop | ServiceControl::Shutdown => {
                flag.store(true, Ordering::Relaxed);
                ServiceControlHandlerResult::NoError
            }
            _ => ServiceControlHandlerResult::NotImplemented,
        })?;
        let tell = |state, code| {
            handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: state,
                controls_accepted: if state == ServiceState::Running {
                    ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN | ServiceControlAccept::SESSION_CHANGE
                } else {
                    ServiceControlAccept::empty()
                },
                exit_code: ServiceExitCode::Win32(code),
                checkpoint: 0,
                wait_hint: Duration::from_secs(20),
                process_id: None,
            })
        };
        tell(ServiceState::Running, 0)?;
        log!("the service starts");
        let r = crate::agent::run(&crate::net::Net::Internet, dir, &stop);
        // With an error code, Windows starts the service again.
        tell(ServiceState::Stopped, r.is_err() as u32)?;
        r
    }
}

/// Windows Search must not read this folder.
#[cfg(windows)]
pub fn no_index(dir: &std::path::Path) {
    let _ = std::process::Command::new("attrib").arg("+I").arg(dir).output();
}
