// These tests intentionally move join handles across task and scope boundaries.
#![allow(clippy::async_yields_async)]

use std::{
    cell::Cell,
    future::{pending, poll_fn},
    panic::{catch_unwind, AssertUnwindSafe},
    rc::Rc,
    sync::mpsc,
    task::Poll,
    thread,
};

use windows_sys::Win32::UI::WindowsAndMessaging::PostQuitMessage;
use winmsg_executor::{block_on, spawn_local};

async fn yield_now() {
    let mut first = true;
    poll_fn(|cx| {
        if std::mem::take(&mut first) {
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await
}

#[test]
#[should_panic(expected = "spawn_local requires an active")]
fn spawn_outside_scope_panics() {
    block_on(async {});
    spawn_local(async {});
}

#[test]
fn nested_spawns_are_siblings_even_when_polled_by_an_inner_loop() {
    block_on(async {
        let task = spawn_local(async {
            spawn_local(async {
                yield_now().await;
                Rc::new(42)
            })
        });
        // The outer task runs before this nested root. Its child is queued
        // behind that root, so must survive both the task and the nested loop.
        block_on(async {});
        assert_eq!(*task.await.await, 42);
    });
}

#[test]
fn unpolled_task_is_cancelled_and_cannot_resume_in_another_scope() {
    let flag = Rc::new(Cell::new(false));
    let handle = block_on(async {
        let flag = flag.clone();
        spawn_local(async move { flag.set(true) })
    });
    assert_eq!(Rc::strong_count(&flag), 1);
    let error = catch_unwind(AssertUnwindSafe(|| block_on(handle))).unwrap_err();
    assert_eq!(
        error.downcast_ref::<&str>(),
        Some(&"task cancelled or result already taken")
    );
    assert!(!flag.get());
}

#[test]
fn completed_result_outlives_scope() {
    let handle = block_on(async {
        let task = spawn_local(async { Rc::new(42) });
        yield_now().await;
        task
    });
    assert_eq!(*block_on(handle), 42);
}

#[test]
fn borrowed_root_is_dropped_on_early_quit_before_another_loop_can_run() {
    struct Guard<'a>(&'a Cell<bool>);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    let dropped = Cell::new(false);
    let mut stale = None;
    let error = catch_unwind(AssertUnwindSafe(|| {
        block_on(async {
            let _guard = Guard(&dropped);
            poll_fn(|cx| {
                assert!(stale.replace(cx.waker().clone()).is_none());
                unsafe { PostQuitMessage(0) };
                Poll::<()>::Pending
            })
            .await;
        });
    }))
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<String>().unwrap(),
        "received unexpected quit message"
    );
    assert!(dropped.get());
    let text = String::from("still borrowed");
    let output = block_on(async {
        thread::spawn(move || stale.unwrap().wake()).join().unwrap();
        yield_now().await;
        text.as_str()
    });
    assert_eq!(output, text);
}

#[test]
fn detached_task_drops_locally_even_with_a_live_remote_waker() {
    struct Guard(mpsc::Sender<thread::ThreadId>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.send(thread::current().id()).unwrap();
        }
    }

    let (send, receive) = mpsc::channel();
    let (dropped, observed) = mpsc::channel();
    let guard = Guard(dropped);
    let waker = block_on(async {
        drop(spawn_local(poll_fn(move |cx| {
            let _guard = &guard;
            send.send(cx.waker().clone()).unwrap();
            Poll::<()>::Pending
        })));
        yield_now().await;
        assert!(observed.try_recv().is_err());
        receive.try_recv().unwrap()
    });
    assert_eq!(observed.try_recv(), Ok(thread::current().id()));
    thread::spawn(move || waker.wake()).join().unwrap();
    block_on(yield_now());
    assert!(matches!(
        receive.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

#[test]
fn remote_wakes_coalesce_and_only_the_owner_polls() {
    let owner = thread::current().id();
    block_on(async {
        let (send, receive) = mpsc::channel();
        let mut first = true;
        let task = spawn_local(poll_fn(move |cx| {
            assert_eq!(thread::current().id(), owner);
            if std::mem::take(&mut first) {
                send.send(cx.waker().clone()).unwrap();
                Poll::Pending
            } else {
                Poll::Ready(Rc::new(42))
            }
        }));
        yield_now().await;
        let waker = receive.try_recv().unwrap();
        thread::spawn(move || {
            for _ in 0..15_000 {
                waker.wake_by_ref();
            }
            waker.wake();
        })
        .join()
        .unwrap();
        assert_eq!(*task.await, 42);
    });
}

#[test]
fn wake_during_poll_waits_for_nested_loop_to_return() {
    let mut polls = 0;
    block_on(poll_fn(|cx| {
        polls += 1;
        if polls == 1 {
            cx.waker().wake_by_ref();
            block_on(yield_now());
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    }));
    assert_eq!(polls, 2);
}

#[test]
fn child_panic_unwinds_the_scope_and_restores_the_parent() {
    block_on(async {
        let error = catch_unwind(|| {
            block_on(async {
                spawn_local(async { panic!("failed child") });
                pending::<()>().await;
            })
        })
        .unwrap_err();
        assert_eq!(error.downcast_ref::<&str>(), Some(&"failed child"));
        assert_eq!(spawn_local(async { 42 }).await, 42);
    });
}

#[test]
fn cancellation_panic_resumes_after_window_destruction() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("cancelled child");
        }
    }

    let error = catch_unwind(|| {
        block_on(async {
            let guard = PanicOnDrop;
            spawn_local(async move { drop(guard) });
        })
    })
    .unwrap_err();
    assert_eq!(error.downcast_ref::<&str>(), Some(&"cancelled child"));
    assert_eq!(block_on(async { 42 }), 42);
}

#[test]
fn root_can_close_a_popup_menu_opened_by_a_child() {
    use std::ptr;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    use winmsg_executor::util::{Window, WindowType};
    let entered = Rc::new(Cell::new(false));
    let finished = Rc::new(Cell::new(false));
    let ended = finished.clone();
    let mut first = true;
    block_on(poll_fn(move |cx| {
        if std::mem::take(&mut first) {
            let signal = cx.waker().clone();
            let open = entered.clone();
            let done = finished.clone();
            drop(spawn_local(async move {
                let owner = Window::new(WindowType::MessageOnly, (), move |_, m| {
                    if m.msg == WM_APP + 1 {
                        open.set(true);
                        signal.wake_by_ref();
                    }
                    None
                })
                .unwrap();
                unsafe {
                    let menu = CreatePopupMenu();
                    assert!(!menu.is_null());
                    assert_ne!(
                        AppendMenuA(menu, MF_STRING, 1, c"Sample".as_ptr().cast()),
                        0
                    );
                    SetForegroundWindow(owner.hwnd());
                    // Queue a synthetic event. TPM_NONOTIFY can suppress menu notifications.
                    assert_ne!(PostMessageA(owner.hwnd(), WM_APP + 1, 0, 0), 0);
                    TrackPopupMenuEx(
                        menu,
                        TPM_BOTTOMALIGN | TPM_NONOTIFY | TPM_RETURNCMD,
                        50,
                        50,
                        owner.hwnd(),
                        ptr::null(),
                    );
                    DestroyMenu(menu);
                }
                done.set(true);
            }));
            Poll::Pending
        } else {
            assert!(entered.get());
            assert!(!finished.get());
            assert_ne!(unsafe { EndMenu() }, 0);
            Poll::Ready(())
        }
    }));
    assert!(ended.get());
}
