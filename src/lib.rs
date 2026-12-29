#![doc = include_str!("../README.md")]

pub mod util;

use std::{
    any::Any,
    cell::Cell,
    future::Future,
    mem::{DropGuard, ManuallyDrop, MaybeUninit},
    panic::{self, AssertUnwindSafe},
    pin::{pin, Pin},
    ptr::{self, NonNull},
    task::{Context, Poll, Waker},
};

use async_task::Runnable;
use util::{Window, WindowType};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::util::MsgFilterHook;

const MSG_ID_WAKE: u32 = WM_USER;

thread_local! {
    static EXECUTOR_WINDOW: Window<()> = Window::new(WindowType::MessageOnly, (), |_, msg| {
        if msg.msg == MSG_ID_WAKE {
            let runnable = unsafe {
                let runnable_ptr = NonNull::new_unchecked(msg.lparam as *mut _);
                Runnable::<()>::from_raw(runnable_ptr)
            };
            runnable.run();
            Some(0)
        } else {
            None
        }
    })
    .unwrap();
}

/// An owned permission to join on a task (await its termination).
///
/// If a `JoinHandle` is dropped, the task continues running in the
/// background and its return value is lost. If the task panics, awaiting
/// the handle resumes the panic.
pub struct JoinHandle<T> {
    task: ManuallyDrop<async_task::Task<T>>,
}

// Keep the task running when dropped.
impl<T> Drop for JoinHandle<T> {
    fn drop(&mut self) {
        let task = unsafe { ManuallyDrop::take(&mut self.task) };
        task.detach();
    }
}

impl<T> Future for JoinHandle<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        pin!(&mut *self.task).poll(cx)
    }
}

unsafe fn spawn_unchecked_lifetime<T>(future: impl Future<Output = T>) -> JoinHandle<T> {
    let hwnd = EXECUTOR_WINDOW.with(|w| w.hwnd());

    // SAFETY: The `future` does not need to be `Send` because the thread that
    // receives the runnable is our own, meaning the runnable is also dropped
    // on the original thread.
    let (runnable, task) = unsafe {
        async_task::Builder::new()
            .propagate_panic(true)
            .spawn_unchecked(
                |_| future,
                move |runnable: Runnable| {
                    let ok = PostMessageA(hwnd, MSG_ID_WAKE, 0, runnable.into_raw().as_ptr() as _);
                    if ok == 0 {
                        std::process::abort();
                    }
                },
            )
    };

    // Trigger initial poll.
    runnable.schedule();

    JoinHandle {
        task: ManuallyDrop::new(task),
    }
}

/// Spawns a new future on the current thread.
///
/// This function may be used to spawn tasks when the message loop is not running.
/// The provided future starts running once the message loop is entered with
/// [`block_on()`] or [`MessageLoop::run()`].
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
    // SAFETY: future is `'static`
    unsafe { spawn_unchecked_lifetime(future) }
}

/// Runs a future to completion on the calling thread's message loop.
///
/// Runs the provided future on the current thread, blocking until it completes.
/// Any tasks spawned from the same thread using [`spawn_local()`] also run concurrently.
/// Note that all spawned tasks are suspended after [`block_on()`] returns.
/// Calling [`block_on()`] again resumes the spawned tasks.
///
/// # Panics
///
/// The process aborts if the loop exits while the future is still pending.
/// This can happen when the future or any spawned task call the
/// `PostQuitMessage()` WinAPI function.
pub fn block_on<'a, T: 'a>(future: impl Future<Output = T> + 'a) -> T {
    let msg_loop = &MessageLoop::new();

    // SAFETY: Scheduling only posts a message and aborts on failure.
    // The guard is installed before the message loop can poll the task.
    let task = unsafe {
        spawn_unchecked_lifetime(async move {
            // Stop the loop on both completion and panic.
            let _quit = DropGuard::new(msg_loop, MessageLoop::force_quit);
            future.await
        })
    };
    let mut task = DropGuard::new(task, |task| {
        if !task.task.is_finished() {
            std::process::abort();
        }
    });

    msg_loop.run_loop(|_| FilterResult::Forward);

    poll_ready(&mut *task).expect("received unexpected quit message")
}

fn poll_ready<T>(future: impl Future<Output = T>) -> Result<T, ()> {
    let future = pin!(future);
    match future.poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => Ok(result),
        Poll::Pending => Err(()),
    }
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
    force_quit: Cell<bool>,
    panic_payload: Cell<Option<Box<dyn Any + Send>>>,
}

