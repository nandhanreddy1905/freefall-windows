//! The Win32 side: a tray icon, a global shortcut and one small window with a
//! request box and a log. Requests run on a worker thread, which posts lines
//! back to this window; the window never waits on the client.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, DEFAULT_GUI_FONT, GetStockObject, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, SetFocus, UnregisterHotKey, VK_ESCAPE, VK_RETURN, VK_SPACE,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW,
    ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowTextLengthW, GetWindowTextW, HICON, HMENU, IDC_ARROW, IDI_APPLICATION, IDYES, IsWindowVisible,
    LoadCursorW, LoadIconW, MB_ICONERROR, MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
    MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, MessageBoxW, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW, SendMessageW,
    SetForegroundWindow, SetWindowPos, SetWindowTextW, ShowWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONUP,
    WM_NULL, WM_RBUTTONUP, WM_SETFONT, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::{
    Brain, HOTKEY_LABEL, Mode, Running, Sharing, check_args, client_path, consent_text, exit_summary, needs_consent,
    request_args, run_client, sharing, start_brain, stop,
};

/// The tray icon's callback message.
const WM_TRAY: u32 = WM_APP + 1;
/// A worker posted lines or an end: drain the channel.
const WM_WORKER: u32 = WM_APP + 2;
const HOTKEY_ID: i32 = 1;
const TRAY_ID: u32 = 1;

// Edit control messages (Win32_UI_Controls is not needed for three numbers).
const EM_SETSEL: u32 = 0x00B1;
const EM_REPLACESEL: u32 = 0x00C2;
const EM_SETLIMITTEXT: u32 = 0x00C5;

// Tray menu commands.
const CMD_ASK: usize = 1;
const CMD_DRY_RUN: usize = 2;
const CMD_GUIDE: usize = 3;
const CMD_STOP: usize = 4;
const CMD_QUIT: usize = 5;

const WIDTH: i32 = 620;
const HEIGHT: i32 = 360;

/// What a worker sends back to the window.
enum ToUi {
    Line(String),
    /// The request (or the startup brain check) ended.
    Done,
}

/// Shared between the window thread and the workers.
struct Shared {
    client: PathBuf,
    brain: Mutex<Option<Brain>>,
    /// The sharing line the user last said yes to, while the app runs.
    accepted: Mutex<Option<Sharing>>,
    running: Running,
    busy: AtomicBool,
    mode: Mutex<Mode>,
    tx: Mutex<mpsc::Sender<ToUi>>,
    rx: Mutex<mpsc::Receiver<ToUi>>,
    /// The window, as a number (HWND is not Send).
    hwnd: AtomicIsize,
}

