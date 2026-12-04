# Windows local IPC client verification

Pinned source: `StateEngine/StateEngine` at
`10818544f540c6ac0997431b4bc8bf96f64d2d41`, directory
`crates/se-windows-ipc-client`, package `se-windows-ipc-client` 0.1.4
(MIT OR Apache-2.0). Both upstream licenses are retained.

This is an unmodified copy. It owns the Windows native calls that verify a
StateEngine private state directory and the server of a connected local pipe,
so the Grapt workspace keeps `unsafe_code` forbidden. Replace the copy with a
new pinned revision rather than editing it here.