impl MessageLoop {
    fn new() -> Self {
        Self {
            force_quit: Cell::new(false),
            panic_payload: Cell::new(None),
        }
    }

    fn run_loop(&self, filter: impl Fn(&MSG) -> FilterResult) {
        while !self.force_quit.get() {
            unsafe {
                let mut msg = MaybeUninit::uninit();
                let result = GetMessageA(msg.as_mut_ptr(), ptr::null_mut(), 0, 0);
                if result <= 0 {
                    break;
                }
                let msg = msg.assume_init();

                if filter(&msg) == FilterResult::Forward {
                    TranslateMessage(&msg);
                    DispatchMessageA(&msg);
                }
            }
        }

        // Eat a `WM_QUIT` that is still pending due to force quiting out of the loop.
        let mut msg = MSG::default();
        unsafe { PeekMessageA(&mut msg, ptr::null_mut(), WM_QUIT, WM_QUIT, PM_REMOVE) };
    }

    /// Runs the message loop with a filter closure to inspect and drop messages before
    /// they are dispatched to their respective window procedures.
    ///
    /// Use the [`FilterResult`] return value to control how the message is handled.
    /// The first argument to the filter closure is the [`MessageLoop`] struct itself,
    /// which can be used to quit the message loop.
    ///
    /// Like [`block_on()`], this function runs any tasks spawned from the same thread
    /// using [`spawn_local()`]. All tasks are suspended when this function returns.
    ///
    /// Installs a [`WH_MSGFILTER`] hook to allow inspection of messages while modal
    /// windows are open.
    ///
    /// # Panics and Reentrancy
    ///
    /// Panics if called from within another [`MessageLoop::run()`] filter closure.
    /// Also panics if Windows fails to install the message filter hook.
    ///
    /// A call to [`block_on()`] from within the filter closure creates a nested message
    /// loop, which causes the filter closure to be re-entered when a modal window is open.
    ///
    /// [`WH_MSGFILTER`]: (https://learn.microsoft.com/en-us/windows/win32/winmsg/about-hooks#wh_msgfilter-and-wh_sysmsgfilter)
    pub fn run(filter: impl Fn(&MessageLoop, &MSG) -> FilterResult) {
        let msg_loop = MessageLoop::new();

        let executor_hwnd = EXECUTOR_WINDOW.with(|ew| ew.hwnd());
        let filter_wrapper = |msg: &MSG| {
            // Do not allow the user filter closure to drop our wake messages.
            let is_wake_message = msg.hwnd == executor_hwnd && msg.message == MSG_ID_WAKE;
            if is_wake_message {
                FilterResult::Forward
            } else {
                filter(&msg_loop, msg)
            }
        };

        // Any modal window (i.e. a right-click menu) blocks the main message loop
        // and dispatches messages internally. To keep the executor running use a
        // hook to get access to modal windows' internal message loop.
        // SAFETY: The Drop implementation of MsgFilterHook unregisters the hook,
        // ensuring that dispatchers will not be called after the end of the scope.
        let _hook = unsafe {
            MsgFilterHook::register(|msg| {
                if msg_loop.force_quit.get() {
                    // Only messages which were already pending before the a
                    // force quit was requested or before a panic in the filter
                    // can reach here. Forward them blindly for now to prevent
                    // calling the panicked closure.
                    return false;
                }

                match panic::catch_unwind(AssertUnwindSafe(|| filter_wrapper(msg))) {
                    Ok(result) => {
                        if msg_loop.force_quit.get() {
                            PostQuitMessage(0);
                        }
                        result == FilterResult::Drop
                    }
                    Err(payload) => {
                        // Keep the first panic across reentrant filter calls.
                        let first = msg_loop.panic_payload.take().unwrap_or(payload);
                        msg_loop.panic_payload.set(Some(first));
                        // Also set the force_quit flag so that the outer message
                        // loop will exit after the modal loop returns.
                        msg_loop.force_quit.set(true);
                        PostQuitMessage(0);
                        true // Drop the message that caused the panic
                    }
                }
            })
        };
        msg_loop.run_loop(filter_wrapper);
        if let Some(payload) = msg_loop.panic_payload.take() {
            panic::resume_unwind(payload);
        }
    }

