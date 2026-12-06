# Local patches to notify 8.2.0

## Windows

The watcher and server share an owned wake semaphore. Thread creation errors
propagate to the caller. Each directory registration has its own completion
state, which is marked stopped before cancellation and handle closure. A
queued successful APC releases its request without rearming a stopped watch.
The issuing thread drains pending completions before announcing removal.

Each accepted submission owns a boxed OVERLAPPED and an aligned buffer until
its APC runs. A rejected submission frees both allocations immediately.
The callback validates the reported byte count and every variable-length
record before reading the UTF-16 filename. Callback panics are contained at
the native boundary.

## macOS

The FSEvents stream owns its callback context and immutable path snapshot
through stop, invalidation and release on its run-loop thread. Callback
panics stay within Rust. Unknown flag bits produce a generic change event
alongside any known events.

A stop request uses an atomic flag and short, sleeping Core Foundation
run-loop activations. The watcher can stop before the first activation or
while the loop is between activations. Idle loops check stop every 100 ms.
A callback that drops its own watcher lets the run-loop thread exit after
the callback returns.
