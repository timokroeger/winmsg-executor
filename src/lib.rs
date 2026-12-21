#![doc = include_str!("../README.md")]

mod task;
pub mod util;

use std::{
    any::Any,
    cell::Cell,
    future::Future,
    mem,
    panic::{self, AssertUnwindSafe},
    pin::Pin,
    ptr,
    rc::{Rc, Weak},
    task::{Context, Poll, Waker},
};

use util::MsgFilterHook;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

type Panic = Box<dyn Any + Send>;
thread_local! {
    static PANIC_PAYLOAD: Cell<Option<Panic>> = const { Cell::new(None) };
}

// Never unwind through a Windows callback. Resume at the next Rust pump boundary.
fn record_panic(payload: Panic) {
    PANIC_PAYLOAD.with(|slot| {
        if let Some(first) = slot.take() {
            slot.set(Some(first));
            // A second panic payload may itself panic on drop.
            mem::forget(payload);
        } else {
            slot.set(Some(payload));
        }
    });
}

fn resume_panic() {
    if let Some(payload) = PANIC_PAYLOAD.take() {
        panic::resume_unwind(payload);
    }
}

enum Join<T> {
    Pending(Option<Waker>),
    Ready(T),
    Gone,
}

// Dropping the handle discards the waiter immediately. The task only holds
// a weak reference and can still run to completion in the current scope.
struct Sender<T>(Weak<Cell<Join<T>>>);

impl<T> Sender<T> {
    fn finish(&mut self, state: Join<T>) {
        if let Some(slot) = mem::take(&mut self.0).upgrade() {
            if let Join::Pending(Some(waker)) = slot.replace(state) {
                waker.wake();
            }
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.finish(Join::Gone);
    }
}

/// A thread-local handle to a spawned task's result.
///
/// Dropping the handle detaches the task until it finishes or its scope ends.
/// A completed result can still be collected after the scope ends. Awaiting a
/// cancelled task or polling a handle after taking its result panics.
pub struct JoinHandle<T>(Rc<Cell<Join<T>>>);

impl<T> Future for JoinHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let waiter = cx.waker().clone();
        match self.0.replace(Join::Gone) {
            Join::Ready(value) => Poll::Ready(value),
            Join::Pending(previous) => {
                self.0.set(Join::Pending(Some(waiter)));
                drop(previous);
                Poll::Pending
            }
            Join::Gone => panic!("task cancelled or result already taken"),
        }
    }
}

/// Spawns a future in the current [`block_on()`] or [`MessageLoop::run()`] scope.
///
/// Spawned tasks share the scope of the task that spawned them. They can outlive
/// that task, but unfinished tasks are cancelled when the scope returns.
///
/// # Panics
///
/// Panics if called outside an active scope.
///
/// # Examples
///
/// This example is a compile-time test to ensure that we only accept `'static`
/// return types to prevent <https://github.com/rust-lang/rust/issues/84366>.
///
/// ```compile_fail
/// fn test_fn<'a>() {
///     let closure = || -> &'a str { "" };
///     winmsg_executor::spawn_local(async move { closure() });
/// }
/// ```
pub fn spawn_local<T: 'static>(future: impl Future<Output = T> + 'static) -> JoinHandle<T> {
    let slot = Rc::new(Cell::new(Join::Pending(None)));
    let mut sender = Sender(Rc::downgrade(&slot));
    task::spawn(Box::pin(async move {
        sender.finish(Join::Ready(future.await));
    }));
    JoinHandle(slot)
}

/// Runs a possibly borrowed future on the calling thread's message loop.
///
/// Each call owns a fresh scope. Pending tasks spawned in it are dropped on
/// this thread before returning, including when a panic unwinds the loop.
///
/// # Panics
///
/// Panics if the message loop quits before the future completes, for example
/// after a call to `PostQuitMessage()`.
pub fn block_on<T>(future: impl Future<Output = T>) -> T {
    let msg_loop = MessageLoop::new();
    let mut result = None;
    let root = async {
        result = Some(future.await);
        msg_loop.quit();
    };
    task::scope(Some(Box::pin(root)), || {
        msg_loop.run_loop(|_| FilterResult::Forward)
    });
    resume_panic();
    result.expect("received unexpected quit message")
}

