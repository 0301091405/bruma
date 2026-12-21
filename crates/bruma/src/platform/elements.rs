//! What Windows reports about the parts of applications (UI Automation).
//!
//! The overlay covers the whole screen, so asking "what is at this point"
//! would find Bruma itself. Instead the search starts from the window under
//! the point, as Bruma's own window list knows it, and walks down to the
//! deepest element holding the point. Every question runs on one thread of
//! its own, with short timeouts: an application that answers slowly or not
//! at all only means no element outline.

use std::cell::RefCell;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

use bruma_core::Rect;
pub use bruma_core::elements::ElementKind;
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
use windows::core::{Interface, PWSTR};

/// Programs never asked, by file name: snapping works on their pixels
/// alone. Browsers may stay heavier for a long time after being asked, so
/// each stays here until it has been measured.
pub const PIXEL_ONLY: &[&str] = &[
    "opera.exe",
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "vivaldi.exe",
];

/// How long one question may take before the answer is given up, in ms.
const TIMEOUT_MS: u32 = 200;
/// How deep the walk from the window goes at most.
const DEPTH: usize = 40;

/// Whether a program with this file name is asked about its elements.
/// `BRUMA_ASK_ALL` set asks every program, to measure what asking costs.
pub fn asks_process(name: &str) -> bool {
    std::env::var_os("BRUMA_ASK_ALL").is_some()
        || !PIXEL_ONLY.iter().any(|p| p.eq_ignore_ascii_case(name))
}

/// The file name of the program that owns `window`.
fn process_name(window: HWND) -> Option<String> {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 520];
        let mut len = buffer.len() as u32;
        let named = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        named.ok()?;
        let path = String::from_utf16_lossy(&buffer[..len as usize]);
        path.rsplit(['\\', '/']).next().map(str::to_string)
    }
}

/// One UI Automation client per thread, made on first use.
struct Client {
    automation: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    condition: IUIAutomationCondition,
}

thread_local! {
    static CLIENT: RefCell<Option<Client>> = const { RefCell::new(None) };
}

fn client() -> Result<Client, String> {
    let fail = |e: windows::core::Error| format!("UI Automation: {e}");
    unsafe {
        // Already initialised on this thread (either way) is fine.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).map_err(fail)?;
        if let Ok(second) = automation.cast::<IUIAutomation2>() {
            let _ = second.SetConnectionTimeout(TIMEOUT_MS);
            let _ = second.SetTransactionTimeout(TIMEOUT_MS);
        }
        let cache = automation.CreateCacheRequest().map_err(fail)?;
        for property in [
            UIA_BoundingRectanglePropertyId,
            UIA_ControlTypePropertyId,
            UIA_IsOffscreenPropertyId,
        ] {
            cache.AddProperty(property).map_err(fail)?;
        }
        let condition = automation.ControlViewCondition().map_err(fail)?;
        Ok(Client {
            automation,
            cache,
            condition,
        })
    }
}

// The constants keep the names Windows gives them.
#[allow(non_upper_case_globals)]
fn kind_of(id: UIA_CONTROLTYPE_ID) -> ElementKind {
    match id {
        UIA_ButtonControlTypeId
        | UIA_CheckBoxControlTypeId
        | UIA_ComboBoxControlTypeId
        | UIA_EditControlTypeId
        | UIA_HyperlinkControlTypeId
        | UIA_ListItemControlTypeId
        | UIA_MenuItemControlTypeId
        | UIA_RadioButtonControlTypeId
        | UIA_TabItemControlTypeId
        | UIA_TreeItemControlTypeId
        | UIA_SplitButtonControlTypeId
        | UIA_DataItemControlTypeId
        | UIA_HeaderItemControlTypeId
        | UIA_SliderControlTypeId
        | UIA_SpinnerControlTypeId => ElementKind::Control,
        UIA_TextControlTypeId => ElementKind::Text,
        UIA_ImageControlTypeId => ElementKind::Image,
        UIA_DocumentControlTypeId => ElementKind::Document,
        UIA_WindowControlTypeId => ElementKind::Window,
        _ => ElementKind::Container,
    }
}

