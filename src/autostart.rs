//! "Start with Windows" as a scheduled task. The task starts MemGuard elevated at logon
//! with no UAC prompt, and an unelevated launch hands over to it.

use std::os::windows::process::CommandExt;
use std::process::{Command, Output};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

const TASK: &str = "MemGuard";
/// Passed by the task, so a task-started instance never tries to hand over again.
pub const STARTUP_ARG: &str = "--startup";

fn schtasks(args: &[&str]) -> Option<Output> {
    Command::new("schtasks")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .ok()
}

pub fn exe() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// schtasks prints its XML as UTF-16 on some systems and in the ANSI code page on others.
fn decode(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.get(1) == Some(&0) {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// The task exists and starts this exe (not an older copy somewhere else).
pub fn enabled() -> bool {
    let Some(out) = schtasks(&["/Query", "/TN", TASK, "/XML"]) else {
        return false;
    };
    let target = format!("<Command>{}</Command>", xml_escape(&exe())).to_lowercase();
    out.status.success() && decode(&out.stdout).to_lowercase().contains(&target)
}

/// Starts the elevated instance through the task.
pub fn run_task() -> bool {
    schtasks(&["/Run", "/TN", TASK]).is_some_and(|o| o.status.success())
}

fn user() -> String {
    let var = |k| std::env::var(k).unwrap_or_default();
    format!("{}\\{}", var("USERDOMAIN"), var("USERNAME"))
}

fn task_xml(exe: &str, user: &str) -> String {
    let (exe, user) = (xml_escape(exe), xml_escape(user));
    // Defaults that would break a tray app are overridden: no 3-day time limit, runs on
    // battery, normal priority (the default 7 is below normal).
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Starts MemGuard at logon with administrator rights, without a UAC prompt.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>{STARTUP_ARG}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

fn failure(out: Option<Output>) -> Result<(), String> {
    match out {
        Some(o) if o.status.success() => Ok(()),
        Some(o) => Err(decode(&o.stderr).trim().to_string()),
        None => Err("could not run schtasks".into()),
    }
}

/// Creates or deletes the task. Needs administrator rights.
pub fn set(on: bool) -> Result<(), String> {
    if !on {
        let r = failure(schtasks(&["/Delete", "/TN", TASK, "/F"]));
        // Already gone is fine.
        return if r.is_err()
            && schtasks(&["/Query", "/TN", TASK]).is_some_and(|o| !o.status.success())
        {
            Ok(())
        } else {
            r
        };
    }
    register(&task_xml(&exe(), &user())).map_err(|e| e.message())
}

/// Registers the task through the Task Scheduler COM API. No XML file: a file an
/// elevated process writes where the user can write could be swapped before it is read.
fn register(xml: &str) -> windows::core::Result<()> {
    use windows::core::{BSTR, VARIANT};
    use windows::Win32::System::Com::*;
    use windows::Win32::System::TaskScheduler::*;
    unsafe {
        // Fails harmlessly if this thread already joined an apartment; COM works either way.
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let r = (|| {
            let none = VARIANT::default();
            let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            svc.Connect(&none, &none, &none, &none)?;
            svc.GetFolder(&BSTR::from("\\"))?.RegisterTask(
                &BSTR::from(TASK),
                &BSTR::from(xml),
                TASK_CREATE_OR_UPDATE.0,
                &none, // the principal comes from the XML
                &none,
                TASK_LOGON_INTERACTIVE_TOKEN,
                &none,
            )?;
            Ok(())
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        r
    }
}
