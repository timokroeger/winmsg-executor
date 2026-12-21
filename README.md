# `winmsg-executor`

[![Crates.io](https://img.shields.io/crates/v/winmsg-executor)](https://crates.io/crates/winmsg-executor)
![Crates.io License](https://img.shields.io/crates/l/winmsg-executor)
[![docs.rs](https://img.shields.io/docsrs/winmsg-executor)](https://docs.rs/winmsg-executor)

A single-threaded async Rust executor built on the [Windows message loop][2].
Each task has a [message-only window][1]. A wake posts a message to that window,
and its window procedure polls the future on the owning thread.

```rust
use winmsg_executor::{block_on, spawn_local};

let name = String::from("world");
let greeting = block_on(async {
    let hello = spawn_local(async { "Hello" });
    format!("{}, {name}!", hello.await)
});
assert_eq!(greeting, "Hello, world!");
```

## Task lifetime

Each call to `block_on` or `MessageLoop::run` creates a scope. Call `spawn_local`
inside that scope, including from a message handler. Calling it outside a scope
panics. The root future passed to `block_on` can borrow local data. Spawned
futures and their results must be `'static`.

All spawned windows are direct children of the scope window. A task can outlive
its spawner. Dropping its `JoinHandle` detaches it. A pending task keeps its
window until it completes or the scope exits, even if it has no wakers left.
On exit, Windows destroys the child windows and the executor drops unfinished
futures on their own thread. A later call starts fresh.

A nested `block_on` has its own scope. The shared thread queue can still dispatch
outer tasks, and any tasks they spawn belong to the outer scope.

`JoinHandle` is local to the thread. A completed result can be collected after
the scope exits. Awaiting a cancelled task panics. Wakers can be sent to other
threads and become inert at shutdown. Repeated wakes coalesce into one message.
If Windows rejects a live task's wake message, the posting thread panics.
A failed remote wake needs another wake for the task to make progress.

## Features

- Easy data sharing within a thread because `Send` or `Sync` is not required for the task future.
- Runs multiple tasks on the same thread. Tasks can spawn new tasks and await the result.
- Modal windows like menus do not block other tasks running on the same thread.
- Helper code to implement window procedures with closures that can have state.

## Comparison with similar crates

Both of the listed crates run one task/future per thread and expose only `block_on()`.
[Is block_on an executor?](https://github.com/rust-lang/async-book/issues/219)

### [`windows-executor`](https://github.com/haileys/windows-executor/)

- Polls its future directly from the message loop.
- Does not create a window at all: Wakers store the message loop's thread id and notifies it with `PostThreadMessage()`.
- Does not close the thread's message loop (no `PostQuitMessage()` call) when the task future returns.

### [`windows-async-rs`](https://github.com/saelay/windows-async-rs/)

- Polls directly from the message loop even when receiving broadcast messages unrelated to the task.
- Questionable use of unsafe code

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the
work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.

[1]: https://learn.microsoft.com/en-us/windows/win32/winmsg/window-features#message-only-windows
[2]: https://learn.microsoft.com/en-us/windows/win32/winmsg/messages-and-message-queues