/// Return value of the filter closure passed to [`MessageLoop::run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterResult {
    /// The message is forwarded to the window procedure.
    Forward,

    /// The message is dropped and not forwarded to the window procedure.
    Drop,
}

/// Abstract representation of a message loop.
///
/// Not directly constructible. Use [`MessageLoop::run`] to create a message
/// loop. The message loop struct is used to control message loop behavior
/// by passing it as an argument to the filter closure of [`MessageLoop::run`].
pub struct MessageLoop {
    quit: Cell<bool>,
}

impl MessageLoop {
    fn new() -> Self {
        Self {
            quit: Cell::new(false),
        }
    }

    fn run_loop(&self, filter: impl Fn(&MSG) -> FilterResult) {
        while !self.quit.get() {
            let mut msg = MSG::default();
            match unsafe { GetMessageA(&mut msg, ptr::null_mut(), 0, 0) } {
                -1 => panic!("GetMessage failed: {}", std::io::Error::last_os_error()),
                0 => break,
                _ => {}
            }
            if task::is_wake(&msg) || filter(&msg) == FilterResult::Forward {
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageA(&msg);
                }
            }
            resume_panic();
        }
    }

    /// Runs the message loop with a filter closure to inspect and drop messages before
    /// they are dispatched to their respective window procedures.
    ///
    /// Use the [`FilterResult`] return value to control how the message is handled.
    /// The first argument to the filter closure is the [`MessageLoop`] struct itself,
    /// which can be used to quit the message loop.
    ///
    /// Like [`block_on()`], this function runs any tasks spawned from the same thread
    /// using [`spawn_local()`]. Pending tasks are cancelled when this function returns.
    ///
    /// Installs a [`WH_MSGFILTER`] hook to allow inspection of messages while modal
    /// windows are open.
    ///
    /// # Panics and Reentrancy
    ///
    /// Panics if called from within another [`MessageLoop::run()`] filter closure.
    ///
    /// A call to [`block_on()`] from within the filter closure creates a nested message
    /// loop, which causes the filter closure to be re-entered when a modal window is open.
    ///
    /// [`WH_MSGFILTER`]: (https://learn.microsoft.com/en-us/windows/win32/winmsg/about-hooks#wh_msgfilter-and-wh_sysmsgfilter)
    pub fn run(filter: impl Fn(&MessageLoop, &MSG) -> FilterResult) {
        let msg_loop = MessageLoop::new();

        task::scope(None, || {
            // Modal loops such as popup menus can re-enter this filter.
            // SAFETY: The guard unregisters the hook before its borrows expire.
            let _hook = unsafe {
                MsgFilterHook::register(|msg| {
                    if task::is_wake(msg) {
                        return false;
                    }
                    let result = panic::catch_unwind(AssertUnwindSafe(|| filter(&msg_loop, msg)));
                    if msg_loop.quit.get() || result.is_err() {
                        PostMessageA(msg.hwnd, WM_QUIT, 0, 0);
                    }
                    match result {
                        Ok(action) => action == FilterResult::Drop,
                        Err(payload) => {
                            record_panic(payload);
                            false
                        }
                    }
                })
            };
            msg_loop.run_loop(|msg| filter(&msg_loop, msg));
        });
        resume_panic();
    }

    /// Quits the message loop as soon as possible.
    pub fn quit(&self) {
        self.quit.set(true);
    }

    /// Quits the message loop when there are no more messages to process.
    pub fn quit_when_idle(&self) {
        unsafe { PostQuitMessage(0) };
    }
}

#[cfg(test)]
mod test {
    use std::{ffi::CStr, future::poll_fn};

    use windows_sys::Win32::Foundation::HWND;

    use super::*;
    use util::{Window, WindowType};

    fn post_thread_message(msg: u32) {
        unsafe { PostMessageA(ptr::null_mut(), msg, 0, 0) };
    }

    #[test]
    #[should_panic]
    fn panic_in_dispatcher() {
        post_thread_message(WM_USER);
        MessageLoop::run(|_, _| panic!());
    }