/// An element's rectangle and kind from its cached properties; `None` when
/// it is off screen or has no size.
fn describe(element: &IUIAutomationElement) -> Option<(Rect, ElementKind)> {
    unsafe {
        if element.CachedIsOffscreen().ok()?.as_bool() {
            return None;
        }
        let r = element.CachedBoundingRectangle().ok()?;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || h <= 0 {
            return None;
        }
        let kind = kind_of(element.CachedControlType().ok()?);
        Some((
            Rect::new(r.left as f32, r.top as f32, w as f32, h as f32),
            kind,
        ))
    }
}

/// The elements of `window` at screen point (`x`, `y`): the deepest first,
/// ending with the window's own element. Screen coordinates, physical
/// pixels. Empty for programs on [`PIXEL_ONLY`].
pub fn chain_at(window: isize, x: i32, y: i32) -> Result<Vec<(Rect, ElementKind)>, String> {
    let hwnd = HWND(window as *mut _);
    if process_name(hwnd).is_some_and(|name| !asks_process(&name)) {
        return Ok(Vec::new());
    }
    CLIENT.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(client()?);
        }
        let c = slot.as_ref().expect("made above");
        let fail = |e: windows::core::Error| format!("UI Automation: {e}");
        let root =
            unsafe { c.automation.ElementFromHandleBuildCache(hwnd, &c.cache) }.map_err(fail)?;
        let mut chain: Vec<(Rect, ElementKind)> = Vec::new();
        if let Some(found) = describe(&root) {
            chain.push(found);
        }
        let holds = |r: &Rect| {
            (x as f32) >= r.x
                && (x as f32) < r.right()
                && (y as f32) >= r.y
                && (y as f32) < r.bottom()
        };
        let mut current = root;
        for _ in 0..DEPTH {
            let Ok(children) =
                (unsafe { current.FindAllBuildCache(TreeScope_Children, &c.condition, &c.cache) })
            else {
                break;
            };
            let count = unsafe { children.Length() }.unwrap_or(0);
            // The smallest child holding the point: where children overlap,
            // the more specific one.
            let mut best: Option<(IUIAutomationElement, Rect, ElementKind)> = None;
            for i in 0..count {
                let Ok(child) = (unsafe { children.GetElement(i) }) else {
                    continue;
                };
                let Some((rect, kind)) = describe(&child) else {
                    continue;
                };
                let smaller = best
                    .as_ref()
                    .is_none_or(|(_, b, _)| rect.w * rect.h < b.w * b.h);
                if holds(&rect) && smaller {
                    best = Some((child, rect, kind));
                }
            }
            let Some((child, rect, kind)) = best else {
                break;
            };
            chain.push((rect, kind));
            current = child;
        }
        chain.reverse();
        Ok(chain)
    })
}

/// A question for the lookup thread: what is at screen point (`x`, `y`) of
/// `window`, for the capture numbered `capture`.
#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub capture: u64,
    pub x: i32,
    pub y: i32,
    pub window: isize,
}

/// Its answer: the chain as [`chain_at`] gives it (empty when the question
/// failed), and how long it took.
#[derive(Clone, Debug)]
pub struct Answer {
    pub capture: u64,
    /// The point asked about.
    pub x: i32,
    pub y: i32,
    pub chain: Vec<(Rect, ElementKind)>,
    pub ms: u32,
}

/// The thread that answers questions, one at a time, always the newest.
pub struct Lookup {
    send: Sender<Request>,
}

impl Lookup {
    pub fn start(answer: impl Fn(Answer) + Send + 'static) -> Lookup {
        let (send, receive): (Sender<Request>, Receiver<Request>) = channel();
        let _ = std::thread::Builder::new()
            .name("bruma-elements".into())
            .spawn(move || {
                while let Ok(mut request) = receive.recv() {
                    // Questions that queued up meanwhile: only the newest counts.
                    while let Ok(newer) = receive.try_recv() {
                        request = newer;
                    }
                    let started = Instant::now();
                    let chain = chain_at(request.window, request.x, request.y).unwrap_or_default();
                    answer(Answer {
                        capture: request.capture,
                        x: request.x,
                        y: request.y,
                        chain,
                        ms: started.elapsed().as_millis() as u32,
                    });
                }
            });
        Lookup { send }
    }

