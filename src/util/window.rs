use std::{
    cell::{Cell, RefCell},
    ffi::CStr,
    marker::PhantomData,
    pin::Pin,
    ptr,
    rc::Rc,
    sync::OnceLock,
};

use windows_sys::Win32::{Foundation::*, UI::WindowsAndMessaging::*};

// Taken from:
// https://github.com/rust-windowing/winit/blob/v0.30.0/src/platform_impl/windows/util.rs#L140
fn get_instance_handle() -> HINSTANCE {
    // Gets the instance handle by taking the address of the
    // pseudo-variable created by the Microsoft linker:
    // https://devblogs.microsoft.com/oldnewthing/20041025-00/?p=37483

    // This is preferred over GetModuleHandle(NULL) because it also works in DLLs:
    // https://stackoverflow.com/questions/21718027/getmodulehandlenull-vs-hinstance

    extern "C" {
        static __ImageBase: u8;
    }
    unsafe { ptr::from_ref(&__ImageBase) as _ }
}

/// Wrapper for the arguments to the [`WNDPROC callback function`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nc-winuser-wndproc).
#[derive(Debug, Clone)]
pub struct WindowMessage {
    pub hwnd: HWND,
    pub msg: u32,
    pub wparam: WPARAM,
    pub lparam: LPARAM,
}

// Every UserData begins with this header so one native procedure can
// dispatch to the Rust function for the right state and closure types.
struct Header {
    dispatch: unsafe fn(*const Header, WindowMessage) -> Option<LRESULT>,
}

#[repr(C)]
struct UserData<S, F> {
    header: Header,
    state: S,
    wndproc: F,
}

/// Owned window handle.
///
/// Dropping the handle destroys the window.
#[derive(Debug)]
pub struct Window<S> {
    hwnd: HWND,
    _state: PhantomData<S>,
}

impl<S> Drop for Window<S> {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.hwnd) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowType {
    /// Visible window which receives broadcast messages from the desktop.
    TopLevel,

    /// [Message-Only Windows] are useful for windows that do not need to be
    /// visible and do not need access to broadcast messages from the desktop.
    ///
    /// [Message-Only Windows]:
    /// https://learn.microsoft.com/en-us/windows/win32/winmsg/window-features#message-only-windows
    MessageOnly,
}

/// Window could not be created.
///
/// Possible failure reasons:
/// * `WM_NCCREATE` message returned 0
/// * `WM_CREATE` message was handled but returned -1
/// * Reached the maximum number of 10000 window handles per process:
///   <https://devblogs.microsoft.com/oldnewthing/20070718-00/?p=25963>
#[derive(Debug)]
pub struct WindowCreationError;

pub(crate) struct WindowClass {
    pub(crate) name: &'static CStr,
    atom: OnceLock<u16>,
}

impl WindowClass {
    pub(crate) const fn new(name: &'static CStr) -> Self {
        Self {
            name,
            atom: OnceLock::new(),
        }
    }

    pub(crate) fn matches(&self, hwnd: HWND) -> bool {
        !hwnd.is_null()
            && self
                .atom
                .get()
                .is_some_and(|&atom| (unsafe { GetClassLongA(hwnd, GCW_ATOM) }) == u32::from(atom))
    }

    pub(crate) fn create<S, F>(
        &self,
        parent: HWND,
        state: S,
        handler: F,
    ) -> Result<Window<S>, WindowCreationError>
    where
        F: Fn(Pin<&S>, WindowMessage) -> Option<LRESULT> + 'static,
    {
        let class_name = self.name.as_ptr().cast();
        let instance = get_instance_handle();
        let atom = self.atom.get_or_init(|| unsafe {
            RegisterClassA(&WNDCLASSA {
                hInstance: instance,
                lpszClassName: class_name,
                lpfnWndProc: Some(wndproc),
                ..Default::default()
            })
        });
        if *atom == 0 {
            return Err(WindowCreationError);
        }

        // WM_NCCREATE takes the window's strong reference from this slot.
        let data = Rc::into_raw(Rc::new(UserData {
            header: Header {
                dispatch: dispatch::<S, F>,
            },
            state,
            wndproc: handler,
        }));
        let slot = Cell::new(data.cast::<Header>());
        let child = !parent.is_null() && parent != HWND_MESSAGE;
        let size = if child { 0 } else { CW_USEDEFAULT };
        let hwnd = unsafe {
            CreateWindowExA(
                0,
                class_name,
                ptr::null(),
                if child { WS_CHILD } else { 0 },
                size,
                size,
                size,
                size,
                parent,
                ptr::null_mut(),
                instance,
                ptr::from_ref(&slot).cast(),
            )
        };
        if !slot.get().is_null() {
            // Creation failed before the window took ownership.
            unsafe { drop(Rc::from_raw(data)) };
        }
        if hwnd.is_null() {
            return Err(WindowCreationError);
        }
        Ok(Window {
            hwnd,
            _state: PhantomData,
        })
    }
}