    #[test]
    fn message_loop_quit() {
        for i in 0..10 {
            post_thread_message(WM_USER + i);
        }
        MessageLoop::run(|msg_loop, msg| {
            // This is the only message we observe because we quit the
            // loop right after it is received.
            assert_eq!(msg.message, WM_USER);
            msg_loop.quit();
            FilterResult::Drop
        });
    }

    #[test]
    fn message_loop_quit_when_idle() {
        for i in 0..10 {
            post_thread_message(WM_USER + i);
        }
        let expected_msg = Cell::new(0);
        MessageLoop::run(|msg_loop, msg| {
            assert_eq!(msg.message, WM_USER + expected_msg.get());
            expected_msg.set(expected_msg.get() + 1);
            msg_loop.quit_when_idle();
            FilterResult::Drop
        });
        assert_eq!(expected_msg.get(), 10);
    }

    #[test]
    fn nested_block_on() {
        let count: Cell<usize> = Cell::new(0);

        block_on(async {
            assert_eq!(count.get(), 0);
            count.set(count.get() + 1);

            block_on(async {
                assert_eq!(count.get(), 1);
                count.set(count.get() + 1);
            });

            assert_eq!(count.get(), 2);
            count.set(count.get() + 1);
        });

        assert_eq!(count.get(), 3);
    }

    #[test]
    #[should_panic]
    fn nested_message_loop() {
        post_thread_message(WM_USER);
        MessageLoop::run(|_, _| {
            MessageLoop::run(|_, _| FilterResult::Drop);
            FilterResult::Drop
        });
    }

