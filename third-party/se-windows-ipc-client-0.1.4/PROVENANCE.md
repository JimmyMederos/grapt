# Windows local IPC client verification

Pinned source: [StateEngine/StateEngine](https://github.com/StateEngine/StateEngine) at
`4e81bdfc6614ce51b6e36ecd25c1239b48d7c365`, directory
`crates/se-windows-ipc-client`, package `se-windows-ipc-client` 0.1.4
(MIT OR Apache-2.0). Both upstream licenses are retained.

This copy opens local pipes with Identification QoS, verifies their servers,
and reads StateEngine private state using handle-relative opens. The upstream
junction fix withholds delete sharing on a handle with directory list access.
Grapt also withholds write sharing so a previously opened writer cannot
retarget a junction while its link is verified and followed. Native tests
check the DELETE and writer conflicts.

Grapt enables an optional Tokio adapter that uses the same pipe name and QoS
checks, opens for overlapped I/O, and transfers the handle to Tokio's I/O
driver. The Grapt workspace keeps `unsafe_code` forbidden.
