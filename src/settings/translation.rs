//! 设置中心翻译页和后台离线包操作。
//! 作者：yangyang

use super::{form, system, Form, Settings, ERROR_TEXT, INK, SS_CENTERIMAGE};
use crate::{
    core::{
        config::{TranslateConfig, TranslateMode},
        win::*,
    },
    tools::translate,
};
use std::{
    path::PathBuf,
    sync::{mpsc, Arc, Mutex},
};

pub(super) const MODES: i32 = 280;
const BASE: i32 = 283;
const KEY: i32 = 284;
const MODEL: i32 = 285;
const SAVE: i32 = 286;
const URL: i32 = 287;
const PACKAGE: i32 = 288;
const DOWNLOAD: i32 = 289;
const IMPORT_ZIP: i32 = 290;
const IMPORT_FOLDER: i32 = 291;
const REMOVE: i32 = 292;
const CANCEL: i32 = 293;
pub(super) const TIMER: usize = 3;
const PAGE: usize = 6;

pub(super) fn is_mode(id: i32) -> bool {
    (MODES..MODES + 3).contains(&id)
}

pub(super) fn handles(id: i32) -> bool {
    is_mode(id)
        || matches!(
            id,
            SAVE | DOWNLOAD | IMPORT_ZIP | IMPORT_FOLDER | REMOVE | CANCEL
        )
}

type Progress = Arc<Mutex<Option<(u64, Option<u64>)>>>;

struct Job {
    cancel: translate::Cancel,
    progress: Progress,
    reply: mpsc::Receiver<Result<()>>,
    download: bool,
    cancellable: bool,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Default)]
pub(super) struct State {
    job: Option<Job>,
    package: Option<Result<Option<String>>>,
}

enum Operation {
    Download(TranslateConfig),
    Import(PathBuf),
    Remove,
}

unsafe fn set(hwnd: HWND, id: i32, text: &str) {
    let child = GetDlgItem(hwnd, id);
    if !child.is_null() && form::window_text(child) != text {
        SetWindowTextW(child, wide(text).as_ptr());
    }
}

impl Settings {
    pub(super) unsafe fn layout_translation(&self, f: &Form) {
        let cfg = &(*self.app).config.translate;
        for (i, title) in ["免配在线", "自定义 API", "离线英翻中"]
            .into_iter()
            .enumerate()
        {
            f.button(MODES + i as i32, title, (208 + i as i32 * 158, 99, 150, 28));
        }

        f.label("API 基础地址", (208, 160, 108, 28));
        f.edit(BASE, &cfg.base_url, (320, 160, 360, 28));
        f.label("API 密钥", (208, 195, 108, 28));
        f.control(
            KEY,
            "EDIT",
            &cfg.api_key,
            ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32 | WS_BORDER | WS_TABSTOP,
            (320, 195, 360, 28),
        );
        f.label("模型", (208, 230, 108, 28));
        f.edit(MODEL, &cfg.model, (320, 230, 360, 28));
        f.label("离线包 URL", (208, 265, 108, 28));
        f.edit(URL, &cfg.package_url, (320, 265, 292, 28));
        f.button(SAVE, "保存", (620, 265, 60, 28));

        f.control(PACKAGE, "STATIC", "", SS_CENTERIMAGE, (208, 321, 472, 27));
        f.button(DOWNLOAD, "下载离线包", (208, 353, 105, 28));
        f.button(IMPORT_ZIP, "导入 ZIP", (321, 353, 100, 28));
        f.button(IMPORT_FOLDER, "导入目录", (429, 353, 100, 28));
        f.button(REMOVE, "移除", (537, 353, 65, 28));
        f.button(CANCEL, "取消", (610, 353, 70, 28));
        f.label(
            "离线模式仅可导入本地包。下载时请先选择在线模式。",
            (208, 395, 472, 30),
        );
        if self.translation.borrow().job.is_none() {
            self.translation.borrow_mut().package = Some(translate::status());
        }
        self.update_translation(f.hwnd);
    }

    pub(super) unsafe fn translation_mode_selected(&self, id: i32) -> bool {
        (*self.app).config.translate.mode == TranslateMode::ALL[(id - MODES) as usize]
    }

    pub(super) unsafe fn translation_command(&self, hwnd: HWND, id: i32) -> Result<()> {
        if id == CANCEL {
            if let Some(job) = &self.translation.borrow().job {
                if job.cancellable {
                    job.cancel.cancel();
                    set(hwnd, PACKAGE, "正在取消…");
                }
            }
            return Ok(());
        }
        if self.translation.borrow().job.is_some() {
            return Err("离线包操作正在进行。".into());
        }
        let cfg = (*self.app).config.translate.clone();
        let edits = |mode| TranslateConfig {
            mode,
            base_url: form::window_text(GetDlgItem(hwnd, BASE)).trim().into(),
            api_key: form::window_text(GetDlgItem(hwnd, KEY)).trim().into(),
            model: form::window_text(GetDlgItem(hwnd, MODEL)).trim().into(),
            package_url: form::window_text(GetDlgItem(hwnd, URL)).trim().into(),
        };
        match id {
            SAVE => {
                self.change(|next| next.translate = edits(cfg.mode))?;
                self.report(hwnd, "翻译设置已保存。", INK);
            }
            id if is_mode(id) => {
                let mode = TranslateMode::ALL[(id - MODES) as usize];
                let next = if mode == TranslateMode::OnlineCustom {
                    edits(mode)
                } else {
                    TranslateConfig { mode, ..cfg }
                };
                self.change(|cfg| cfg.translate = next)?;
            }
            DOWNLOAD if cfg.mode == TranslateMode::OfflineLocal => {
                return Err("离线模式禁止下载，请导入本地包。".into());
            }
            DOWNLOAD => self.begin_translation(hwnd, Operation::Download(cfg))?,
            IMPORT_ZIP | IMPORT_FOLDER => {
                let path = if id == IMPORT_ZIP {
                    system::choose_zip(hwnd)?
                } else {
                    system::folder(hwnd)?
                };
                if let Some(path) = path.filter(|_| self.bound_to(hwnd)) {
                    self.begin_translation(hwnd, Operation::Import(path.into()))?;
                }
            }
            REMOVE => self.begin_translation(hwnd, Operation::Remove)?,
            _ => unreachable!(),
        }
        if self.bound_to(hwnd) {
            self.update_translation(hwnd);
        }
        Ok(())
    }

