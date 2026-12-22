use std::{
    cell::{Cell, RefCell},
    marker::PhantomData,
    pin::Pin,
    ptr,
    rc::Rc,
    sync::Once,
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

struct SubClassInformation {
    wndproc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    // Erased pointer type allows `wndproc_setup` to be free of generics.
    // It simply forwards the pointer and does not need to know type details.
    user_data: Cell<*const ()>,
}

/// Wrapper for the arguments to the [`WNDPROC callback function`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nc-winuser-wndproc).
#[derive(Debug, Clone)]
pub struct WindowMessage {
    pub hwnd: HWND,
    pub msg: u32,
    pub wparam: WPARAM,
    pub lparam: LPARAM,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowLifecycle {
    Creating,
    Valid,
    Dropping,
    Destroyed,
}

#[repr(C)]
struct SharedState<S> {
    lifecycle: Cell<WindowLifecycle>,
    state: S,
}

#[repr(C)]
struct Shared<S, F> {
    // Keep this first so Window<S> can borrow it without knowing F.
    data: SharedState<S>,
    wndproc_closure: F,
}

/// Owned window handle.
///
/// Dropping the handle destroys the window.
pub struct Window<S> {
    hwnd: HWND,
    _state: PhantomData<S>,
}

impl<S> Drop for Window<S> {
    fn drop(&mut self) {
        self.shared_state().lifecycle.set(WindowLifecycle::Dropping);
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
/// * `WM_NCCREATE` message was handled and returned 0
/// * `WM_CREATE` message was handled but returned -1
/// * Reached the maximum number of 10000 window handles per process:
///   <https://devblogs.microsoft.com/oldnewthing/20070718-00/?p=25963>
#[derive(Debug)]
pub struct WindowCreationError;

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
        wndproc_closure: F,
    ) -> Result<Self, WindowCreationError>
    where
        F: Fn(Pin<&S>, WindowMessage) -> Option<LRESULT> + 'static,
    {
        let class_name = c"winmsg-executor".as_ptr().cast();

        // A class must only be unregistered when it was registered from a DLL which
        // is unloaded during program execution: For now, an unsupported use case.
        static CLASS_REGISTRATION: Once = Once::new();
        CLASS_REGISTRATION.call_once(|| {
            let mut wnd_class: WNDCLASSA = unsafe { std::mem::zeroed() };
            wnd_class.lpfnWndProc = Some(wndproc_setup);
            wnd_class.hInstance = get_instance_handle();
            wnd_class.lpszClassName = class_name;
            unsafe { RegisterClassA(&wnd_class) };
        });

        // Pass the closure and state as user data to our typed window process.
        let shared = Rc::pin(Shared {
            data: SharedState {
                lifecycle: Cell::new(WindowLifecycle::Creating),
                state,
            },
            wndproc_closure,
        });
        // SAFETY: The raw owner keeps the allocation pinned until it is released.
        let user_data_ptr = Rc::into_raw(unsafe { Pin::into_inner_unchecked(shared.clone()) });

        // We cannot set the user data at this point because the window handle is not yet created.
        // Pass the correctly typed window procedure and user data pointer as arguments to
        // `CreateWindowExA()` and set them in `wndproc_setup()` when receiving `WM_NCCREATE`.
        let subclassinfo = SubClassInformation {
            wndproc: wndproc_typed::<S, F>,
            user_data: Cell::new(user_data_ptr.cast()),
        };

        let hwnd = unsafe {
            CreateWindowExA(
                0,
                class_name,
                ptr::null(),
                0,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                match window_type {
                    WindowType::TopLevel => ptr::null_mut(),
                    WindowType::MessageOnly => HWND_MESSAGE,
                },
                ptr::null_mut(),
                get_instance_handle(),
                // The subclass info can be passed as a pointer to the
                // stack-allocated variable because it will only be accessed
                // during the `CreateWindowExA()` call and not afterwards.
                ptr::from_ref(&subclassinfo).cast(),
            )
        };
        if !subclassinfo.user_data.get().is_null() {
            // SAFETY: WM_NCCREATE did not take ownership of the raw reference.
            unsafe { drop(Rc::from_raw(user_data_ptr)) };
        }
        if hwnd.is_null() || shared.data.lifecycle.get() == WindowLifecycle::Destroyed {
            return Err(WindowCreationError);
        }

        shared.data.lifecycle.set(WindowLifecycle::Valid);
        Ok(Self {
            hwnd,
            _state: PhantomData,
        })
    }

    /// Same as [`Window::new()`] but allows the closure to be `FnMut`.
    ///
    /// Internally uses a `RefCell` for the closure to prevent it from being
    /// re-entered by nested message loops (e.g., from modal dialogs). Forwards
    /// nested messages to the default wndproc procedure.
    pub fn new_checked<F>(
        window_type: WindowType,
        state: S,
        wndproc_closure: F,
    ) -> Result<Self, WindowCreationError>
    where
        F: FnMut(Pin<&S>, WindowMessage) -> Option<LRESULT> + 'static,
    {
        let wndproc_closure = RefCell::new(wndproc_closure);
        Self::new(window_type, state, move |state, msg| {
            // Detect when `wndproc_closure` is re-entered, which can happen when the user
            // provided handler creates a modal dialog (e.g., a popup-menu). Rust rules
            // do not allow us to create a second mutable reference to the user-provided
            // handler. Run the default window procedure instead.
            let mut wndproc_closure = wndproc_closure.try_borrow_mut().ok()?;
            wndproc_closure(state, msg)
        })
    }

    /// Returns this window's raw window handle.
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Returns a reference to the state shared with the `wndproc` closure.
    pub fn state(&self) -> Pin<&S> {
        // SAFETY: The window holds the pinned allocation for this borrow.
        unsafe { Pin::new_unchecked(&self.shared_state().state) }
    }

    fn shared_state(&self) -> &SharedState<S> {
        let state = unsafe { GetWindowLongPtrA(self.hwnd, GWLP_USERDATA) } as *const SharedState<S>;
        assert!(!state.is_null(), "window has no user data");
        // SAFETY: SharedState<S> is the first field of the repr(C) allocation.
        // The window owns a strong reference until WM_NCDESTROY during Drop.
        unsafe { &*state }
    }
}

unsafe extern "system" fn wndproc_setup(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let create_params = lparam as *const CREATESTRUCTA;
        let subclassinfo = &*((*create_params).lpCreateParams as *const SubClassInformation);

        // Replace our `wndproc` with the one using the correct type.
        SetWindowLongPtrA(hwnd, GWLP_WNDPROC, subclassinfo.wndproc as usize as _);

        // Attach user data to the window so it can be accessed from the
        // `wndproc` callback function when receiving other messages.
        // https://devblogs.microsoft.com/oldnewthing/20191014-00/?p=102992
        SetWindowLongPtrA(
            hwnd,
            GWLP_USERDATA,
            subclassinfo.user_data.replace(ptr::null()) as _,
        );

        // Forward this message to the freshly registered subclass wndproc.
        SendMessageA(hwnd, msg, wparam, lparam)
    } else {
        // This code path is only reached for messages before `WM_NCCREATE`.
        // On Windows 10/11 `WM_GETMINMAXINFO` is the first and only message
        // before `WM_NCCREATE`.
        DefWindowProcA(hwnd, msg, wparam, lparam)
    }
}

unsafe extern "system" fn wndproc_typed<S, F>(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT
where
    F: Fn(Pin<&S>, WindowMessage) -> Option<LRESULT> + 'static,
{
    let shared_ptr = unsafe { GetWindowLongPtrA(hwnd, GWLP_USERDATA) as *const Shared<S, F> };
    assert!(
        !shared_ptr.is_null(),
        "window handle is invalid or has no user data"
    );
    let shared = unsafe {
        Rc::increment_strong_count(shared_ptr);
        Rc::from_raw(shared_ptr)
    };
    let ret = (shared.wndproc_closure)(
        Pin::new_unchecked(&shared.data.state),
        WindowMessage {
            hwnd,
            msg,
            wparam,
            lparam,
        },
    );

    if msg == WM_CLOSE {
        // We manage the window lifetime ourselves. Prevent the default
        // handler from calling `DestroyWindow()` to keep the state
        // allocated until the window wrapper struct is dropped.
        return 0;
    }

    if msg == WM_NCDESTROY {
        // Windows also destroys the window when creation is rejected.
        assert!(
            matches!(
                shared.data.lifecycle.replace(WindowLifecycle::Destroyed),
                WindowLifecycle::Creating | WindowLifecycle::Dropping
            ),
            "unexpected WM_NCDESTROY received"
        );
        // This is the very last message received by this function before
        // the window is destroyed. Release the windows user data reference.
        unsafe { Rc::decrement_strong_count(shared_ptr) };
        SetWindowLongPtrA(hwnd, GWLP_USERDATA, 0);
        return 0;
    }

    ret.unwrap_or_else(|| DefWindowProcA(hwnd, msg, wparam, lparam))
}

#[cfg(test)]
mod test {
    use crate::{FilterResult, MessageLoop};

    use super::*;
    use std::{
        cell::Cell,
        env,
        process::Command,
        rc::{Rc, Weak},
    };

    #[test]
    fn creation_rejected_in_wm_nccreate_returns_error() {
        assert_creation_rejected(WM_NCCREATE, 0);
    }

    #[test]
    fn creation_rejected_in_wm_create_returns_error() {
        assert_creation_rejected(WM_CREATE, -1);
    }

    fn assert_creation_rejected(reject_message: u32, result: LRESULT) {
        let rejected = Rc::new(Cell::new(false));
        let window = Window::new(WindowType::MessageOnly, (), {
            let rejected = Rc::clone(&rejected);
            move |_, msg| {
                if msg.msg == reject_message {
                    rejected.set(true);
                    return Some(result);
                }
                None
            }
        });
        assert!(
            rejected.get(),
            "the callback did not receive {reject_message:#x}"
        );
        assert!(matches!(window, Err(WindowCreationError)));
    }

    #[test]
    fn destroy_from_closure() {
        const CHILD: &str = "WINMSG_EXECUTOR_DESTROY_FROM_CLOSURE_CHILD";

        if env::var_os(CHILD).is_some() {
            let w = Window::new(WindowType::MessageOnly, (), |_, msg| {
                if msg.msg == WM_USER {
                    unsafe { DestroyWindow(msg.hwnd) };
                }
                None
            })
            .unwrap();

            unsafe { SendMessageA(w.hwnd(), WM_USER, 0, 0) };
            return;
        }

        // A panic in the Win32 callback aborts its process.
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "util::window::test::destroy_from_closure",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("failed to run destroy_from_closure in a child process");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("unexpected WM_NCDESTROY received"),
            "expected the child to abort with the destruction panic, got {}\n{stderr}",
            output.status
        );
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
                msg_loop.force_quit();
            }
            FilterResult::Forward
        });
    }
}
