use super::{security, system};
pub(crate) use crate::scheduler_xml::ARG;
use crate::scheduler_xml::{command_path, task_xml};
use crate::{core::win::*, settings::startup};
use std::{
    io::Write,
    os::windows::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use windows::{
    core::{BSTR, VARIANT},
    Win32::System::{
        Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
        TaskScheduler::{
            IRegisteredTask, ITaskService, TaskScheduler, TASK_STATE_QUEUED, TASK_STATE_RUNNING,
        },
    },
};
use windows_sys::Win32::{
    Security::{OWNER_SECURITY_INFORMATION, TOKEN_QUERY},
    System::{
        SystemInformation::GetSystemDirectoryW,
        Threading::{GetCurrentProcess, CREATE_NO_WINDOW},
    },
    UI::Shell::FOLDERID_ProgramFiles,
};

fn user() -> Result<(String, String)> {
    let sid = unsafe { security::sid_text(security::token(GetCurrentProcess(), TOKEN_QUERY)?.0)? };
    let task = format!("KeyMint_{}", sid.replace('-', "_"));
    Ok((sid, task))
}

fn destination() -> Result<PathBuf> {
    Ok(unsafe { security::known_folder(&FOLDERID_ProgramFiles)? }
        .join("KeyMint")
        .join("KeyMint.exe"))
}

fn exe() -> Result<PathBuf> {
    std::env::current_exe().map_err(|e| format!("无法定位灵键程序：{e}"))
}

fn task_error(err: windows::core::Error) -> String {
    format!("无法读取管理员自启状态：{err}")
}

struct RegisteredTask {
    task: IRegisteredTask,
    // COM releases the task interface before this guard uninitializes the apartment.
    _apartment: Option<system::Apartment>,
}

fn read_task(name: &str) -> Result<Option<RegisteredTask>> {
    unsafe {
        let apartment = system::Apartment::enter_if_needed()?;
        let service: ITaskService =
            CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER).map_err(task_error)?;
        let empty = VARIANT::default();
        service
            .Connect(&empty, &empty, &empty, &empty)
            .map_err(task_error)?;
        let root = service.GetFolder(&BSTR::from(r"\")).map_err(task_error)?;
        match root.GetTask(&BSTR::from(name)) {
            Ok(task) => Ok(Some(RegisteredTask {
                task,
                _apartment: apartment,
            })),
            Err(e) if e.code().0 as u32 == 0x80070002 => Ok(None),
            Err(e) => Err(task_error(e)),
        }
    }
}

fn canonical(path: &Path) -> Result<PathBuf> {
    path.canonicalize()
        .map_err(|e| format!("无法核验自启程序路径「{}」：{e}", path.display()))
}

fn check_xml(task: &RegisteredTask, sid: &str, name: &str) -> Result<(String, PathBuf)> {
    let owner = unsafe {
        task.task
            .GetSecurityDescriptor(OWNER_SECURITY_INFORMATION as i32)
    }
    .map_err(task_error)?;
    if !unsafe { security::trusted_owner(&owner.to_string(), sid)? } {
        return Err("检测到同名任务，任务所有者不匹配。".into());
    }
    let xml = unsafe { task.task.Xml() }.map_err(task_error)?.to_string();
    let path = PathBuf::from(command_path(&xml, sid, name, |account| {
        unsafe { security::account_sid_text(account) }.ok()
    })?);
    if !path.is_absolute() {
        return Err("管理员自启任务路径无效。".into());
    }
    Ok((xml, path))
}

fn verified_path(path: &Path) -> Result<PathBuf> {
    if !unsafe { security::protected_path(path)? } {
        return Err("管理员自启任务路径已变化或访问权限不安全。".into());
    }
    canonical(path)
}

fn command(args: &[&str], deadline: Instant) -> Result<()> {
    let mut path = vec![0; 32_768];
    let len = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), path.len() as u32) as usize };
    if len == 0 || len >= path.len() {
        return Err(security::error("无法定位任务计划程序"));
    }
    if Instant::now() >= deadline {
        return Err("任务计划程序操作超时。".into());
    }
    let path = PathBuf::from(OsString::from_wide(&path[..len])).join("schtasks.exe");
    let mut child = Command::new(path)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args(args)
        .spawn()
        .map_err(|e| format!("无法启动任务计划程序：{e}"))?;
    loop {
        if let Some(exit) = child
            .try_wait()
            .map_err(|e| format!("无法读取任务计划程序状态：{e}"))?
        {
            return exit
                .success()
                .then_some(())
                .ok_or_else(|| format!("任务计划程序操作失败（{exit}）。"));
        }
        if Instant::now() >= deadline {
            child
                .kill()
                .and_then(|_| child.wait())
                .map_err(|e| format!("任务计划程序超时且无法终止：{e}"))?;
            return Err("任务计划程序操作超时。".into());
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn register(name: &str, xml: &str, deadline: Instant) -> Result<()> {
    let path = destination()?;
    let base = path.parent().unwrap();
    unsafe {
        security::secure_dir(base)?;
    }
    let mut file = tempfile::Builder::new()
        .suffix(".xml")
        .tempfile_in(base)
        .map_err(|e| format!("无法创建自启任务文件：{e}"))?;
    let bytes: Vec<_> = [0xfeff]
        .into_iter()
        .chain(xml.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    file.write_all(&bytes)
        .and_then(|_| file.as_file().sync_all())
        .map_err(|e| format!("无法写入自启任务：{e}"))?;
    let path = file.into_temp_path();
    let result = command(
        &[
            "/Create",
            "/TN",
            name,
            "/XML",
            path.to_str().ok_or("无效的任务文件路径。")?,
        ],
        deadline,
    );
    let cleanup = path
        .close()
        .map_err(|e| format!("无法清理自启任务文件：{e}"));
    result.and(cleanup)
}

fn delete(name: &str, task: &RegisteredTask, deadline: Instant) -> Result<()> {
    let state = unsafe { task.task.State() }.map_err(task_error)?;
    if state == TASK_STATE_RUNNING || state == TASK_STATE_QUEUED {
        command(&["/End", "/TN", name], deadline)?;
    }
    let state = unsafe { task.task.State() }.map_err(task_error)?;
    if state == TASK_STATE_RUNNING || state == TASK_STATE_QUEUED {
        return Err("管理员自启任务尚未停止。".into());
    }
    command(&["/Delete", "/TN", name, "/F"], deadline)?;
    if read_task(name)?.is_some() {
        return Err("管理员自启任务尚未删除。".into());
    }
    Ok(())
}

pub(crate) fn status() -> Result<Option<bool>> {
    let (sid, name) = user()?;
    read_task(&name)?
        .map(|task| {
            let (_, installed) = check_xml(&task, &sid, &name)?;
            let current = canonical(&exe()?)?;
            Ok(verified_path(&installed).map_or(true, |installed| {
                !installed
                    .as_os_str()
                    .eq_ignore_ascii_case(current.as_os_str())
            }))
        })
        .transpose()
}

pub(crate) fn confirm_copy(owner: HWND) -> Result<bool> {
    let path = exe()?;
    if unsafe { security::protected_path(&path)? } {
        return Ok(false);
    }
    let text = format!("当前灵键路径允许普通用户写入，无法直接注册管理员自启。是否将当前程序复制到「{}」并使用该副本自启？选择否将保留普通权限自启方式。", destination()?.display());
    Ok(unsafe {
        MessageBoxW(
            owner,
            wide(&text).as_ptr(),
            wide(TITLE).as_ptr(),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
        ) == IDYES
    })
}

struct Install {
    dest: PathBuf,
    previous: Option<tempfile::NamedTempFile>,
}

impl Install {
    fn rollback(self) -> Result<()> {
        if let Some(backup) = self.previous {
            backup
                .persist(&self.dest)
                .map_err(|e| format!("无法恢复受保护副本：{e}"))?;
        } else {
            std::fs::remove_file(&self.dest).map_err(|e| format!("无法撤销受保护副本：{e}"))?;
        }
        Ok(())
    }
}

fn stage(source: &Path, root: &Path) -> Result<tempfile::NamedTempFile> {
    let mut out =
        tempfile::NamedTempFile::new_in(root).map_err(|e| format!("无法暂存受保护副本：{e}"))?;
    let mut input = std::fs::File::open(source).map_err(|e| format!("无法读取当前程序：{e}"))?;
    std::io::copy(&mut input, &mut out)
        .and_then(|_| out.as_file().sync_all())
        .map_err(|e| format!("无法复制当前程序：{e}"))?;
    if !unsafe { security::protected_path(out.path())? } {
        return Err("无法核验程序副本访问权限。".into());
    }
    Ok(out)
}

fn install_copy(source: &Path, dest: PathBuf) -> Result<Install> {
    let _source = unsafe { security::pin_image(source)? };
    let root = dest.parent().unwrap();
    let previous = match std::fs::symlink_metadata(&dest) {
        Ok(_) if unsafe { security::protected_path(&dest)? } => Some(stage(&dest, root)?),
        Ok(_) => return Err("已有程序副本访问权限不安全。".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("无法读取已有程序副本：{e}")),
    };
    stage(source, root)?
        .persist(&dest)
        .map_err(|e| format!("无法发布受保护副本：{e}"))?;
    Ok(Install { dest, previous })
}

pub(crate) struct Upgrade {
    created: bool,
    installed: Option<Install>,
    run: Option<Vec<u16>>,
}

impl Upgrade {
    pub(crate) fn rollback(self, error: String) -> String {
        let mut errors = vec![error];
        if self.created {
            if let Err(error) = remove(deadline()) {
                errors.push(error);
            }
        }
        if let Some(installed) = self.installed {
            if let Err(error) = installed.rollback() {
                errors.push(error);
            }
        }
        if let Err(error) = unsafe { startup::restore(self.run) } {
            errors.push(error);
        }
        errors.join(" / ")
    }
}

pub(crate) fn enable(copy: bool, deadline: Instant) -> Result<Option<Upgrade>> {
    if !unsafe { security::elevated()? } {
        return Err("注册管理员自启需要管理员权限。".into());
    }
    let source = exe()?;
    let portable = !unsafe { security::protected_path(&source)? };
    if portable && !copy {
        return Ok(None);
    }
    let path = if portable {
        let dest = destination()?;
        unsafe {
            security::secure_dir(dest.parent().unwrap())?;
        }
        dest
    } else {
        source.clone()
    };
    let (sid, name) = user()?;
    let expected = canonical(path.parent().ok_or("无法定位自启程序目录。")?)?
        .join(path.file_name().ok_or("无法定位自启程序名称。")?);
    let existing = read_task(&name)?;
    if let Some(task) = existing.as_ref() {
        let (_, actual) = check_xml(task, &sid, &name)?;
        if !verified_path(&actual).is_ok_and(|actual| {
            actual
                .as_os_str()
                .eq_ignore_ascii_case(expected.as_os_str())
        }) {
            return Err("管理员自启路径已变化。请关闭开机自启并清理旧任务，再重新开启。".into());
        }
    }
    let run = unsafe { startup::snapshot()? };
    let installed = if portable {
        Some(install_copy(&source, path.clone())?)
    } else {
        None
    };
    let mut upgrade = Upgrade {
        created: false,
        installed,
        run,
    };
    let result = (|| {
        if existing.is_none() {
            let xml = task_xml(&sid, &name, path.to_str().ok_or("无效的管理员自启路径。")?);
            if let Err(error) = register(&name, &xml, deadline) {
                upgrade.created = read_task(&name)?.is_some_and(|task| {
                    check_xml(&task, &sid, &name).is_ok_and(|(_, path)| {
                        verified_path(&path).is_ok_and(|path| path == expected)
                    })
                });
                return Err(error);
            }
            upgrade.created = true;
        }
        let task = read_task(&name)?.ok_or("注册后找不到管理员自启任务。")?;
        let (_, actual) = check_xml(&task, &sid, &name)?;
        let actual = verified_path(&actual)?;
        if !actual
            .as_os_str()
            .eq_ignore_ascii_case(expected.as_os_str())
            || unsafe { task.task.Enabled() }.map_err(task_error)?.0 == 0
        {
            return Err("管理员自启任务核验失败。".into());
        }
        unsafe { startup::set(false) }
    })();
    match result {
        Ok(()) => Ok(Some(upgrade)),
        Err(error) => Err(upgrade.rollback(error)),
    }
}

pub(crate) fn remove(deadline: Instant) -> Result<Option<String>> {
    let (sid, name) = user()?;
    if let Some(task) = read_task(&name)? {
        let (xml, _) = check_xml(&task, &sid, &name)?;
        delete(&name, &task, deadline)?;
        Ok(Some(xml))
    } else {
        Ok(None)
    }
}

pub(crate) fn restore(xml: &str) -> Result<()> {
    let (_, name) = user()?;
    register(&name, xml, Instant::now() + Duration::from_secs(4))
}

pub(crate) fn launch_scheduled() -> Result<()> {
    let exe = exe()?;
    if !unsafe { security::elevated()? && security::protected_path(&exe)? } {
        return Err("管理员自启程序路径或权限验证失败。".into());
    }
    Command::new(exe)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法启动灵键：{e}"))
}

pub(crate) fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(4)
}