impl<S> Window<S> {
    /// Creates a new window with a `wndproc` closure.
    ///
    /// The `state` parameter will be allocated alongside the closure. It is
    /// meant as a convenient alternative to `Rc<State>` to access variables
    /// from both inside and outside the closure. A pinned reference to the
    /// state is passed as the first parameter to the closure.
    /// Use [`Window::state()`] to access the state from the outside.
    pub fn new<F>(
        window_type: WindowType,
        state: S,
        wndproc: F,
    ) -> Result<Self, WindowCreationError>
    where
        F: Fn(Pin<&S>, WindowMessage) -> Option<LRESULT> + 'static,
    {
        static CLASS: WindowClass = WindowClass::new(c"winmsg-executor");
        let parent = match window_type {
            WindowType::TopLevel => ptr::null_mut(),
            WindowType::MessageOnly => HWND_MESSAGE,
        };
        CLASS.create(parent, state, wndproc)
    }

    /// Same as [`Window::new()`] but allows the closure to be `FnMut`.
    ///
    /// Internally uses a `RefCell` for the closure to prevent it from being
    /// re-entered by nested message loops (e.g., from modal dialogs). Forwards
    /// nested messages to the default wndproc procedure.
    pub fn new_checked<F>(
        window_type: WindowType,
        state: S,
        wndproc: F,
    ) -> Result<Self, WindowCreationError>
    where
        F: FnMut(Pin<&S>, WindowMessage) -> Option<LRESULT> + 'static,
    {
        let wndproc = RefCell::new(wndproc);
        Self::new(window_type, state, move |state, msg| {
            // Detect when `wndproc` is re-entered, which can happen when the user
            // provided handler creates a modal dialog (e.g., a popup-menu). Rust rules
            // do not allow us to create a second mutable reference to the user-provided
            // handler. Run the default window procedure instead.
            let mut wndproc = wndproc.try_borrow_mut().ok()?;
            wndproc(state, msg)
        })
    }

    /// Transfer cleanup to the native parent or the window procedure.
    pub(crate) fn detach(self)
    where
        S: 'static,
    {
        std::mem::forget(self);
    }

    /// # Safety
    /// The caller must guarantee a live window of this state type on
    /// this thread for the entire borrow.
    pub(crate) unsafe fn state_of<'a>(hwnd: HWND) -> Option<Pin<&'a S>> {
        // The repr(C) prefix through state is independent of the closure type.
        let raw = GetWindowLongPtrA(hwnd, GWLP_USERDATA) as *const UserData<S, ()>;
        if raw.is_null() {
            return None;
        }
        Some(Pin::new_unchecked(&(*raw).state))
    }