impl Shared {
    fn post(&self, m: ToUi) {
        let _ = self.tx.lock().unwrap_or_else(|e| e.into_inner()).send(m);
        let hwnd = HWND(self.hwnd.load(Ordering::SeqCst) as *mut _);
        // SAFETY: posting to our own window; a closed window just drops it.
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_WORKER, WPARAM(0), LPARAM(0));
        }
    }

    fn line(&self, s: impl Into<String>) {
        self.post(ToUi::Line(s.into()));
    }

    fn mode(&self) -> Mode {
        *self.mode.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The window thread's handles. Cloned out of the thread-local before every
/// use, so no borrow is held while a menu or message box pumps messages.
#[derive(Clone)]
struct Ui {
    hwnd: HWND,
    input: HWND,
    log: HWND,
    icon: HICON,
    taskbar_created: u32,
    shared: Arc<Shared>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn ui() -> Option<Ui> {
    UI.with(|u| u.borrow().clone())
}

/// Show a startup error when there is no window yet.
pub fn fatal(message: &str) {
    // SAFETY: a plain message box with no owner.
    unsafe {
        MessageBoxW(None, &HSTRING::from(message), w!("Freefall"), MB_OK | MB_ICONERROR);
    }
}

pub fn run() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this app's path: {e}"))?;
    let client = client_path(&exe);
    if !client.is_file() {
        return Err(format!(
            "{} is missing. Put freefall-tray.exe in the same folder as freefall-windows.exe.",
            client.display()
        ));
    }
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(Shared {
        client,
        brain: Mutex::new(None),
        accepted: Mutex::new(None),
        running: Arc::default(),
        busy: AtomicBool::new(false),
        mode: Mutex::new(Mode::DryRun),
        tx: Mutex::new(tx),
        rx: Mutex::new(rx),
        hwnd: AtomicIsize::new(0),
    });
    // SAFETY: one window, its children and the message loop, all on this thread.
    unsafe { create(shared.clone()) }.map_err(|e| format!("cannot create the Freefall window: {e}"))?;
    // Start the brain now, so the first request does not wait for it.
    shared.busy.store(true, Ordering::SeqCst);
    let s = shared.clone();
    std::thread::spawn(move || {
        if ensure_brain(&s).is_some() {
            s.line(format!("Ready. Press {HOTKEY_LABEL}, type a request and press Enter."));
        }
        s.post(ToUi::Done);
    });
    // SAFETY: the message loop of this thread's window.
    unsafe { message_loop() };
    // Quit: the brain this app started stops when it is dropped.
    stop(&shared.running);
    shared.brain.lock().unwrap_or_else(|e| e.into_inner()).take();
    Ok(())
}

unsafe fn create(shared: Arc<Shared>) -> windows::core::Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("FreefallTray");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
            ..Default::default()
        };
        RegisterClassW(&wc);
        // A tool window: no taskbar button, always on top while shown.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class,
            &HSTRING::from(title(Mode::DryRun)),
            WS_CAPTION | WS_SYSMENU,
            0,
            0,
            WIDTH,
            HEIGHT,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        shared.hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
        let input = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            10,
            10,
            WIDTH - 36,
            26,
            Some(hwnd),
            Some(HMENU(std::ptr::without_provenance_mut(1))),
            Some(instance.into()),
            None,
        )?;
        let log = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | WS_VSCROLL
                | WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32),
            10,
            44,
            WIDTH - 36,
            HEIGHT - 94,
            Some(hwnd),
            Some(HMENU(std::ptr::without_provenance_mut(2))),
            Some(instance.into()),
            None,
        )?;
        let font = GetStockObject(DEFAULT_GUI_FONT);
        for h in [input, log] {
            SendMessageW(h, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        }
        // The log keeps growing for the app's lifetime: lift the 32 KB default.
        SendMessageW(log, EM_SETLIMITTEXT, Some(WPARAM(0)), Some(LPARAM(0)));
        let icon = LoadIconW(None, IDI_APPLICATION)?;
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        let ui = Ui {
            hwnd,
            input,
            log,
            icon,
            taskbar_created,
            shared,
        };
        UI.with(|u| *u.borrow_mut() = Some(ui.clone()));
        add_tray(&ui, true);
        append(
            &ui,
            "Freefall for Windows (preview). Esc hides this window; Esc twice stops a running request.",
        );
        if RegisterHotKey(
            Some(hwnd),
            HOTKEY_ID,
            MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
            VK_SPACE.0 as u32,
        )
        .is_err()
        {
            append(
                &ui,
                &format!("{HOTKEY_LABEL} is already used by another app. Open Freefall from its tray icon instead."),
            );
        }
        append(&ui, "Starting the brain...");
        Ok(())
    }
}