    unsafe fn begin_translation(&self, hwnd: HWND, operation: Operation) -> Result<()> {
        let download = matches!(operation, Operation::Download(_));
        let cancellable = !matches!(operation, Operation::Remove);
        let cancel = translate::Cancel::default();
        let worker_cancel = cancel.clone();
        let progress = Progress::default();
        let worker_progress = Arc::clone(&progress);
        let (tx, reply) = mpsc::channel();
        if SetTimer(hwnd, TIMER, 150, None) == 0 {
            return Err("无法启动离线包状态计时器。".into());
        }
        if let Err(error) = std::thread::Builder::new()
            .name("keymint-translate-package".into())
            .spawn(move || {
                let result = match operation {
                    Operation::Download(config) => {
                        translate::download(&config, &worker_cancel, |read, total| {
                            if let Ok(mut progress) = worker_progress.lock() {
                                *progress = Some((read, total));
                            }
                        })
                    }
                    Operation::Import(path) => translate::import(&path, &worker_cancel),
                    Operation::Remove => translate::remove(),
                };
                let _ = tx.send(result);
            })
        {
            KillTimer(hwnd, TIMER);
            return Err(format!("无法启动离线包操作：{error}"));
        }
        self.translation.borrow_mut().job = Some(Job {
            cancel,
            progress,
            reply,
            download,
            cancellable,
        });
        Ok(())
    }

    pub(super) unsafe fn poll_translation(&self, hwnd: HWND) {
        let result = {
            let state = self.translation.borrow();
            state
                .job
                .as_ref()
                .and_then(|job| match job.reply.try_recv() {
                    Ok(result) => Some(result),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Some(Err("离线包操作已意外退出。".into()))
                    }
                    Err(mpsc::TryRecvError::Empty) => None,
                })
        };
        if let Some(result) = result {
            KillTimer(hwnd, TIMER);
            self.translation.borrow_mut().job = None;
            self.translation.borrow_mut().package = Some(translate::status());
            match result {
                Ok(()) => self.report(hwnd, "离线包操作已完成。", INK),
                Err(error) => self.report(hwnd, &error, ERROR_TEXT),
            }
        }
        self.update_translation(hwnd);
    }

    unsafe fn update_translation(&self, hwnd: HWND) {
        if self.page.get() != PAGE {
            return;
        }
        let state = self.translation.borrow();
        let busy = state.job.is_some();
        let can_cancel = state.job.as_ref().is_some_and(|job| job.cancellable);
        let text = if let Some(job) = &state.job {
            if job.download {
                let bytes = job.progress.lock().ok().and_then(|guard| *guard);
                match bytes {
                    Some((read, Some(total))) if total > 0 && read >= total => {
                        "下载完成，正在校验并安装…".into()
                    }
                    Some((read, Some(total))) if total > 0 => {
                        format!("正在下载离线包 · {}%", read * 100 / total)
                    }
                    Some((read, _)) => {
                        format!("正在下载或校验 · {:.1} MB", read as f64 / (1024. * 1024.))
                    }
                    None => "正在连接下载服务…".into(),
                }
            } else {
                "正在处理离线包…".into()
            }
        } else {
            match &state.package {
                Some(Ok(Some(version))) => format!("离线英翻中包已安装 · {version}"),
                Some(Err(error)) => error.clone(),
                _ => "离线英翻中包未安装".into(),
            }
        };
        let can_remove = matches!(state.package, Some(Ok(Some(_)) | Err(_)));
        drop(state);
        let offline = (*self.app).config.translate.mode == TranslateMode::OfflineLocal;
        set(hwnd, PACKAGE, &text);
        for id in MODES..MODES + 3 {
            EnableWindow(GetDlgItem(hwnd, id), i32::from(!busy));
        }
        for (id, enabled) in [
            (DOWNLOAD, !busy && !offline),
            (IMPORT_ZIP, !busy),
            (IMPORT_FOLDER, !busy),
            (REMOVE, !busy && can_remove),
            (SAVE, !busy),
            (CANCEL, can_cancel),
        ] {
            EnableWindow(GetDlgItem(hwnd, id), i32::from(enabled));
        }
    }

    pub(super) unsafe fn close_translation(&self, hwnd: HWND) {
        KillTimer(hwnd, TIMER);
        self.translation.borrow_mut().job = None;
    }
}