    /// Returns this window's raw window handle.
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Returns a reference to the state shared with the `wndproc` closure.
    pub fn state(&self) -> Pin<&S> {
        unsafe { Self::state_of(self.hwnd).unwrap() }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let mut raw = GetWindowLongPtrA(hwnd, GWLP_USERDATA) as *const Header;
    if msg == WM_NCCREATE && raw.is_null() {
        // CreateWindowExA passes the stack slot only during construction.
        let create = &*(lparam as *const CREATESTRUCTA);
        let Some(slot) = create.lpCreateParams.cast::<Cell<*const Header>>().as_ref() else {
            return 0;
        };
        SetLastError(0);
        SetWindowLongPtrA(hwnd, GWLP_USERDATA, slot.get() as _);
        if GetLastError() != 0 {
            return 0;
        }
        raw = slot.replace(ptr::null());
    }
    if raw.is_null() {
        return DefWindowProcA(hwnd, msg, wparam, lparam);
    }
    if msg == WM_NCDESTROY {
        SetWindowLongPtrA(hwnd, GWLP_USERDATA, 0);
    }
    let ret = ((*raw).dispatch)(
        raw,
        WindowMessage {
            hwnd,
            msg,
            wparam,
            lparam,
        },
    );
    match msg {
        WM_CLOSE | WM_NCDESTROY => 0,
        _ => ret.unwrap_or_else(|| DefWindowProcA(hwnd, msg, wparam, lparam)),
    }
}

unsafe fn dispatch<S, F>(raw: *const Header, msg: WindowMessage) -> Option<LRESULT>
where
    F: Fn(Pin<&S>, WindowMessage) -> Option<LRESULT> + 'static,
{
    // WM_NCDESTROY takes the window's reference. Each other callback holds
    // its own in case nested dispatch destroys the window before it returns.
    let raw = raw.cast::<UserData<S, F>>();
    if msg.msg != WM_NCDESTROY {
        Rc::increment_strong_count(raw);
    }
    let data = Rc::from_raw(raw);
    (data.wndproc)(Pin::new_unchecked(&data.state), msg)
}

#[cfg(test)]
mod test {
    use crate::{FilterResult, MessageLoop};

    use super::*;
    use std::{
        cell::Cell,
        rc::{Rc, Weak},
    };

    #[test]
    fn failed_creation_drops_state() {
        let state = Rc::new(());
        for (message, result) in [(WM_NCCREATE, 0), (WM_CREATE, -1)] {
            let window = Window::new(WindowType::MessageOnly, state.clone(), move |_, msg| {
                (msg.msg == message).then_some(result)
            });
            assert!(window.is_err());
            assert_eq!(Rc::strong_count(&state), 1);
        }
    }

    #[test]
    fn state_survives_destruction_during_callback() {
        let owner = Rc::new(Cell::new(None));
        let weak = Rc::downgrade(&owner);
        let state = Rc::new(Cell::new(false));
        let window = Window::new(WindowType::MessageOnly, state.clone(), move |state, msg| {
            if msg.msg == WM_USER {
                drop(weak.upgrade().unwrap().take());
                state.set(true);
                return Some(0);
            }
            None
        })
        .unwrap();
        let hwnd = window.hwnd();
        owner.set(Some(window));
        unsafe { SendMessageA(hwnd, WM_USER, 0, 0) };
        assert!(state.get());
        assert_eq!(Rc::strong_count(&state), 1);
    }

    #[test]
    fn create_destroy_messages() {
        let mut expected_messages = [WM_NCCREATE, WM_CREATE, WM_DESTROY, WM_NCDESTROY].into_iter();
        let mut expected_message = expected_messages.next();

        // Cannot be passed as state because we need to investigate it after drop.
        let match_cnt = Rc::new(Cell::new(0));

        let w = Window::new_checked(WindowType::TopLevel, (), {
            let match_cnt = match_cnt.clone();
            move |_, msg| {
                dbg!(msg.msg);
                if msg.msg == expected_message.unwrap() {
                    expected_message = expected_messages.next();
                    match_cnt.set(match_cnt.get() + 1);
                }
                None
            }
        })
        .unwrap();

        assert_eq!(match_cnt.get(), 2); // received WM_NCCREATE, WM_CREATE in order
        drop(w);
        assert_eq!(match_cnt.get(), 4); // received WM_DESTROY, WM_NCDESTROY in order
    }

    // Reminder for myself for why `state` cannot be mutable.
    #[test]
    fn reenter_state() {
        let state = RefCell::new(false);

        let w = Rc::new_cyclic(move |this: &Weak<Window<RefCell<bool>>>| {
            let this = this.clone();
            Window::new(WindowType::MessageOnly, state, move |state, _msg| {
                let mut state = state.borrow_mut();
                if let Some(w) = this.upgrade() {
                    // here we would get the second mutable alias
                    if w.state().try_borrow_mut().is_err() {
                        *state = true;
                        unsafe { PostMessageA(w.hwnd(), WM_USER, 0, 0) };
                    }
                }
                None
            })
            .unwrap()
        });

        // Emulate a message from a user clicking on the window somewhere.
        unsafe { PostMessageA(w.hwnd(), WM_USER, 0, 0) };
        MessageLoop::run(|msg_loop, _| {
            if *w.state().borrow() {
                msg_loop.quit();
            }
            FilterResult::Forward
        });
    }
}
