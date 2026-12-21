//! A task lives on its window thread. Only its wake signal can leave that thread.
use std::{
    cell::Cell,
    future::Future,
    io,
    panic::{self, AssertUnwindSafe},
    pin::Pin,
    ptr,
    sync::{Arc, Mutex},
    task::{Context, Poll, Wake, Waker},
};

use windows_sys::Win32::{Foundation::*, UI::WindowsAndMessaging::*};

use crate::{
    record_panic,
    util::{Window, WindowClass},
};

static CLASS: WindowClass = WindowClass::new(c"winmsg-executor-task");
const WAKE: u32 = WM_USER;

thread_local! {
    static PARENT: Cell<HWND> = const { Cell::new(ptr::null_mut()) };
}

fn with_parent<R>(parent: HWND, f: impl FnOnce() -> R) -> R {
    struct Restore(HWND);
    impl Drop for Restore {
        fn drop(&mut self) {
            PARENT.set(self.0);
        }
    }
    let _restore = Restore(PARENT.replace(parent));
    f()
}

enum Phase {
    // Only an idle task needs a destination for a new post.
    Idle(usize),
    Queued,
    Polling { woken: bool },
    Closed,
}

struct Signal {
    phase: Mutex<Phase>,
}

impl Signal {
    fn close(&self) {
        *self.phase.lock().unwrap() = Phase::Closed;
    }

    fn pending(self: &Arc<Self>, hwnd: HWND) {
        let mut phase = self.phase.lock().unwrap();
        if let Phase::Polling { woken } = *phase {
            *phase = Phase::Idle(hwnd as usize);
            drop(phase);
            if woken {
                self.wake_by_ref();
            }
        }
    }
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        // Serialize posting with close. PostMessage cannot dispatch inline.
        // Never poll, drop a future or destroy a window under this lock.
        let mut phase = self.phase.lock().unwrap();
        match &mut *phase {
            Phase::Idle(hwnd) => {
                if unsafe { PostMessageA(*hwnd as HWND, WAKE, 0, 0) } == 0 {
                    let error = io::Error::last_os_error();
                    drop(phase);
                    panic!("could not post task wake: {error}");
                }
                *phase = Phase::Queued;
            }
            Phase::Polling { woken } => *woken = true,
            Phase::Queued | Phase::Closed => {}
        }
    }
}

type Job<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;

struct Task<'a> {
    parent: HWND,
    signal: Arc<Signal>,
    job: Cell<Option<Job<'a>>>,
}

fn create<'a>(parent: HWND, job: Option<Job<'a>>) -> Window<Task<'a>> {
    let runnable = job.is_some();
    // Arm the signal only after CreateWindowEx has finished dispatching
    // creation messages and the window owns its state.
    let task = Task {
        parent,
        signal: Arc::new(Signal {
            phase: Mutex::new(Phase::Closed),
        }),
        job: Cell::new(job),
    };
    let window = CLASS
        .create(parent, task, |task, msg| {
            match msg.msg {
                WAKE => task.dispatch(msg.hwnd),
                WM_NCDESTROY => task.signal.close(),
                _ => return None,
            }
            Some(0)
        })
        .expect("could not create task window");
    if runnable {
        let task = window.state();
        *task.signal.phase.lock().unwrap() = Phase::Idle(window.hwnd() as usize);
        task.signal.wake_by_ref();
    }
    window
}

impl Drop for Task<'_> {
    fn drop(&mut self) {
        // Cancellation can run user destructors inside WM_NCDESTROY.
        if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| drop(self.job.take()))) {
            if std::thread::panicking() {
                std::mem::forget(payload);
            } else {
                record_panic(payload);
            }
        }
    }
}

