# Windows local IPC client verification

Pinned source: [StateEngine/StateEngine](https://github.com/StateEngine/StateEngine) at
`55e06b2b13d35ffcb61da713d5b470e6d11b45ca`, directory
`crates/se-windows-ipc-client`, package `se-windows-ipc-client` 0.1.4
(MIT OR Apache-2.0). Both upstream licenses are retained.

This copy opens local pipes with Identification QoS, verifies their servers,
and reads StateEngine private state using handle-relative opens. Upstream
withholds write and delete sharing while a junction is verified and followed.
Grapt also compares the volume serial number and 128-bit file ID of the
followed handle against the verified target. Native tests cover denied opens,
a mismatched directory handle, and a valid chain of junctions.

Grapt enables an optional Tokio adapter that uses the same pipe name and QoS
checks, opens for overlapped I/O, and transfers the handle to Tokio's I/O
driver. The Grapt workspace keeps `unsafe_code` forbidden.