    /// Stops this message loop before it fetches another message.
    ///
    /// The current message will still be dispatched according to the filter result.
    /// Unhandled messages remain in the queue and will be dispatched when calling
    /// [`block_on()`] or [`MessageLoop::run()`] again.
    pub fn force_quit(&self) {
        self.force_quit.set(true);
    }

    /// Requests that the calling thread's message loop quit when its queue goes idle.
    ///
    /// All pending high priority messages will be dispatched before [`MessageLoop::run()`]
    /// returns.
    pub fn quit(&self) {
        unsafe { PostQuitMessage(0) };
    }
}

#[cfg(test)]
mod test {
    use std::{ffi::CStr, future::poll_fn};

    use windows_sys::Win32::Foundation::HWND;

    use super::*;

    fn post_thread_message(msg: u32) {
        unsafe { PostMessageA(ptr::null_mut(), msg, 0, 0) };
    }

    fn no_wm_quit_in_queue() -> bool {
        // A leftover WM_QUIT can terminate the next loop on this thread.
        // Ensure that the modal loop did not leave a pending quit message.
        let mut msg = MSG::default();
        let pending =
            unsafe { PeekMessageA(&mut msg, ptr::null_mut(), WM_QUIT, WM_QUIT, PM_REMOVE) };
        pending == 0
    }

