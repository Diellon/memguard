//! "Start with Windows" as a scheduled task. The task starts MemGuard elevated at logon
//! with no UAC prompt, and an unelevated launch hands over to it.

use windows::core::{Result, BSTR, VARIANT};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Com::*;
use windows::Win32::System::TaskScheduler::*;

const TASK: &str = "MemGuard";
/// Passed by the task, so a task-started instance never tries to hand over again.
pub const STARTUP_ARG: &str = "--startup";

/// Runs `f` on the Task Scheduler's root folder. `f` must not return COM objects: they
/// would be released after COM is shut down here, which crashes.
fn with_tasks<T>(f: impl FnOnce(&ITaskFolder) -> Result<T>) -> Result<T> {
    unsafe {
        // Fails harmlessly if this thread already joined an apartment; COM works either way.
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let r = (|| {
            let none = VARIANT::default();
            let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            svc.Connect(&none, &none, &none, &none)?;
            f(&svc.GetFolder(&BSTR::from("\\"))?)
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        r
    }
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

/// The task is there, switched on, and starts this exe (not an older copy somewhere else).
pub fn enabled() -> bool {
    let target = format!("<Command>{}</Command>", xml_escape(&exe())).to_lowercase();
    with_tasks(|folder| unsafe {
        let task = folder.GetTask(&BSTR::from(TASK))?;
        Ok(task.Enabled()?.as_bool() && task.Xml()?.to_string().to_lowercase().contains(&target))
    })
    .unwrap_or(false)
}

/// Starts the elevated instance through the task.
pub fn run_task() -> bool {
    with_tasks(|folder| unsafe {
        folder
            .GetTask(&BSTR::from(TASK))?
            .Run(&VARIANT::default())?;
        Ok(())
    })
    .is_ok()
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

/// Creates or deletes the task. Needs administrator rights.
pub fn set(on: bool) -> std::result::Result<(), String> {
    with_tasks(|folder| unsafe {
        if !on {
            return match folder.DeleteTask(&BSTR::from(TASK), 0) {
                // Already gone is fine.
                Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(()),
                r => r,
            };
        }
        let none = VARIANT::default();
        // The XML goes in directly, not through a file: a file an elevated process writes
        // where the user can write could be swapped before it is read.
        folder.RegisterTask(
            &BSTR::from(TASK),
            &BSTR::from(task_xml(&exe(), &user())),
            TASK_CREATE_OR_UPDATE.0,
            &none, // the principal comes from the XML
            &none,
            TASK_LOGON_INTERACTIVE_TOKEN,
            &none,
        )?;
        Ok(())
    })
    .map_err(|e| e.message())
}
