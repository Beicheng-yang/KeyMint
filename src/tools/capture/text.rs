use super::*;

pub unsafe fn font(size: i32) -> HFONT {
    CreateFontW(
        -size,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        DEFAULT_CHARSET as _,
        0,
        0,
        ANTIALIASED_QUALITY as _,
        0,
        wide("Microsoft YaHei UI").as_ptr(),
    )
}

pub struct Editor {
    pub hwnd: HWND,
    font: HFONT,
    pub color: u32,
    size: i32,
    area: Area,
}

impl Editor {
    pub unsafe fn new(
        parent: HWND,
        area: Area,
        p: (i32, i32),
        size: i32,
        color: u32,
    ) -> Result<Self> {
        let right = area.x + area.w;
        let bottom = area.y + area.h;
        let x = p.0.min(right - (size * 6).min(area.w));
        let y = p.1.min(bottom - (size + 8).min(area.h));
        let area = Area {
            x,
            y,
            w: right - x,
            h: bottom - y,
        };
        let font = font(size);
        if font.is_null() {
            return Err("无法创建标注字体。".into());
        }
        let hwnd = CreateWindowExW(
            0,
            wide("EDIT").as_ptr(),
            null(),
            WS_CHILD | ES_MULTILINE as u32 | ES_WANTRETURN as u32 | ES_AUTOVSCROLL as u32,
            area.x,
            area.y,
            area.w,
            area.h,
            parent,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        if hwnd.is_null() {
            DeleteObject(font);
            return Err("无法创建文字编辑框。".into());
        }
        SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
        SendMessageW(hwnd, windows_sys::Win32::UI::Controls::EM_SETMARGINS, 3, 0);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, color as isize);
        let editor = Self {
            hwnd,
            font,
            color,
            size,
            area,
        };
        editor.fit();
        ShowWindow(hwnd, SW_SHOW);
        SetFocus(hwnd);
        InvalidateRect(parent, null(), 0);
        Ok(editor)
    }

    pub unsafe fn fit(&self) {
        use windows_sys::Win32::UI::Controls::EM_GETLINECOUNT;
        let rows = SendMessageW(self.hwnd, EM_GETLINECOUNT, 0, 0) as i32;
        let dc = GetDC(self.hwnd);
        let old = SelectObject(dc, self.font);
        let mut metrics = zeroed::<TEXTMETRICW>();
        GetTextMetricsW(dc, &mut metrics);
        SelectObject(dc, old);
        ReleaseDC(self.hwnd, dc);
        let h = (rows.max(1) * metrics.tmHeight + 2)
            .max(self.size + 8)
            .min(self.area.h);
        let mut r = zeroed();
        GetClientRect(self.hwnd, &mut r);
        if r.bottom != h {
            SetWindowPos(
                self.hwnd,
                null_mut(),
                0,
                0,
                self.area.w,
                h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            InvalidateRect(GetParent(self.hwnd), null(), 0);
        }
    }
    pub unsafe fn draw_guide(&self, dc: HDC) {
        let mut rect = zeroed();
        GetClientRect(self.hwnd, &mut rect);
        OffsetRect(&mut rect, self.area.x, self.area.y);
        InflateRect(&mut rect, 1, 1);
        SetDCBrushColor(dc, TEAL);
        FrameRect(dc, &rect, GetStockObject(DC_BRUSH));
    }

    pub unsafe fn stroke(&self) -> Option<Stroke> {
        let len = GetWindowTextLengthW(self.hwnd);
        let mut text = vec![0; len as usize + 1];
        let read = GetWindowTextW(self.hwnd, text.as_mut_ptr(), len + 1);
        text.truncate(read as usize);
        (!String::from_utf16_lossy(&text).trim().is_empty())
            .then(|| Stroke::text(self.color, self.size, self.area, text))
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
            DeleteObject(self.font);
        }
    }
}