    #[test]
    fn panic_in_filter() {
        post_thread_message(WM_USER);
        let payload = panic::catch_unwind(|| {
            MessageLoop::run(|_, _| panic!("filter panic"));
        })
        .unwrap_err();
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"filter panic"));
        assert!(no_wm_quit_in_queue());
    }

    #[test]
    fn message_loop_force_quit() {
        for i in 0..10 {
            post_thread_message(WM_USER + i);
        }
        MessageLoop::run(|msg_loop, msg| {
            // This is the only message we observe because we quit the
            // loop right after it is received.
            assert_eq!(msg.message, WM_USER);
            msg_loop.force_quit();
            FilterResult::Drop
        });
        assert!(no_wm_quit_in_queue());
    }

    #[test]
    fn message_loop_quit() {
        for i in 0..10 {
            post_thread_message(WM_USER + i);
        }
        let expected_msg = Cell::new(0);
        MessageLoop::run(|msg_loop, msg| {
            assert_eq!(msg.message, WM_USER + expected_msg.get());
            expected_msg.set(expected_msg.get() + 1);
            msg_loop.quit();
            FilterResult::Drop
        });
        assert_eq!(expected_msg.get(), 10);
        assert!(no_wm_quit_in_queue());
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
    #[should_panic] // TODO: remember why this should panic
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
    #[should_panic(expected = "root panic")]
    fn panic_from_block_on() {
        post_thread_message(WM_USER);
        MessageLoop::run(|_, _| {
            block_on(async {
                panic!("root panic");
            });
            FilterResult::Forward
        });
    }

    #[test]
    fn unrelated_panic_is_resumed_only_on_join() {
        let task = spawn_local(async {
            yield_now().await;
            panic!("task panic");
        });
        block_on(yield_now());
        let payload = panic::catch_unwind(AssertUnwindSafe(|| block_on(task))).unwrap_err();
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"task panic"));
    }

    #[test]
    fn abort_on_pending_root() {
        use std::{env, process::Command};

        const CHILD: &str = "WINMSG_EXECUTOR_PENDING_ROOT_CHILD";
        if env::var_os(CHILD).is_some() {
            let _ = panic::catch_unwind(|| {
                block_on(async {
                    eprintln!("root started");
                    unsafe { PostQuitMessage(0) };
                    std::future::pending::<()>().await;
                })
            });
            return;
        }

        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", "test::abort_on_pending_root", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("root started"),
            "{stderr}"
        );
    }

    #[test]
    fn force_quit_from_block_on() {
        post_thread_message(WM_USER);
        MessageLoop::run(|msg_loop, _| {
            block_on(async {
                msg_loop.force_quit();
            });
            FilterResult::Forward
        });
        assert!(no_wm_quit_in_queue());
    }

    fn window_by_name(name: &CStr) -> HWND {
        unsafe { FindWindowA(ptr::null_mut(), name.as_ptr() as _) }
    }

    // Ensures a spawned task can run while a modal dialog is open.
    #[test]
    fn running_spawned_with_modal_dialog() {
        // The window name must be unique for each test because cargo runs tests
        // in parallel and we do not want to close the window of another test.
        let window_name = c"running_spawned_with_modal_dialog";

        let task = spawn_local(async {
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

        block_on(async {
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

    fn open_filter_test_dialog(title: &CStr) {
        // Give the modal loop a message to filter even when there is no user input.
        EXECUTOR_WINDOW.with(|window| unsafe { PostMessageA(window.hwnd(), WM_NULL, 0, 0) });
        unsafe { MessageBoxA(ptr::null_mut(), ptr::null_mut(), title.as_ptr().cast(), 0) };
    }

    #[test]
    #[should_panic(expected = "modal filter panic")]
    fn panic_from_modal_loop() {
        post_thread_message(WM_USER);
        let running_filter_closure = Cell::new(false);
        MessageLoop::run(|_, msg| {
            // Check if we have reentered the filter closure from the nested message loop of the dialog.
            if running_filter_closure.replace(true) {
                panic!("modal filter panic");
            }
            if msg.hwnd.is_null() && msg.message == WM_USER {
                open_filter_test_dialog(c"panic_from_modal_loop");
                // A nested loop must not consume the outer filter's panic.
                assert!(panic::catch_unwind(|| block_on(async {})).is_ok());
            }
            running_filter_closure.set(false);
            FilterResult::Forward
        });
    }

    #[test]
    #[should_panic(expected = "inner filter panic")]
    fn nested_modal_loops_preserve_first_panic() {
        post_thread_message(WM_USER);
        let executor_hwnd = EXECUTOR_WINDOW.with(|window| window.hwnd());
        let inner_dialog_open = Cell::new(false);
        MessageLoop::run(|_, msg| {
            if msg.hwnd.is_null() && msg.message == WM_USER {
                open_filter_test_dialog(c"nested_modal_loops_outer");
            } else if msg.hwnd == executor_hwnd && msg.message == WM_NULL {
                if inner_dialog_open.replace(true) {
                    panic!("inner filter panic");
                }
                open_filter_test_dialog(c"nested_modal_loops_inner");
                // This invocation resumes after the inner filter has panicked.
                panic!("outer filter panic");
            }
            FilterResult::Forward
        });
    }

    #[test]
    fn modal_loop_isolates_detached_panics() {
        post_thread_message(WM_USER);
        let executor_hwnd = EXECUTOR_WINDOW.with(|window| window.hwnd());
        MessageLoop::run(|msg_loop, msg| {
            if msg.hwnd.is_null() && msg.message == WM_USER {
                spawn_local(async { panic!("first task panic") });
                spawn_local(async { panic!("second task panic") });
                open_filter_test_dialog(c"modal_loop_isolates_detached_panics");
            } else if msg.hwnd == executor_hwnd && msg.message == WM_NULL {
                msg_loop.force_quit();
            }
            FilterResult::Forward
        });
    }

    #[test]
    fn modal_filter_is_not_called_again_after_panic() {
        post_thread_message(WM_USER);
        let executor_hwnd = EXECUTOR_WINDOW.with(|window| window.hwnd());
        let calls = Cell::new(0);
        let payload = panic::catch_unwind(AssertUnwindSafe(|| {
            MessageLoop::run(|_, msg| {
                calls.set(calls.get() + 1);
                if msg.hwnd.is_null() && msg.message == WM_USER {
                    // The dialog helper queues a second message behind this one.
                    assert_ne!(unsafe { PostMessageA(executor_hwnd, WM_NULL, 0, 0) }, 0);
                    open_filter_test_dialog(c"modal_filter_is_not_called_again_after_panic");
                } else if msg.hwnd == executor_hwnd && msg.message == WM_NULL {
                    panic!("filter panic");
                }
                FilterResult::Forward
            });
        }))
        .unwrap_err();

        assert_eq!(payload.downcast_ref::<&str>(), Some(&"filter panic"));
        assert_eq!(calls.get(), 2, "the filter ran again after panicking");
    }

    #[test]
    fn force_quit_from_modal_loop() {
        post_thread_message(WM_USER);
        let running_filter_closure = Cell::new(false);
        MessageLoop::run(|msg_loop, msg| {
            // Check if we have reentered the filter closure from the nested message loop of the dialog.
            if running_filter_closure.replace(true) {
                msg_loop.force_quit();
            }
            if msg.hwnd.is_null() && msg.message == WM_USER {
                open_filter_test_dialog(c"force_quit_from_modal_loop");
            }
            running_filter_closure.set(false);
            FilterResult::Forward
        });
        assert!(no_wm_quit_in_queue());
    }

    #[test]
    fn quit_from_modal_loop() {
        post_thread_message(WM_USER);
        let running_filter_closure = Cell::new(false);
        MessageLoop::run(|msg_loop, msg| {
            // Check if we have reentered the filter closure from the nested message loop of the dialog.
            if running_filter_closure.replace(true) {
                msg_loop.quit();
            }
            if msg.hwnd.is_null() && msg.message == WM_USER {
                open_filter_test_dialog(c"quit_from_modal_loop");
            }
            running_filter_closure.set(false);
            FilterResult::Forward
        });
        assert!(no_wm_quit_in_queue());
    }

    #[test]
    fn message_loop_with_modal_dialog() {
        // The window name must be unique for each test because cargo runs tests
        // in parallel and we do not want to close the window of another test.
        let window_name = c"message_loop_with_modal_dialog";

        spawn_local(async {
            unsafe {
                MessageBoxA(
                    ptr::null_mut(),
                    ptr::null_mut(),
                    window_name.as_ptr() as _,
                    0,
                );
            }
        });

        spawn_local(async {
            // Check if modal window is actually open.
            assert!(!window_by_name(window_name).is_null());

            for i in 0..10 {
                post_thread_message(WM_USER + i);
                yield_now().await;
            }

            // Close modal window again.
            unsafe { SendMessageA(window_by_name(window_name), WM_CLOSE, 0, 0) };
        });

        let expected_msg = Cell::new(0);
        MessageLoop::run(|msg_loop, msg| {
            if msg.hwnd.is_null() && msg.message >= WM_USER {
                assert_eq!(msg.message, WM_USER + expected_msg.get());
                expected_msg.set(expected_msg.get() + 1);
                msg_loop.quit(); // keeps the message loop pumping until all messages are processed
                FilterResult::Drop
            } else {
                FilterResult::Forward
            }
        });
        assert_eq!(expected_msg.get(), 10);
    }

    #[test]
    fn custom_window_receives_wake_msg_alias() {
        let custom_wnd = Window::new(
            WindowType::MessageOnly,
            Cell::new(false),
            |received, msg| {
                if msg.msg == MSG_ID_WAKE {
                    received.set(true);
                }
                None
            },
        )
        .unwrap();
        unsafe { PostMessageA(custom_wnd.hwnd(), MSG_ID_WAKE, 0, 0) };
        post_thread_message(WM_APP);

        let saw_msg = Cell::new(false);
        MessageLoop::run(|msg_loop, msg| {
            if msg.hwnd == custom_wnd.hwnd() && msg.message == MSG_ID_WAKE {
                saw_msg.set(true);
            }
            if msg.hwnd.is_null() && msg.message == WM_APP {
                msg_loop.quit();
                FilterResult::Drop
            } else {
                FilterResult::Forward
            }
        });
        assert!(saw_msg.get());
        assert!(custom_wnd.state().get());
    }

    #[test]
    fn filter_does_not_receive_executor_wakes() {
        let executor_hwnd = EXECUTOR_WINDOW.with(|window| window.hwnd());
        spawn_local(async {
            yield_now().await;
            post_thread_message(WM_APP);
        });

        MessageLoop::run(|msg_loop, msg| {
            assert!(
                msg.hwnd != executor_hwnd || msg.message != MSG_ID_WAKE,
                "the top-level filter saw an executor wake"
            );
            if msg.hwnd.is_null() && msg.message == WM_APP {
                msg_loop.quit();
                FilterResult::Drop
            } else {
                FilterResult::Forward
            }
        });
    }

    #[test]
    fn modal_filter_does_not_receive_executor_wakes() {
        let executor_hwnd = EXECUTOR_WINDOW.with(|window| window.hwnd());
        spawn_local(async {
            post_thread_message(WM_APP);
            yield_now().await;
            post_thread_message(WM_APP + 1);
        });

        MessageLoop::run(|msg_loop, msg| {
            assert!(
                msg.hwnd != executor_hwnd || msg.message != MSG_ID_WAKE,
                "the top-level filter saw an executor wake"
            );
            if msg.hwnd.is_null() {
                if msg.message == WM_APP {
                    open_filter_test_dialog(c"modal_filter_does_not_receive_executor_wakes");
                } else if msg.message == WM_APP + 1 {
                    msg_loop.quit();
                }
                FilterResult::Drop
            } else {
                FilterResult::Forward
            }
        });
    }
}