    pub fn ask(&self, request: Request) {
        let _ = self.send.send(request);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::w;

    /// A window of the test's own: shown without taking the focus, with a
    /// button in it, on a thread that keeps its messages moving (UI
    /// Automation talks to the window through them).
    struct TestWindow {
        window: isize,
        button: Rect,
        thread: u32,
        /// One test window at a time: two made and asked about at once fail
        /// now and then (the app only ever asks from one thread).
        _turn: std::sync::MutexGuard<'static, ()>,
    }

    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(h, m, w, l) }
    }

    impl TestWindow {
        fn open() -> Option<TestWindow> {
            let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
            if super::super::windows::front_covers_its_monitor() {
                eprintln!("skipped: something full-screen in front");
                return None;
            }
            let (send, receive) = channel();
            std::thread::spawn(move || unsafe {
                use windows::Win32::System::Threading::GetCurrentThreadId;
                use windows::Win32::UI::HiDpi::{
                    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
                };
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let instance = GetModuleHandleW(None).unwrap().into();
                let class = WNDCLASSW {
                    lpfnWndProc: Some(proc),
                    hInstance: instance,
                    lpszClassName: w!("BrumaElementsTest"),
                    ..Default::default()
                };
                RegisterClassW(&class);
                let window = CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("BrumaElementsTest"),
                    w!("Bruma elements test"),
                    WS_OVERLAPPEDWINDOW,
                    200,
                    200,
                    400,
                    300,
                    None,
                    None,
                    Some(instance),
                    None,
                )
                .unwrap();
                let button = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("BUTTON"),
                    w!("Press"),
                    WS_CHILD | WS_VISIBLE,
                    40,
                    40,
                    120,
                    36,
                    Some(window),
                    None,
                    Some(instance),
                    None,
                )
                .unwrap();
                let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
                let mut r = RECT::default();
                let _ = GetWindowRect(button, &mut r);
                let rect = Rect::new(
                    r.left as f32,
                    r.top as f32,
                    (r.right - r.left) as f32,
                    (r.bottom - r.top) as f32,
                );
                let _ = send.send((window.0 as isize, rect, GetCurrentThreadId()));
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = DestroyWindow(window);
            });
            let (window, button, thread) = receive.recv().ok()?;
            Some(TestWindow {
                window,
                button,
                thread,
                _turn: turn,
            })
        }
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            unsafe {
                let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }

    #[test]
    fn a_button_in_our_own_window_is_found_with_its_window() {
        let Some(test) = TestWindow::open() else {
            return;
        };
        let button = test.button;
        let chain = chain_at(test.window, button.x as i32 + 10, button.y as i32 + 10).unwrap();
        assert_eq!(
            chain.first().map(|(r, k)| (*r, *k)),
            Some((button, ElementKind::Control)),
            "{chain:?}"
        );
        assert!(
            chain.iter().any(|(_, k)| *k == ElementKind::Window),
            "{chain:?}"
        );
    }

    #[test]
    fn the_lookup_thread_answers_the_newest_request() {
        let Some(test) = TestWindow::open() else {
            return;
        };
        let (send, answers) = std::sync::mpsc::channel();
        let lookup = Lookup::start(move |answer| {
            let _ = send.send(answer.capture);
        });
        let (x, y) = (test.button.x as i32 + 10, test.button.y as i32 + 10);
        for capture in 1..=3 {
            lookup.ask(Request {
                capture,
                x,
                y,
                window: test.window,
            });
        }
        let mut got = Vec::new();
        while let Ok(capture) = answers.recv_timeout(std::time::Duration::from_secs(3)) {
            got.push(capture);
            if capture == 3 {
                break;
            }
        }
        assert_eq!(got.last(), Some(&3), "{got:?}");
        assert!(got.len() <= 3, "{got:?}");
    }

    #[test]
    fn listed_programs_are_never_asked() {
        for name in PIXEL_ONLY {
            assert!(!asks_process(name));
        }
        assert!(asks_process("explorer.exe"));
        // Browsers stay on their pixels until they are measured.
        for browser in ["opera.exe", "chrome.exe", "msedge.exe", "firefox.exe"] {
            assert!(!asks_process(browser), "{browser}");
        }
    }
}