impl Task<'_> {
    fn poll(&self, hwnd: HWND) -> Poll<()> {
        let mut job = self.job.take().unwrap();
        let waker = Waker::from(self.signal.clone());
        let result = job.as_mut().poll(&mut Context::from_waker(&waker));
        if result.is_pending() {
            self.job.set(Some(job));
            self.signal.pending(hwnd);
        }
        result
    }

    fn dispatch(&self, hwnd: HWND) {
        {
            let mut phase = self.signal.phase.lock().unwrap();
            if !matches!(*phase, Phase::Queued) {
                return;
            }
            *phase = Phase::Polling { woken: false };
        }

        // A nested loop may dispatch an outer task. Its spawns still belong
        // to the original scope, even when it runs inside another block_on.
        let root = self.parent == HWND_MESSAGE;
        with_parent(if root { hwnd } else { self.parent }, || {
            match panic::catch_unwind(AssertUnwindSafe(|| self.poll(hwnd))) {
                Ok(Poll::Pending) => return,
                Ok(Poll::Ready(())) => {}
                Err(payload) => record_panic(payload),
            }
            self.signal.close();
            if !root {
                unsafe { DestroyWindow(hwnd) };
            }
        });
    }
}

pub(super) fn spawn(job: Job<'static>) {
    let parent = PARENT.get();
    assert!(
        !parent.is_null(),
        "spawn_local requires an active block_on or MessageLoop::run"
    );
    // The parent or task completion destroys this 'static child window.
    create(parent, Some(job)).detach();
}

struct Scope<'a>(Window<Task<'a>>);

pub(super) fn scope(root: Option<Job<'_>>, run: impl FnOnce()) {
    with_parent(ptr::null_mut(), || {
        let scope = Scope(create(HWND_MESSAGE, root));
        with_parent(scope.0.hwnd(), run);
    });
}

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        let root = self.0.state();
        root.signal.close();
        // Detach borrowed data even on early quit, panic or a failed destroy.
        let job = root.job.take();
        // Close all destinations while their HWNDs are still valid. Each child
        // of this private class on our thread has the same task state type.
        unsafe {
            let mut child = ptr::null_mut();
            loop {
                child = FindWindowExA(
                    self.0.hwnd(),
                    child,
                    CLASS.name.as_ptr().cast(),
                    ptr::null(),
                );
                if child.is_null() {
                    break;
                }
                if let Some(task) = Window::<Task<'static>>::state_of(child) {
                    task.signal.close();
                }
            }
        }
        drop(job);
        // Dropping the root window destroys its children synchronously.
    }
}

pub(super) fn is_wake(msg: &MSG) -> bool {
    msg.message == WAKE && CLASS.matches(msg.hwnd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::WindowType;
    use std::rc::Rc;

    #[test]
    fn all_siblings_are_closed_before_any_child_is_dropped() {
        use std::cell::RefCell;

        struct Check(Rc<RefCell<Vec<Arc<Signal>>>>, Rc<Cell<usize>>);
        impl Drop for Check {
            fn drop(&mut self) {
                if self
                    .0
                    .borrow()
                    .iter()
                    .all(|signal| matches!(*signal.phase.lock().unwrap(), Phase::Closed))
                {
                    self.1.set(self.1.get() + 1);
                }
            }
        }

        let signals = Rc::new(RefCell::new(Vec::new()));
        let closed = Rc::new(Cell::new(0));
        scope(None, || {
            for _ in 0..3 {
                let check = Check(signals.clone(), closed.clone());
                let job = Box::pin(async move { drop(check) });
                let window = create(PARENT.get(), Some(job));
                signals.borrow_mut().push(window.state().signal.clone());
                window.detach();
            }
        });
        assert_eq!(closed.get(), 3);
    }

    #[test]
    fn failed_post_leaves_signal_idle_and_unpoisoned() {
        // Force PostMessage to fail without exhausting the thread's queue.
        let window = Window::new(WindowType::MessageOnly, (), |_, _| None).unwrap();
        let signal = Arc::new(Signal {
            phase: Mutex::new(Phase::Idle(window.hwnd() as usize)),
        });
        drop(window);
        assert!(panic::catch_unwind(|| signal.wake_by_ref()).is_err());
        assert!(matches!(*signal.phase.lock().unwrap(), Phase::Idle(_)));
        signal.close();
        signal.wake();
    }
}