unsafe fn message_loop() {
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            // Enter runs the request and Esc hides the window, before the
            // edit control turns either into a character (and a beep).
            if msg.message == WM_KEYDOWN
                && let Some(ui) = ui()
                && (msg.hwnd == ui.input || msg.hwnd == ui.log)
            {
                let key = msg.wParam.0 as u16;
                if key == VK_RETURN.0 && msg.hwnd == ui.input {
                    submit(&ui);
                    continue;
                }
                if key == VK_ESCAPE.0 {
                    hide(&ui);
                    continue;
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(ui) = ui() else {
        // SAFETY: messages that arrive during CreateWindowExW, before UI is set.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_ID => {
            toggle(&ui);
            LRESULT(0)
        }
        WM_TRAY => {
            match lparam.0 as u32 {
                WM_LBUTTONUP => toggle(&ui),
                WM_RBUTTONUP => menu(&ui),
                _ => {}
            }
            LRESULT(0)
        }
        WM_WORKER => {
            drain(&ui);
            LRESULT(0)
        }
        WM_CLOSE => {
            hide(&ui);
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: our own hotkey and tray icon; ends this thread's loop.
            unsafe {
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
                let nid = tray_data(&ui);
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        // Explorer restarted: the tray icon is gone, add it again.
        m if m == ui.taskbar_created && m != 0 => {
            add_tray(&ui, false);
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn title(mode: Mode) -> String {
    match mode {
        Mode::DryRun => "Freefall - Dry run".into(),
        Mode::Guide => "Freefall - Guide".into(),
    }
}

fn copy_into(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1;
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().take(n)) {
        *d = c;
    }
}

fn tray_data(ui: &Ui) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: ui.hwnd,
        uID: TRAY_ID,
        ..Default::default()
    };
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = ui.icon;
    let busy = ui.shared.busy.load(Ordering::SeqCst);
    copy_into(
        &mut nid.szTip,
        &format!("Freefall ({HOTKEY_LABEL}){}", if busy { " - working" } else { "" }),
    );
    nid
}

fn add_tray(ui: &Ui, greet: bool) {
    let mut nid = tray_data(ui);
    if greet {
        nid.uFlags |= NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        copy_into(&mut nid.szInfoTitle, "Freefall is running");
        copy_into(&mut nid.szInfo, &format!("Press {HOTKEY_LABEL} to ask Freefall."));
    }
    // SAFETY: our own window's icon.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

fn update_tray(ui: &Ui) {
    let nid = tray_data(ui);
    // SAFETY: our own window's icon.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn append(ui: &Ui, line: &str) {
    // SAFETY: our own edit control; the string outlives the call.
    unsafe {
        let end = GetWindowTextLengthW(ui.log) as usize;
        SendMessageW(ui.log, EM_SETSEL, Some(WPARAM(end)), Some(LPARAM(end as isize)));
        let text = HSTRING::from(format!("{line}\r\n"));
        SendMessageW(
            ui.log,
            EM_REPLACESEL,
            Some(WPARAM(0)),
            Some(LPARAM(text.as_ptr() as isize)),
        );
    }
}

fn show(ui: &Ui) {
    // SAFETY: our own window, centered in the upper third of the main display.
    unsafe {
        let x = (GetSystemMetrics(SM_CXSCREEN) - WIDTH) / 2;
        let y = GetSystemMetrics(SM_CYSCREEN) / 4;
        let _ = SetWindowPos(ui.hwnd, None, x, y, WIDTH, HEIGHT, Default::default());
        let _ = ShowWindow(ui.hwnd, SW_SHOW);
        let _ = SetForegroundWindow(ui.hwnd);
        let _ = SetFocus(Some(ui.input));
    }
}

fn hide(ui: &Ui) {
    // SAFETY: our own window.
    unsafe {
        let _ = ShowWindow(ui.hwnd, SW_HIDE);
    }
}

fn toggle(ui: &Ui) {
    // SAFETY: our own window.
    if unsafe { IsWindowVisible(ui.hwnd) }.as_bool() {
        hide(ui);
    } else {
        show(ui);
    }
}

fn set_mode(ui: &Ui, mode: Mode) {
    *ui.shared.mode.lock().unwrap_or_else(|e| e.into_inner()) = mode;
    // SAFETY: our own window.
    unsafe {
        let _ = SetWindowTextW(ui.hwnd, &HSTRING::from(title(mode)));
    }
    append(ui, &format!("Mode: {}", mode.label()));
}

fn menu(ui: &Ui) {
    let busy = ui.shared.busy.load(Ordering::SeqCst);
    let mode = ui.shared.mode();
    let check = |on: bool| if on { MF_STRING | MF_CHECKED } else { MF_STRING };
    let items: [(MENU_ITEM_FLAGS, usize, String); 7] = [
        (MF_STRING, CMD_ASK, format!("Ask Freefall\t{HOTKEY_LABEL}")),
        (MF_SEPARATOR, 0, String::new()),
        (check(mode == Mode::DryRun), CMD_DRY_RUN, Mode::DryRun.label().into()),
        (check(mode == Mode::Guide), CMD_GUIDE, Mode::Guide.label().into()),
        (MF_SEPARATOR, 0, String::new()),
        (
            if busy { MF_STRING } else { MF_STRING | MF_GRAYED },
            CMD_STOP,
            "Stop the current request (Esc twice works too)".into(),
        ),
        (MF_STRING, CMD_QUIT, "Quit Freefall".into()),
    ];
    // SAFETY: a popup menu owned by this function, shown for our own window.
    let cmd = unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        for (flags, id, text) in &items {
            let text = HSTRING::from(text.as_str());
            let _ = AppendMenuW(
                m,
                *flags,
                *id,
                if flags.contains(MF_SEPARATOR) {
                    PCWSTR::null()
                } else {
                    PCWSTR(text.as_ptr())
                },
            );
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Without this the menu does not close when you click elsewhere.
        let _ = SetForegroundWindow(ui.hwnd);
        let picked = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, None, ui.hwnd, None);
        let _ = PostMessageW(Some(ui.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(m);
        picked.0 as usize
    };
    match cmd {
        CMD_ASK => show(ui),
        CMD_DRY_RUN => set_mode(ui, Mode::DryRun),
        CMD_GUIDE => set_mode(ui, Mode::Guide),
        CMD_STOP => {
            if stop(&ui.shared.running) {
                append(ui, "Stopping the current request...");
            }
        }
        CMD_QUIT => {
            stop(&ui.shared.running);
            // SAFETY: our own window; WM_DESTROY removes the icon and ends the loop.
            unsafe {
                let _ = DestroyWindow(ui.hwnd);
            }
        }
        _ => {}
    }
}

fn drain(ui: &Ui) {
    loop {
        let next = ui.shared.rx.lock().unwrap_or_else(|e| e.into_inner()).try_recv();
        match next {
            Ok(ToUi::Line(l)) => append(ui, &l),
            Ok(ToUi::Done) => {
                ui.shared.busy.store(false, Ordering::SeqCst);
                update_tray(ui);
            }
            Err(_) => break,
        }
    }
}

fn input_text(ui: &Ui) -> String {
    // SAFETY: our own edit control; the buffer outlives the call.
    unsafe {
        let n = GetWindowTextLengthW(ui.input).max(0) as usize;
        let mut buf = vec![0u16; n + 1];
        let got = GetWindowTextW(ui.input, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..got])
    }
}

fn submit(ui: &Ui) {
    let text = input_text(ui);
    if text.trim().is_empty() {
        return;
    }
    if ui.shared.busy.swap(true, Ordering::SeqCst) {
        append(
            ui,
            "Freefall is still busy. Wait for it, or press Esc twice to stop the request.",
        );
        return;
    }
    update_tray(ui);
    // SAFETY: our own edit control.
    unsafe {
        let _ = SetWindowTextW(ui.input, w!(""));
    }
    let mode = ui.shared.mode();
    append(ui, &format!("> {} [{}]", text.trim(), mode.flag()));
    let shared = ui.shared.clone();
    std::thread::spawn(move || {
        request(&shared, &text, mode);
        shared.post(ToUi::Done);
    });
}

/// The brain's URL and the environment a client run needs, starting the
/// brain when none runs yet. None (with the reason logged) when it cannot.
fn ensure_brain(shared: &Shared) -> Option<(String, Vec<(&'static str, String)>)> {
    let mut slot = shared.brain.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(b) = slot.as_mut()
        && let Some(why) = b.exited()
    {
        shared.line(format!("{why}\nStarting it again..."));
        *slot = None;
    }
    if slot.is_none() {
        match start_brain(&shared.client) {
            Ok(b) => {
                shared.line(b.note.clone());
                *slot = Some(b);
            }
            Err(e) => {
                shared.line(e);
                return None;
            }
        }
    }
    let b = slot.as_ref()?;
    Some((b.url.clone(), b.client_env()))
}

/// One request: check who the brain shares with, ask when that is new, then
/// run the client with the request. Runs on a worker thread.
fn request(shared: &Arc<Shared>, text: &str, mode: Mode) {
    let Some((url, env)) = ensure_brain(shared) else { return };
    // 1. The connection check: no frame, only the sharing line.
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = lines.clone();
    let checked = run_client(&shared.client, &check_args(&url), &env, &shared.running, move |l| {
        sink.lock().unwrap_or_else(|e| e.into_inner()).push(l)
    });
    let lines = std::mem::take(&mut *lines.lock().unwrap_or_else(|e| e.into_inner()));
    match checked {
        Ok(Some(0)) => {}
        Ok(code) => {
            for l in lines {
                shared.line(l);
            }
            shared.line(exit_summary(code));
            return;
        }
        Err(e) => {
            shared.line(e);
            return;
        }
    }
    let Some(now) = sharing(&lines) else {
        shared.line("The client did not say who the brain shares with, so nothing was sent.");
        return;
    };
    // 2. Consent before the first frame, again whenever the recipients change.
    if needs_consent(&now, shared.accepted.lock().unwrap_or_else(|e| e.into_inner()).as_ref()) {
        // SAFETY: a message box on this worker thread; it has its own loop.
        let answer = unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(consent_text(&now)),
                w!("Freefall: before your screen is shared"),
                MB_YESNO | MB_ICONQUESTION | MB_TOPMOST | MB_SETFOREGROUND,
            )
        };
        if answer != IDYES {
            shared.line("Nothing was sent: you did not accept.");
            return;
        }
        *shared.accepted.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
    }
    // 3. The request itself, its lines streamed to the log.
    let args = match request_args(&url, text, mode) {
        Ok(a) => a,
        Err(e) => {
            shared.line(e);
            return;
        }
    };
    let s = shared.clone();
    match run_client(&shared.client, &args, &env, &shared.running, move |l| s.line(l)) {
        Ok(code) => shared.line(exit_summary(code)),
        Err(e) => shared.line(e),
    }
}