    async fn yield_now() {
        let mut yielded = false;
        poll_fn(|cx| {
            if yielded {
                Poll::Ready(())
            } else {
                yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
    }

    #[test]
    fn nested_message_loop_block_on() {
        let inner_executed = Cell::new(false);

        post_thread_message(WM_USER);
        MessageLoop::run(|msg_loop, _| {
            block_on(async {
                inner_executed.set(true);
            });
            msg_loop.quit();
            FilterResult::Forward
        });

        assert!(inner_executed.get());
    }

    #[test]
    fn nested_message_loop_block_on_quit() {
        post_thread_message(WM_USER);
        MessageLoop::run(|msg_loop, _| {
            block_on(async {
                msg_loop.quit();
            });
            FilterResult::Forward
        });
    }

    fn window_by_name(name: &CStr) -> HWND {
        unsafe { FindWindowA(ptr::null_mut(), name.as_ptr() as _) }
    }

    #[test]
    fn running_spawned_with_modal_dialog() {
        // The window name must be unique for each test because cargo runs tests
        // in parallel and we do not want to close the window of another test.
        let window_name = c"running_spawned_with_modal_dialog";

        block_on(async {
            let task = spawn_local(async move {
                // Wait for modal window to be open.
                while window_by_name(window_name).is_null() {
                    yield_now().await;
                }

                // Do some async work with modal dialog open.
                for _ in 0..10 {
                    yield_now().await;
                }

                // Close the modal window.
                unsafe {
                    SendMessageA(window_by_name(window_name), WM_CLOSE, 0, 0);
                }
            });

            unsafe {
                MessageBoxA(
                    ptr::null_mut(),
                    ptr::null_mut(),
                    window_name.as_ptr() as _,
                    0,
                );
            }
            task.await;
        });
    }

    // This test does not actually expect the library to panic.
    // The panic is rather an convenient way to signal if the filter closure is
    // reentered (which is the expected behaviour).
    #[test]
    #[should_panic(expected = "Filter closure reentered")]
    fn reenter_filter_closure_panic() {
        // The window name must be unique for each test because cargo runs tests
        // in parallel and we do not want to close the window of another test.
        let window_name = c"reenter_filter_closure";

        post_thread_message(WM_USER);

        let running_filter_closure = Cell::new(false);
        MessageLoop::run(|_, msg| {
            assert!(
                !running_filter_closure.replace(true),
                "Filter closure reentered"
            );

            if msg.hwnd.is_null() && msg.message == WM_USER {
                unsafe {
                    MessageBoxA(
                        ptr::null_mut(),
                        ptr::null_mut(),
                        window_name.as_ptr() as _,
                        0,
                    );
                }
            }

            running_filter_closure.set(false);
            FilterResult::Forward
        });
    }

    #[test]
    fn reenter_filter_closure_quit() {
        // The window name must be unique for each test because cargo runs tests
        // in parallel and we do not want to close the window of another test.
        let window_name = c"reenter_filter_closure";

        post_thread_message(WM_USER);

        let running_filter_closure = Cell::new(false);
        MessageLoop::run(|msg_loop, msg| {
            if running_filter_closure.replace(true) {
                msg_loop.quit();
            }

            if msg.hwnd.is_null() && msg.message == WM_USER {
                unsafe {
                    MessageBoxA(
                        ptr::null_mut(),
                        ptr::null_mut(),
                        window_name.as_ptr() as _,
                        0,
                    );
                }
            }

            running_filter_closure.set(false);
            FilterResult::Forward
        });
    }

    #[test]
    fn message_loop_with_modal_dialog() {
        // The window name must be unique for each test because cargo runs tests
        // in parallel and we do not want to close the window of another test.
        let window_name = c"message_loop_with_modal_dialog";

        let expected_msg = Cell::new(0);
        post_thread_message(WM_APP);
        MessageLoop::run(|msg_loop, msg| {
            if msg.hwnd.is_null() && msg.message == WM_APP {
                spawn_local(async move {
                    unsafe {
                        MessageBoxA(
                            ptr::null_mut(),
                            ptr::null_mut(),
                            window_name.as_ptr() as _,
                            0,
                        );
                    }
                });

                spawn_local(async move {
                    // Check if modal window is actually open.
                    assert!(!window_by_name(window_name).is_null());

                    for i in 0..10 {
                        post_thread_message(WM_USER + i);
                        yield_now().await;
                    }

                    // Close modal window again.
                    unsafe { SendMessageA(window_by_name(window_name), WM_CLOSE, 0, 0) };
                });

                FilterResult::Drop
            } else if msg.hwnd.is_null() && msg.message >= WM_USER {
                assert_eq!(msg.message, WM_USER + expected_msg.get());
                expected_msg.set(expected_msg.get() + 1);
                msg_loop.quit_when_idle();
                FilterResult::Drop
            } else {
                FilterResult::Forward
            }
        });
        assert_eq!(expected_msg.get(), 10);
    }

    #[test]
    fn reenter_filter_closure_quit_when_idle() {
        // The window name must be unique for each test because cargo runs tests
        // in parallel and we do not want to close the window of another test.
        let window_name = c"reenter_filter_closure";

        post_thread_message(WM_USER);

        let running_filter_closure = Cell::new(false);
        MessageLoop::run(|msg_loop, msg| {
            if running_filter_closure.replace(true) {
                msg_loop.quit_when_idle();
            }

            if msg.hwnd.is_null() && msg.message == WM_USER {
                unsafe {
                    MessageBoxA(
                        ptr::null_mut(),
                        ptr::null_mut(),
                        window_name.as_ptr() as _,
                        0,
                    );
                }
            }

            running_filter_closure.set(false);
            FilterResult::Forward
        });
    }

    #[test]
    fn disallow_wake_message_filtering() {
        let custom = Window::new(WindowType::MessageOnly, Cell::new(false), |seen, msg| {
            if msg.msg == WM_USER {
                seen.set(true);
            }
            None
        })
        .unwrap();
        unsafe {
            PostMessageA(custom.hwnd(), WM_USER, 0, 0);
        }

        let ran = Rc::new(Cell::new(false));
        MessageLoop::run(|msg_loop, msg| {
            if msg.message == WM_USER {
                assert_eq!(msg.hwnd, custom.hwnd());
                let ran = ran.clone();
                spawn_local(async move {
                    yield_now().await;
                    ran.set(true);
                    post_thread_message(WM_APP);
                });
                FilterResult::Drop
            } else {
                if msg.message == WM_APP {
                    msg_loop.quit();
                }
                FilterResult::Forward
            }
        });
        assert!(ran.get());
        assert!(!custom.state().get());
    }
}
